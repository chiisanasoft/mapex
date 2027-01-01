//! 通常経路（ip6tnl + nftables）とルーター自身の通信の制限を設定する・元に戻す（`mapex net`）。
//!
//! - `plan`：実行する内容を決める（純粋関数。`mapex net plan` で表示できる）
//! - `up`：1 手順ずつ実行する。手順ごとに「元に戻すコマンド」を状態ファイルに書いてから変更するので、
//!   途中で失敗した場合も、`down` と同じ処理でそこまでの変更を戻せる
//! - `down`：状態ファイルのコマンドを逆順に実行する
//!
//! 変更するのは、このプロセスが動いているネットワーク名前空間の中だけ。
//! すでにある設定（IF が UP、アドレスが設定済みなど）は変更せず、戻す対象にもしない。

use std::fmt::Write as _;
use std::io::Write as _;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context as _, bail};
use mapex_core::{Ipv4Prefix, Ipv6Prefix, MapParams};

use crate::config::{Datapath, Settings, TUNNEL_IFACE};
use crate::segments;

/// 状態ファイルの既定の場所。
pub const DEFAULT_STATE: &str = "/run/mapex/net.state";
/// nftables のテーブル名。
pub const NAT_TABLE: &str = "mapex_nat";
pub const FW_TABLE: &str = "mapex_fw";
/// LAN 側の /64 を入れる集合（`mapex_fw` の中）。
pub const LAN6_SET: &str = "lan6";
/// LAN から来た通信と、ルーター自身の通信（ほかに経路が無い場合）に使う経路表の番号。
pub const ROUTE_TABLE: u32 = 100;
/// 経路表を引くルールの優先度。LAN から来た通信は main より先、ルーター自身の通信は main・default より後。
pub const RULE_PREF_LAN: u32 = 1000;
pub const RULE_PREF_SELF: u32 = 32800;
/// 予備の回線の経路表の番号。
pub const BACKUP_TABLE: u32 = 101;
/// 予備の回線に切り替えているあいだの `ip rule`（主回線の rule より先に評価される番号）。
pub const RULE_PREF_BACKUP_LAN: u32 = 999;
/// 主回線の監視の ping（印つき）に、主回線の経路表を引かせる `ip rule`。
pub const RULE_PREF_MONITOR: u32 = 998;
/// 予備の回線に切り替わっているあいだ、予備の回線の DNS サーバー宛ての通信（ルーター自身の DNS の中継）に、
/// 予備の回線の経路表を引かせる `ip rule`。main の経路表に既定の経路（管理用のネットワーク）があっても、
/// 予備の回線の IF から出るようにする。
pub const RULE_PREF_BACKUP_DNS: u32 = 997;
pub const RULE_PREF_BACKUP_SELF: u32 = 32799;
/// 予備の回線の masquerade のテーブル（ip）。
pub const BACKUP_NAT_TABLE: &str = "mapex_backup";
/// 予備の回線の既定の経路の metric（経路表には、これより優先度の低い unreachable を常に置く）。
const BACKUP_ROUTE_METRIC: &str = "10";

type Argv = Vec<String>;

fn argv(args: &[&str]) -> Argv {
    args.iter().map(|s| s.to_string()).collect()
}

/// `net up` の gratuitous ARP：リンクが上がるのを待つ時間と、送る間隔。XDP を載せるときのリンク断の後は、
/// `mapex run` がもう一度送る
const GARP_WAIT: Duration = Duration::from_secs(3);
const GARP_INTERVAL: Duration = Duration::from_millis(200);

/// 1 つの手順。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// sysctl の値を設定する（すでにその値なら何もしない）
    Sysctl { key: String, value: String },
    /// IF を UP にする（すでに UP なら何もしない）
    LinkUp { iface: String },
    /// アドレスを付ける（すでにあれば何もしない）。`addr` は `192.168.1.1/24` の形。
    /// `nodad` は、IPv6 の重複検出を待たずに使えるようにする
    Addr {
        iface: String,
        addr: String,
        nodad: bool,
    },
    /// コマンドを実行する。`undo` は元に戻すコマンド（無ければ、ほかの手順の取り消しで一緒に消える）
    Cmd { run: Argv, undo: Option<Argv> },
    /// nftables のテーブルを追加する（同じ名前のテーブルがすでにあれば失敗する）
    Nft {
        family: String,
        table: String,
        ruleset: String,
    },
    /// ファイルを置く（すでにあれば上書きする）。取り消しは、ファイルを消す。`reload` は、置いた後と
    /// 消した後に実行するコマンド（空なら実行しない）
    File {
        path: PathBuf,
        content: String,
        reload: Argv,
        /// 認証情報を含む（権限 600 で置き、内容を表示しない）
        secret: bool,
    },
    /// UDP（IPv4）の RSS の対象にポートを加える（NIC が対応していなければ何もしない）
    RssUdp4 { iface: String },
    /// LRO が off であることを確認する（on なら警告を出す。変更はしない）
    CheckLro { iface: String },
    /// IF に付いている IPv4 アドレスの gratuitous ARP を送る（端末が覚えている、前のルーターの MAC アドレスを
    /// 置き換えさせる）。リンクが上がるまで数秒だけ待ち、上がらなければ送らずに続ける。失敗しても続ける
    GratuitousArp { iface: String },
    /// 警告を表示する（何も変更しない）
    Warn { text: String },
}

impl Step {
    /// 表示用の説明。
    pub fn describe(&self) -> String {
        match self {
            Step::Sysctl { key, value } => format!("sysctl {key}={value}"),
            Step::LinkUp { iface } => format!("ip link set {iface} up"),
            Step::Addr { iface, addr, nodad } => {
                format!(
                    "ip addr add {addr} dev {iface}{}",
                    if *nodad { " nodad" } else { "" }
                )
            }
            Step::Cmd { run, .. } => run.join(" "),
            Step::Nft {
                family,
                table,
                ruleset,
            } => {
                format!("nft -f -  # table {family} {table}\n{}", indent(ruleset))
            }
            Step::File {
                path,
                content,
                reload,
                secret,
            } => format!(
                "write {}{}\n{}",
                path.display(),
                if reload.is_empty() {
                    String::new()
                } else {
                    format!("  # その後 {}", reload.join(" "))
                },
                if *secret {
                    indent("（認証情報を含むので、内容は表示しない。権限 600 で置く）")
                } else {
                    indent(content)
                }
            ),
            Step::RssUdp4 { iface } => format!("ethtool -N {iface} rx-flow-hash udp4 sdfn"),
            Step::CheckLro { iface } => format!("# 確認：{iface} の LRO が off"),
            Step::GratuitousArp { iface } => {
                format!("# gratuitous ARP を {iface} から送る（付いている IPv4 アドレス。3 回）")
            }
            Step::Warn { text } => format!("# 警告：{text}"),
        }
    }
}

fn indent(text: &str) -> String {
    text.lines().map(|l| format!("    {l}\n")).collect()
}

/// 通常経路の SNAT に使うポートの範囲。XDP で転送する場合は、残したポート（末尾）だけ。
pub fn kernel_port_ranges(
    settings: &Settings,
    params: &MapParams,
) -> anyhow::Result<Vec<(u16, u16)>> {
    let slots = settings.xdp_slots()?;
    let skip = (slots / params.ports.block_size()) as usize;
    Ok(params
        .ports
        .ranges()
        .skip(skip)
        .map(|r| (*r.start(), *r.end()))
        .collect())
}

/// NAT のテーブル（SNAT、MSS の書き換え、NAT されなかったパケットの破棄）。
pub fn nat_ruleset(settings: &Settings, ipv4: Ipv4Addr, ranges: &[(u16, u16)]) -> String {
    let tun = TUNNEL_IFACE;
    let mut s = String::new();
    let _ = writeln!(s, "table ip {NAT_TABLE} {{");
    let _ = writeln!(s, "    counter not_natted {{ }}");
    let _ = writeln!(s);
    let _ = writeln!(s, "    chain postrouting {{");
    let _ = writeln!(
        s,
        "        type nat hook postrouting priority srcnat; policy accept;"
    );
    if !ranges.is_empty() {
        // 新しい通信ごとに、ポートの範囲（ブロック）を順番に選ぶ
        let vmap: Vec<String> = (0..ranges.len())
            .map(|i| format!("{i} : jump ps{i}"))
            .collect();
        let _ = writeln!(
            s,
            "        oifname \"{tun}\" meta l4proto {{ tcp, udp, icmp }} numgen inc mod {} vmap {{ {} }}",
            ranges.len(),
            vmap.join(", ")
        );
    }
    let _ = writeln!(s, "    }}");
    for (i, (lo, hi)) in ranges.iter().enumerate() {
        let _ = writeln!(s, "    chain ps{i} {{");
        for proto in ["tcp", "udp", "icmp"] {
            let _ = writeln!(s, "        meta l4proto {proto} snat to {ipv4}:{lo}-{hi}");
        }
        let _ = writeln!(s, "    }}");
    }
    let _ = writeln!(s, "    chain forward {{");
    let _ = writeln!(
        s,
        "        type filter hook forward priority mangle; policy accept;"
    );
    if settings.mss != 0 {
        let mss = settings.mss;
        for dir in ["oifname", "iifname"] {
            let _ = writeln!(
                s,
                "        {dir} \"{tun}\" tcp flags syn tcp option maxseg size > {mss} tcp option maxseg size set {mss}"
            );
        }
    }
    let _ = writeln!(s, "        # NAT できないプロトコルは BR に送らない");
    let _ = writeln!(
        s,
        "        oifname \"{tun}\" meta l4proto != {{ tcp, udp, icmp }} drop"
    );
    let _ = writeln!(s, "    }}");
    let _ = writeln!(s, "    chain leak_guard {{");
    let _ = writeln!(
        s,
        "        # SNAT されなかったパケット（LAN のアドレスのまま）を BR に送らない"
    );
    let _ = writeln!(
        s,
        "        type filter hook postrouting priority srcnat + 10; policy accept;"
    );
    let _ = writeln!(
        s,
        "        oifname \"{tun}\" ip saddr != {ipv4} counter name not_natted drop"
    );
    let _ = writeln!(s, "    }}");
    let _ = writeln!(s, "}}");
    s
}

/// ルーター自身宛ての通信の制限と、転送の制限のテーブル。
///
/// - WAN 側：近隣探索・RA・ICMPv6 のエラー、DHCPv6 クライアント宛て、BR からの IPv4-in-IPv6 だけを通す
/// - トンネルから届いた、ルーター自身宛ての新しい通信は破棄する
/// - 管理用の IF：SSH と ping（と、アドレスの設定に要る通信）だけを通す
/// - LAN 側：制限しない
/// - 転送：管理用の IF との間、WAN の IF との間（トンネルを通らないもの）は破棄する
/// - LAN 側へネイティブ IPv6 を提供する設定（`[lan_ipv6]`）では、LAN と WAN の間の IPv6 だけを通す：
///   LAN → WAN は、送信元が LAN 側の /64（集合 `lan6`。プレフィックスを受け取ったときに入れる）のもの。
///   WAN → LAN は、LAN から始まった通信の戻りと、それに関係する ICMPv6 のエラーだけ（新しい通信は破棄する）
pub fn fw_ruleset(settings: &Settings, br: Ipv6Addr) -> String {
    let (tun, wan, lan) = (TUNNEL_IFACE, &settings.wan_iface, &settings.lan_iface);
    let lan6 = settings.lan_ipv6_subnet.is_some();
    let mgmt: Vec<String> = settings
        .mgmt_ifaces
        .iter()
        .map(|i| format!("\"{i}\""))
        .collect();
    let mgmt_set = format!("{{ {} }}", mgmt.join(", "));
    const ND: &str = "nd-neighbor-solicit, nd-neighbor-advert, nd-router-advert";
    const ERRORS: &str =
        "destination-unreachable, packet-too-big, time-exceeded, parameter-problem";
    let mut s = String::new();
    let _ = writeln!(s, "table inet {FW_TABLE} {{");
    let _ = writeln!(s, "    counter wan_dropped {{ }}");
    let _ = writeln!(s, "    counter tunnel_dropped {{ }}");
    let _ = writeln!(s, "    counter mgmt_dropped {{ }}");
    let _ = writeln!(s, "    counter forward_dropped {{ }}");
    let _ = writeln!(s, "    counter forward_tunnel_dropped {{ }}");
    let segs = &settings.segments.segments;
    if !segs.is_empty() {
        let _ = writeln!(s, "    counter segment_dropped {{ }}");
        let _ = writeln!(s, "    counter segment_input_dropped {{ }}");
    }
    let backup = settings.backup.as_ref().map(|b| b.iface.as_str());
    if backup.is_some() {
        let _ = writeln!(s, "    counter backup_dropped {{ }}");
        let _ = writeln!(s, "    counter backup_input_dropped {{ }}");
    }
    if lan6 {
        let _ = writeln!(s, "    counter forward6_dropped {{ }}");
        let _ = writeln!(s, "    counter forward6_spoofed {{ }}");
        // LAN 側の /64。プレフィックスで決まるので、中身は後から入れる
        let _ = writeln!(s, "    set {LAN6_SET} {{");
        let _ = writeln!(s, "        type ipv6_addr");
        let _ = writeln!(s, "        flags interval");
        let _ = writeln!(s, "    }}");
    }
    let _ = writeln!(s);
    // トンネルの外側のパケット（BR との IPv4-in-IPv6）は、conntrack の対象にしない
    let _ = writeln!(s, "    chain raw_prerouting {{");
    let _ = writeln!(
        s,
        "        type filter hook prerouting priority raw; policy accept;"
    );
    let _ = writeln!(
        s,
        "        iifname \"{wan}\" ip6 saddr {br} meta l4proto 4 notrack"
    );
    let _ = writeln!(s, "    }}");
    let _ = writeln!(s, "    chain raw_output {{");
    let _ = writeln!(
        s,
        "        type filter hook output priority raw; policy accept;"
    );
    let _ = writeln!(s, "        ip6 daddr {br} meta l4proto 4 notrack");
    let _ = writeln!(s, "    }}");
    let _ = writeln!(s, "    chain input {{");
    let _ = writeln!(
        s,
        "        type filter hook input priority filter; policy accept;"
    );
    let _ = writeln!(s, "        iifname \"lo\" accept");
    let _ = writeln!(s, "        ct state established,related accept");
    let _ = writeln!(s, "        iifname \"{wan}\" jump in_wan");
    let _ = writeln!(
        s,
        "        iifname \"{tun}\" counter name tunnel_dropped drop"
    );
    if !mgmt.is_empty() {
        let _ = writeln!(s, "        iifname {mgmt_set} jump in_mgmt");
    }
    for seg in segs.iter().filter(|g| !g.input_open) {
        let _ = writeln!(s, "        iifname \"{}\" jump in_segment", seg.iface);
    }
    if let Some(bk) = backup {
        let _ = writeln!(s, "        iifname \"{bk}\" jump in_backup");
    }
    let _ = writeln!(s, "    }}");
    if backup.is_some() {
        // 予備の回線の IF：DHCP クライアント宛てだけ（応答は input の先頭で通している）
        let _ = writeln!(s, "    chain in_backup {{");
        let _ = writeln!(s, "        udp sport 67 udp dport 68 accept");
        let _ = writeln!(s, "        counter name backup_input_dropped drop");
        let _ = writeln!(s, "    }}");
    }
    if segs.iter().any(|g| !g.input_open) {
        // 家の LAN 以外のセグメントからのルーター自身宛て：ping と近隣探索だけ（応答は input の先頭で通している）
        let _ = writeln!(s, "    chain in_segment {{");
        let _ = writeln!(s, "        icmp type echo-request accept");
        let _ = writeln!(
            s,
            "        icmpv6 type {{ echo-request, {ND}, {ERRORS} }} accept"
        );
        // セグメントへ提供するサービス（[[segments]] services）
        for seg in segs.iter().filter(|g| !g.input_open) {
            if seg.dns {
                let _ = writeln!(
                    s,
                    "        iifname \"{}\" meta l4proto {{ tcp, udp }} th dport 53 accept",
                    seg.iface
                );
            }
            if seg.ntp {
                let _ = writeln!(s, "        iifname \"{}\" udp dport 123 accept", seg.iface);
            }
        }
        let _ = writeln!(s, "        counter name segment_input_dropped drop");
        let _ = writeln!(s, "    }}");
    }
    let _ = writeln!(s, "    chain in_wan {{");
    let _ = writeln!(s, "        icmpv6 type {{ {ND}, {ERRORS} }} accept");
    let _ = writeln!(s, "        udp dport 546 accept");
    let _ = writeln!(s, "        ip6 saddr {br} meta l4proto 4 accept");
    let _ = writeln!(s, "        counter name wan_dropped drop");
    let _ = writeln!(s, "    }}");
    if !mgmt.is_empty() {
        let _ = writeln!(s, "    chain in_mgmt {{");
        let _ = writeln!(s, "        tcp dport 22 accept");
        let _ = writeln!(s, "        icmp type echo-request accept");
        let _ = writeln!(
            s,
            "        icmpv6 type {{ echo-request, {ND}, {ERRORS} }} accept"
        );
        let _ = writeln!(s, "        udp dport {{ 68, 546 }} accept");
        if settings.snmp.is_some() {
            // SNMP（待ち受けるアドレスと、クエリを受ける送信元は、snmpd の設定で絞る）
            let _ = writeln!(s, "        udp dport 161 accept");
        }
        let _ = writeln!(s, "        counter name mgmt_dropped drop");
        let _ = writeln!(s, "    }}");
    }
    let _ = writeln!(s, "    chain forward {{");
    let _ = writeln!(
        s,
        "        type filter hook forward priority filter; policy accept;"
    );
    if !mgmt.is_empty() {
        let _ = writeln!(
            s,
            "        iifname {mgmt_set} counter name forward_dropped drop"
        );
        let _ = writeln!(
            s,
            "        oifname {mgmt_set} counter name forward_dropped drop"
        );
    }
    if let Some(bk) = backup {
        // 予備の回線：LAN 側（家の LAN と、インターネットへ出すセグメント）からの IPv4 と、その応答だけを通す
        let from: Vec<String> = std::iter::once(lan.as_str())
            .chain(segs.iter().filter(|g| g.internet).map(|g| g.iface.as_str()))
            .map(|i| format!("\"{i}\""))
            .collect();
        let _ = writeln!(
            s,
            "        iifname \"{bk}\" ct state established,related accept"
        );
        let _ = writeln!(
            s,
            "        iifname \"{bk}\" counter name backup_dropped drop"
        );
        let _ = writeln!(
            s,
            "        oifname \"{bk}\" meta nfproto ipv4 iifname {{ {} }} accept",
            from.join(", ")
        );
        let _ = writeln!(
            s,
            "        oifname \"{bk}\" counter name backup_dropped drop"
        );
    }
    if lan6 {
        let _ = writeln!(
            s,
            "        meta nfproto ipv6 iifname \"{lan}\" oifname \"{wan}\" jump forward6_out"
        );
        let _ = writeln!(
            s,
            "        meta nfproto ipv6 iifname \"{wan}\" oifname \"{lan}\" jump forward6_in"
        );
    }
    let _ = writeln!(
        s,
        "        iifname \"{wan}\" counter name forward_dropped drop"
    );
    let _ = writeln!(
        s,
        "        oifname \"{wan}\" counter name forward_dropped drop"
    );
    if !segs.is_empty() {
        // インターネットへ出さないセグメントは、トンネルとの間の転送を破棄する
        for seg in segs.iter().filter(|g| !g.internet) {
            for dir in ["iifname", "oifname"] {
                let other = if dir == "iifname" {
                    "oifname"
                } else {
                    "iifname"
                };
                let _ = writeln!(
                    s,
                    "        {dir} \"{}\" {other} \"{tun}\" counter name segment_dropped drop",
                    seg.iface
                );
            }
        }
        // LAN 側のセグメントの間（家の LAN を含む）の転送は、forward_segment で決める
        let side: Vec<&str> = std::iter::once(lan.as_str())
            .chain(segs.iter().map(|g| g.iface.as_str()))
            .collect();
        for a in &side {
            for b in side.iter().filter(|b| *b != a) {
                let _ = writeln!(
                    s,
                    "        iifname \"{a}\" oifname \"{b}\" jump forward_segment"
                );
            }
        }
    }
    // トンネルから届いて転送されるのは、LAN 側から始まった通信の戻り（と、それに関係する ICMP のエラー）だけ。
    // 外から LAN 側のアドレス宛てに始まる通信は破棄する（XDP を載せていないあいだは、BR のアドレスを送信元にした
    // IPv4-in-IPv6 の内側のパケットが、そのまま通常経路の転送に届くため）
    let _ = writeln!(
        s,
        "        iifname \"{tun}\" ct state established,related accept"
    );
    let _ = writeln!(
        s,
        "        iifname \"{tun}\" counter name forward_tunnel_dropped drop"
    );
    let _ = writeln!(s, "    }}");
    if !segs.is_empty() {
        // 既定は破棄。許可は [[forward_rules]] に書いた順に評価する。応答は常に通す
        let _ = writeln!(s, "    chain forward_segment {{");
        let _ = writeln!(s, "        ct state established,related accept");
        for rule in &settings.segments.rules {
            let _ = writeln!(s, "        {}", rule.nft());
        }
        let _ = writeln!(s, "        counter name segment_dropped drop");
        let _ = writeln!(s, "    }}");
    }
    if lan6 {
        // LAN → WAN
        let _ = writeln!(s, "    chain forward6_out {{");
        let _ = writeln!(
            s,
            "        ip6 saddr != @{LAN6_SET} counter name forward6_spoofed drop"
        );
        // 端末が IPv4-in-IPv6 を直接送ることは認めない（BR との通信は mapex だけが行う）
        let _ = writeln!(
            s,
            "        ip6 nexthdr 4 counter name forward6_dropped drop"
        );
        let _ = writeln!(s, "        accept");
        let _ = writeln!(s, "    }}");
        // WAN → LAN
        let _ = writeln!(s, "    chain forward6_in {{");
        let _ = writeln!(
            s,
            "        ip6 daddr != @{LAN6_SET} counter name forward6_dropped drop"
        );
        let _ = writeln!(s, "        ct state established,related accept");
        let _ = writeln!(s, "        counter name forward6_dropped drop");
        let _ = writeln!(s, "    }}");
    }
    let _ = writeln!(s, "}}");
    s
}

/// LAN 側へネイティブ IPv6 を提供する設定で、プレフィックスで決まる手順
/// （LAN の IF のアドレス、受け取ったプレフィックス全体への unreachable の経路、フィルターの集合）。
/// 提供しない設定では空。
pub fn plan_lan6(settings: &Settings, prefix: &Ipv6Prefix) -> Vec<Step> {
    let subnet = match settings.lan_ipv6_prefix(prefix) {
        Ok(Some(subnet)) => subnet,
        Ok(None) => return Vec::new(),
        // 受け取ったプレフィックスに割り当てる /64 が無い場合は、IPv6 だけを提供しない（IPv4 は止めない）
        Err(e) => {
            return vec![Step::Warn {
                text: format!("LAN 側の IPv6 を設定しない：{e}"),
            }];
        }
    };
    let lan = &settings.lan_iface;
    let addr = format!("{}/64", mapex_core::lan_router_address(&subnet));
    let (prefix, subnet) = (prefix.to_string(), subnet.to_string());
    let element = format!("{{ {subnet} }}");
    vec![
        // フィルターの集合を先に入れる（アドレスを付けた時点で、転送が始まるため）
        Step::Cmd {
            run: argv(&[
                "nft", "add", "element", "inet", FW_TABLE, LAN6_SET, &element,
            ]),
            undo: Some(argv(&[
                "nft", "delete", "element", "inet", FW_TABLE, LAN6_SET, &element,
            ])),
        },
        // 割り当てていない /64 宛てのパケットを、既定の経路で上流へ戻さない（上流との間の往復を防ぐ）
        Step::Cmd {
            run: argv(&["ip", "-6", "route", "add", "unreachable", &prefix]),
            undo: Some(argv(&["ip", "-6", "route", "del", "unreachable", &prefix])),
        },
        Step::Addr {
            iface: lan.clone(),
            addr,
            nodad: false,
        },
    ]
}

/// 実行する手順をすべて返す（プレフィックスによらない部分 + プレフィックスで決まる部分）。
#[cfg(test)]
pub fn plan(settings: &Settings, params: &MapParams) -> anyhow::Result<Vec<Step>> {
    let mut steps = plan_base(settings);
    steps.extend(plan_map(settings, params)?);
    Ok(steps)
}

/// プレフィックスによらない手順（ルーター自身宛ての通信の制限、NIC、IF、LAN のアドレス）。
pub fn plan_base(settings: &Settings) -> Vec<Step> {
    let (wan, lan) = (&settings.wan_iface, &settings.lan_iface);
    let mut steps = Vec::new();

    // ルーター自身宛ての通信の制限は、IF を UP にする前に入れる
    steps.push(Step::Nft {
        family: "inet".into(),
        table: FW_TABLE.into(),
        ruleset: fw_ruleset(settings, settings.rule.br_address),
    });
    if settings.datapath == Datapath::Xdp {
        steps.push(Step::CheckLro { iface: wan.clone() });
        steps.push(Step::CheckLro { iface: lan.clone() });
        steps.push(Step::RssUdp4 { iface: lan.clone() });
    }
    steps.extend(mgmt_arp_steps(&settings.mgmt_ifaces, |iface| {
        Path::new(&format!("/proc/sys/net/ipv4/conf/{iface}")).exists()
    }));
    steps.push(Step::Sysctl {
        key: "net.ipv4.ip_forward".into(),
        value: "1".into(),
    });
    if settings.lan_ipv6_subnet.is_some() {
        // LAN と WAN の間で IPv6 を転送する（通常経路。XDP は IPv6 を通常経路へ渡す）
        steps.push(Step::Sysctl {
            key: "net.ipv6.conf.all.forwarding".into(),
            value: "1".into(),
        });
    }
    steps.push(Step::LinkUp { iface: lan.clone() });
    if let Some((addr, len)) = settings.lan_address {
        steps.push(Step::Addr {
            iface: lan.clone(),
            addr: format!("{addr}/{len}"),
            nodad: false,
        });
        steps.push(Step::GratuitousArp { iface: lan.clone() });
    }
    plan_backup(settings, &mut steps);
    plan_segments(settings, &mut steps);
    steps.push(Step::LinkUp { iface: wan.clone() });
    // 時刻（[ntp]）：chrony の既定の設定に、LAN 側への提供などの断片を足す。LAN の IF の設定の後に置く
    if let Some(content) = settings.lan_services.chrony_fragment_content(lan) {
        steps.push(Step::File {
            path: settings.lan_services.chrony_fragment.clone(),
            content,
            reload: settings.lan_services.chrony_restart.clone(),
            secret: false,
        });
    }
    // ルーター自身の名前解決（[dns] use_for_router）：systemd-resolved の上流を、自分の DNS の中継にする
    if let Some(content) = settings.lan_services.resolved_fragment_content() {
        steps.push(Step::File {
            path: settings.lan_services.resolved_fragment.clone(),
            content,
            reload: settings.lan_services.resolved_reload.clone(),
            secret: false,
        });
    }
    // ログの転送（[syslog]）：rsyslog の既定の設定に、断片を足す。
    // SNMP（[snmp]）の設定は、専用の unit（mapex-snmpd）が mapex svc gen snmpd で生成する（ここでは置かない）
    if let Some(sl) = &settings.syslog {
        steps.push(Step::File {
            path: sl.fragment.clone(),
            content: sl.fragment_content(),
            reload: sl.restart.clone(),
            secret: false,
        });
    }
    steps
}

/// セグメントの IF の設定と、静的経路（`[[segments]]`・`[[routes]]`。どちらも無ければ何も足さない）。
///
/// LAN 側から来た通信は、`ip rule` でトンネルの経路表を先に引く。その経路表には既定の経路しか無いので、
/// 別のセグメント宛てと静的経路の宛先が BR へ送られないよう、接続経路と静的経路をこの経路表にも入れる
/// （main の接続経路は、アドレスを付けたときにカーネルが入れる）。
fn plan_segments(settings: &Settings, steps: &mut Vec<Step>) {
    let sg = &settings.segments;
    if sg.segments.is_empty() && sg.routes.is_empty() {
        return;
    }
    for seg in &sg.segments {
        steps.push(Step::LinkUp {
            iface: seg.iface.clone(),
        });
        steps.push(Step::Addr {
            iface: seg.iface.clone(),
            addr: format!("{}/{}", seg.address, seg.prefix_len),
            nodad: false,
        });
        steps.push(Step::GratuitousArp {
            iface: seg.iface.clone(),
        });
    }
    // LAN 側から来た通信が引く経路表：トンネル（主回線）と、予備の回線（設定したときだけ）
    let mut tables = vec![Some(ROUTE_TABLE)];
    if settings.backup.is_some() {
        tables.push(Some(BACKUP_TABLE));
    }
    // 接続経路。セグメントがあるときだけ（家の LAN だけなら、従来どおり入れない）
    if !sg.segments.is_empty() {
        for table in &tables {
            if let Some((addr, len)) = settings.lan_address {
                let net = Ipv4Addr::from(u32::from(addr) & !(u32::MAX >> len));
                steps.push(route_step(
                    &[&format!("{net}/{len}"), "dev", &settings.lan_iface],
                    *table,
                ));
            }
            for seg in &sg.segments {
                let net = seg.network();
                steps.push(route_step(
                    &[&format!("{}/{}", net.addr(), net.len()), "dev", &seg.iface],
                    *table,
                ));
            }
        }
    }
    for r in &sg.routes {
        let to = format!("{}/{}", r.to.addr(), r.to.len());
        let via = r.via.to_string();
        let spec = [to.as_str(), "via", via.as_str(), "dev", r.iface.as_str()];
        steps.push(route_step(&spec, None));
        for table in &tables {
            steps.push(route_step(&spec, *table));
        }
    }
}

/// `ip route add <spec> [table <番号>]`（戻すときは del）。
fn route_step(spec: &[&str], table: Option<u32>) -> Step {
    let with = |verb: &str| -> Argv {
        let mut v = argv(&["ip", "route", verb]);
        v.extend(spec.iter().map(|s| s.to_string()));
        if let Some(t) = table {
            v.extend(["table".to_string(), t.to_string()]);
        }
        v
    };
    Step::Cmd {
        run: with("add"),
        undo: Some(with("del")),
    }
}

/// 予備の回線（`[backup]`。無効なら何も足さない）のうち、切り替えによらない手順。
///
/// 予備の回線の経路表には、優先度の低い unreachable の既定の経路を常に置く。DHCP で既定の経路を
/// 受け取っていないあいだに切り替わっても、LAN 側の通信が main の経路表（管理用の既定の経路）へ進まない。
fn plan_backup(settings: &Settings, steps: &mut Vec<Step>) {
    let Some(b) = &settings.backup else {
        return;
    };
    let table = BACKUP_TABLE.to_string();
    // 予備の回線は IPv4 だけ。RA を受けて、ルーター自身の IPv6 の既定の経路が入らないようにする
    steps.push(Step::Sysctl {
        key: format!("net.ipv6.conf.{}.disable_ipv6", b.iface),
        value: "1".into(),
    });
    steps.push(Step::LinkUp {
        iface: b.iface.clone(),
    });
    steps.push(Step::Cmd {
        run: argv(&[
            "ip",
            "route",
            "replace",
            "unreachable",
            "default",
            "metric",
            "4294967295",
            "table",
            &table,
        ]),
        // DHCP のフックが入れた既定の経路も、ここで消える
        undo: Some(argv(&["ip", "route", "flush", "table", &table])),
    });
    // 監視の ping は、予備の回線に切り替わっているあいだも主回線の経路表を引く
    let mark = format!("{:#x}", crate::backup::MONITOR_MARK);
    let rule = |verb: &str| {
        argv(&[
            "ip",
            "rule",
            verb,
            "pref",
            &RULE_PREF_MONITOR.to_string(),
            "fwmark",
            &mark,
            "lookup",
            &ROUTE_TABLE.to_string(),
        ])
    };
    steps.push(Step::Cmd {
        run: rule("add"),
        undo: Some(rule("del")),
    });
    // net up より前に DHCP で受け取っていた場合
    if let Ok(Some(lease)) = crate::backup::read(&b.state) {
        steps.push(Step::Cmd {
            run: backup_route_argv("replace", &b.iface, Some(lease.gateway)),
            undo: None,
        });
    }
    let mut ruleset = String::new();
    let _ = writeln!(ruleset, "table ip {BACKUP_NAT_TABLE} {{");
    let _ = writeln!(ruleset, "    chain postrouting {{");
    let _ = writeln!(
        ruleset,
        "        type nat hook postrouting priority srcnat; policy accept;"
    );
    let _ = writeln!(ruleset, "        oifname \"{}\" masquerade", b.iface);
    let _ = writeln!(ruleset, "    }}");
    let _ = writeln!(ruleset, "}}");
    steps.push(Step::Nft {
        family: "ip".into(),
        table: BACKUP_NAT_TABLE.into(),
        ruleset,
    });
}

fn backup_route_argv(verb: &str, iface: &str, gateway: Option<Ipv4Addr>) -> Argv {
    let mut v = argv(&["ip", "route", verb, "default"]);
    if let Some(gw) = gateway {
        v.extend([
            "via".to_string(),
            gw.to_string(),
            "dev".into(),
            iface.into(),
        ]);
    }
    v.extend(argv(&[
        "metric",
        BACKUP_ROUTE_METRIC,
        "table",
        &BACKUP_TABLE.to_string(),
    ]));
    v
}

/// 予備の回線へ切り替える手順（`ip rule`）。主回線の rule より先に評価される番号で入れる。
/// 対象は、家の LAN とインターネットへ出すセグメントから来た通信と、ほかに経路が無いルーター自身の通信。
/// 監視の ping はトンネルの IF に固定するので、この rule に当たらず、主回線を通る。
pub fn plan_backup_switch(settings: &Settings) -> Vec<Step> {
    let table = BACKUP_TABLE.to_string();
    let mut selectors = vec![(
        RULE_PREF_BACKUP_LAN,
        vec!["iif", settings.lan_iface.as_str()],
    )];
    for seg in settings.segments.segments.iter().filter(|g| g.internet) {
        selectors.push((RULE_PREF_BACKUP_LAN, vec!["iif", seg.iface.as_str()]));
    }
    selectors.push((RULE_PREF_BACKUP_SELF, vec![]));
    selectors
        .into_iter()
        .map(|(pref, selector)| {
            let pref = pref.to_string();
            let with = |verb: &str| -> Argv {
                let mut v = argv(&["ip", "rule", verb, "pref", &pref]);
                v.extend(selector.iter().map(|s| s.to_string()));
                v.extend(["lookup".to_string(), table.clone()]);
                v
            };
            Step::Cmd {
                run: with("add"),
                undo: Some(with("del")),
            }
        })
        .collect()
}

/// 予備の回線の DNS サーバー宛ての通信に、予備の回線の経路表を引かせる `ip rule`（サーバーごとに 1 つ）。
pub fn plan_backup_dns(dns: &[Ipv4Addr]) -> Vec<Step> {
    let (pref, table) = (RULE_PREF_BACKUP_DNS.to_string(), BACKUP_TABLE.to_string());
    let mut seen = Vec::new();
    dns.iter()
        .filter(|a| {
            let new = !seen.contains(*a);
            seen.push(**a);
            new
        })
        .map(|a| {
            let to = format!("{a}/32");
            let with = |verb: &str| {
                argv(&[
                    "ip", "rule", verb, "pref", &pref, "to", &to, "lookup", &table,
                ])
            };
            Step::Cmd {
                run: with("add"),
                undo: Some(with("del")),
            }
        })
        .collect()
}

/// 予備の回線の DNS サーバー宛ての `ip rule` を戻す手順の状態ファイル（切り替えの状態ファイルとは別。
/// 切り替わっているあいだに DHCP で受け取った DNS サーバーが変わったら、これだけを作り直す）。
fn backup_dns_state_path(state_path: &Path) -> PathBuf {
    let mut name = state_path.as_os_str().to_owned();
    name.push(".backup-dns");
    PathBuf::from(name)
}

/// 予備の回線の DNS サーバー宛ての `ip rule` を、現在の状態（切り替わっているか、受け取った DNS サーバー）に合わせる。
/// 状態ファイルのロックを持っている側から呼ぶ。
fn sync_backup_dns(settings: &Settings, state_path: &Path) -> anyhow::Result<()> {
    let path = backup_dns_state_path(state_path);
    let want: Vec<Ipv4Addr> = match &settings.backup {
        Some(b) if backup_active(state_path) => crate::backup::read(&b.state)?
            .map(|l| l.dns)
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let steps = plan_backup_dns(&want);
    if path.exists() {
        // 同じ内容なら、そのままにする
        let applied = std::fs::read_to_string(&path).unwrap_or_default();
        let same = steps.len() == applied.lines().filter(|l| !l.starts_with('#')).count()
            && steps.iter().all(|st| match st {
                Step::Cmd { undo: Some(u), .. } => applied.lines().any(|l| l == u.join("\t")),
                _ => false,
            });
        if same {
            return Ok(());
        }
        let failed = down(&path)?;
        if failed > 0 {
            bail!("予備の回線の DNS サーバー宛ての ip rule を戻すコマンドが {failed} 件失敗した");
        }
    }
    if !steps.is_empty() {
        up(&steps, &path, Some("#backup-dns"))?;
    }
    Ok(())
}

/// DHCP で受け取った内容が変わったときに、予備の回線の DNS サーバー宛ての `ip rule` を合わせる
/// （`mapex backup hook` が呼ぶ）。`net up` が実行されていなければ何もしない。
pub fn backup_dns_refresh(settings: &Settings, state_path: &Path) -> anyhow::Result<()> {
    let Some(_lock) = lock(state_path) else {
        return Ok(());
    };
    sync_backup_dns(settings, state_path)
}

/// 予備の回線へ切り替えているあいだだけある状態ファイル（切り替えの `ip rule` を戻す手順）。
pub fn backup_state_path(state_path: &Path) -> PathBuf {
    let mut name = state_path.as_os_str().to_owned();
    name.push(".backup");
    PathBuf::from(name)
}

/// 予備の回線へ切り替わっているか。
pub fn backup_active(state_path: &Path) -> bool {
    backup_state_path(state_path).exists()
}

/// 予備の回線へ切り替える（`to_backup`）・主回線へ戻す。`net up` が実行されていなければ何もしない（戻り値は false）。
pub fn backup_switch(
    settings: &Settings,
    state_path: &Path,
    to_backup: bool,
) -> anyhow::Result<bool> {
    let Some(_lock) = lock(state_path) else {
        return Ok(false);
    };
    if !state_path.exists() {
        return Ok(false);
    }
    let path = backup_state_path(state_path);
    match (to_backup, path.exists()) {
        (true, false) => {
            up(&plan_backup_switch(settings), &path, Some("#backup"))?;
            sync_backup_dns(settings, state_path)?;
        }
        (false, true) => {
            let dns = backup_dns_state_path(state_path);
            let mut failed = 0;
            if dns.exists() {
                failed += down(&dns)?;
            }
            failed += down(&path)?;
            if failed > 0 {
                bail!("予備の回線への切り替えを元に戻すコマンドが {failed} 件失敗した");
            }
        }
        _ => {}
    }
    Ok(true)
}

/// 予備の回線の既定の経路を入れる（`gateway` が None なら消す）。`net up` が実行されていなければ何もしない。
pub fn backup_route(
    settings: &Settings,
    state_path: &Path,
    gateway: Option<Ipv4Addr>,
) -> anyhow::Result<bool> {
    let Some(b) = &settings.backup else {
        return Ok(false);
    };
    let Some(_lock) = lock(state_path) else {
        return Ok(false);
    };
    if !state_path.exists() {
        return Ok(false);
    }
    match gateway {
        Some(_) => {
            output(&backup_route_argv("replace", &b.iface, gateway), None)?;
        }
        // 入っていなければ失敗するが、問題ない
        None => {
            let _ = output(&backup_route_argv("del", &b.iface, None), None);
        }
    }
    Ok(true)
}

/// 受け取ったプレフィックスで決まる手順（CE アドレス、トンネル、経路、NAT）。
pub fn plan_map(settings: &Settings, params: &MapParams) -> anyhow::Result<Vec<Step>> {
    let (wan, lan, tun) = (&settings.wan_iface, &settings.lan_iface, TUNNEL_IFACE);
    let table = ROUTE_TABLE.to_string();
    let ranges = kernel_port_ranges(settings, params)?;
    let ce = params.ce_address.to_string();
    let br = params.br_address.to_string();
    let mut steps = Vec::new();
    // NAT のテーブルは、トンネルへ転送する設定（経路、ip rule）より先に入れる。後にすると、そのあいだに
    // 転送されたパケットが、LAN のアドレスのまま BR へ送られる（ルールは IF の名前で書くので、トンネルより先に作れる）
    steps.push(Step::Nft {
        family: "ip".into(),
        table: NAT_TABLE.into(),
        ruleset: nat_ruleset(settings, params.ipv4, &ranges),
    });
    // CE アドレスは計算で決まる値。重複検出の完了（1〜2 秒）を待たずにトンネルで使えるようにする
    steps.push(Step::Addr {
        iface: wan.clone(),
        addr: format!("{ce}/128"),
        nodad: true,
    });
    steps.push(Step::Cmd {
        run: argv(&[
            "ip",
            "-6",
            "tunnel",
            "add",
            tun,
            "mode",
            "ipip6",
            "local",
            &ce,
            "remote",
            &br,
            "encaplimit",
            "none",
        ]),
        undo: Some(argv(&["ip", "-6", "tunnel", "del", tun])),
    });
    // トンネルの IF を消せば、下のアドレスと経路も消える
    steps.push(Step::Cmd {
        run: argv(&[
            "ip",
            "link",
            "set",
            tun,
            "mtu",
            &settings.tunnel_mtu.to_string(),
            "up",
        ]),
        undo: None,
    });
    steps.push(Step::Cmd {
        run: argv(&[
            "ip",
            "addr",
            "add",
            &format!("{}/32", params.ipv4),
            "dev",
            tun,
        ]),
        undo: None,
    });
    steps.push(Step::Cmd {
        run: argv(&["ip", "route", "add", "default", "dev", tun, "table", &table]),
        undo: None,
    });
    // トンネルの経路表を引く通信：家の LAN とインターネットへ出すセグメントから来たもの、
    // ほかに経路が無いルーター自身の通信
    let mut selectors = vec![(RULE_PREF_LAN, vec!["iif", lan.as_str()])];
    for seg in settings.segments.segments.iter().filter(|g| g.internet) {
        selectors.push((RULE_PREF_LAN, vec!["iif", seg.iface.as_str()]));
    }
    selectors.push((RULE_PREF_SELF, vec![]));
    for (pref, selector) in selectors {
        let pref = pref.to_string();
        let mut rule = vec!["pref", pref.as_str()];
        rule.extend(selector);
        rule.extend(["lookup", table.as_str()]);
        let with = |verb: &str| -> Argv {
            let mut v = argv(&["ip", "rule", verb]);
            v.extend(rule.iter().map(|s| s.to_string()));
            v
        };
        steps.push(Step::Cmd {
            run: with("add"),
            undo: Some(with("del")),
        });
    }
    Ok(steps)
}

/// コマンドを実行して、標準出力を返す。失敗（終了コードが 0 以外）はエラー。
fn output(args: &[String], stdin: Option<&str>) -> anyhow::Result<String> {
    let mut child = Command::new(&args[0])
        .args(&args[1..])
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("{} を実行できない", args[0]))?;
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        pipe.write_all(text.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!(
            "`{}` が失敗した（{}）: {}",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `ethtool -n <IF> rx-flow-hash udp4` の出力から、ポートが対象に入っているかを読む。
/// 対象の一覧を読めない出力（NIC が対応していない）は None。
pub fn parse_rss_has_ports(text: &str) -> Option<bool> {
    if !text.contains("IP SA") && !text.contains("IP DA") && !text.contains("L4 bytes") {
        return None;
    }
    Some(text.contains("L4 bytes 0 & 1") && text.contains("L4 bytes 2 & 3"))
}

/// `ethtool -k <IF>` の出力から、LRO が on かどうかを読む。項目が無ければ None。
pub fn parse_lro_on(text: &str) -> Option<bool> {
    let line = text
        .lines()
        .find(|l| l.trim_start().starts_with("large-receive-offload:"))?;
    Some(line.split(':').nth(1)?.trim_start().starts_with("on"))
}

/// UDP（IPv4）の RSS の対象にポートが入っているか。確認できない NIC（veth など）は None。
pub fn rss_udp4_has_ports(iface: &str) -> Option<bool> {
    let text = output(
        &argv(&["ethtool", "-n", iface, "rx-flow-hash", "udp4"]),
        None,
    )
    .ok()?;
    parse_rss_has_ports(&text)
}

/// LRO が on か。確認できなければ None。
pub fn lro_on(iface: &str) -> Option<bool> {
    parse_lro_on(&output(&argv(&["ethtool", "-k", iface]), None).ok()?)
}

/// `mapex run` の起動時の確認。問題があれば警告の文を返す（NIC の状態は変えない）。
/// LRO が on かどうか（確認できない場合は false）。
pub fn lro_is_on(iface: &str) -> bool {
    lro_on(iface) == Some(true)
}

pub fn nic_warnings(wan: &str, lan: &str) -> Vec<String> {
    let mut warnings = Vec::new();
    for iface in [wan, lan] {
        if lro_on(iface) == Some(true) {
            warnings.push(format!(
                "{iface} の LRO が on。XDP を載せられない（ethtool -K {iface} lro off）"
            ));
        }
    }
    if rss_udp4_has_ports(lan) == Some(false) {
        warnings.push(format!(
            "{lan} の UDP の RSS の対象にポートが入っていない。同じ端末から同じ相手への UDP が 1 個の CPU に集まる（ethtool -N {lan} rx-flow-hash udp4 sdfn。mapex net up が設定する）"
        ));
    }
    warnings
}

/// 状態ファイル。元に戻すコマンドを、実行した順に 1 行ずつ持つ（引数はタブ区切り）。
struct State {
    path: PathBuf,
}

impl State {
    fn append(&self, undo: &Argv) -> anyhow::Result<()> {
        if undo.iter().any(|a| a.contains(['\t', '\n'])) {
            bail!("元に戻すコマンドにタブまたは改行が含まれている: {undo:?}");
        }
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&self.path)
            .with_context(|| format!("状態ファイル {} に書けない", self.path.display()))?;
        writeln!(f, "{}", undo.join("\t"))?;
        f.sync_all()?;
        Ok(())
    }
}

/// 1 手順を実行する。変更する前に、元に戻すコマンドを状態ファイルに書く。
/// 戻り値は、表示するメッセージ（変更しなかった理由や警告）。
fn execute(step: &Step, state: &State) -> anyhow::Result<Option<String>> {
    match step {
        Step::Sysctl { key, value } => {
            let path = format!("/proc/sys/{}", key.replace('.', "/"));
            let old =
                std::fs::read_to_string(&path).with_context(|| format!("{path} を読めない"))?;
            let old = old.trim();
            if old == value {
                return Ok(Some("変更なし（すでにこの値）".into()));
            }
            state.append(&argv(&["sysctl", "-qw", &format!("{key}={old}")]))?;
            output(&argv(&["sysctl", "-qw", &format!("{key}={value}")]), None)?;
        }
        Step::LinkUp { iface } => {
            let path = format!("/sys/class/net/{iface}/flags");
            let flags = std::fs::read_to_string(&path)
                .with_context(|| format!("IF {iface} が見つからない"))?;
            let flags = u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16)
                .with_context(|| format!("{path} を読めない"))?;
            if flags & libc::IFF_UP as u32 != 0 {
                return Ok(Some("変更なし（すでに UP）".into()));
            }
            state.append(&argv(&["ip", "link", "set", iface, "down"]))?;
            output(&argv(&["ip", "link", "set", iface, "up"]), None)?;
        }
        Step::Addr { iface, addr, nodad } => {
            let current = output(&argv(&["ip", "-o", "addr", "show", "dev", iface]), None)?;
            if current.split_whitespace().any(|w| w == addr) {
                return Ok(Some("変更なし（すでに設定済み）".into()));
            }
            state.append(&argv(&["ip", "addr", "del", addr, "dev", iface]))?;
            let mut add = argv(&["ip", "addr", "add", addr, "dev", iface]);
            if *nodad {
                add.push("nodad".into());
            }
            output(&add, None)?;
        }
        Step::Cmd { run, undo } => {
            if let Some(undo) = undo {
                state.append(undo)?;
            }
            output(run, None)?;
        }
        Step::Nft {
            family,
            table,
            ruleset,
        } => {
            // ほかで作られた同名のテーブルを、戻すときに消さないようにする
            if output(&argv(&["nft", "list", "table", family, table]), None).is_ok() {
                bail!("nftables のテーブル {family} {table} がすでにある");
            }
            state.append(&argv(&["nft", "delete", "table", family, table]))?;
            output(&argv(&["nft", "-f", "-"]), Some(ruleset))?;
        }
        Step::File {
            path,
            content,
            reload,
            secret,
        } => {
            // 取り消しは逆順に実行される：ファイルを消す → 読み直させる
            if !reload.is_empty() {
                state.append(reload)?;
            }
            let p = path.to_string_lossy().into_owned();
            state.append(&argv(&["rm", "-f", &p]))?;
            let write = || -> std::io::Result<()> {
                use std::io::Write as _;
                use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
                let mode = if *secret { 0o600 } else { 0o644 };
                let mut f = std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(mode)
                    .open(path)?;
                // すでにあったファイルの権限も合わせる
                f.set_permissions(std::fs::Permissions::from_mode(mode))?;
                f.write_all(content.as_bytes())
            };
            // 置く場所（conf.d など）が無ければ作る（例：Ubuntu 24.04 には、既定では /etc/systemd/resolved.conf.d が無い）。
            // 作ったディレクトリは、取り消しでは消さない
            if let Some(dir) = path.parent().filter(|d| !d.exists()) {
                std::fs::create_dir_all(dir)
                    .with_context(|| format!("{} を作れない", dir.display()))?;
            }
            write().with_context(|| format!("{} を書けない", path.display()))?;
            if !reload.is_empty() {
                output(reload, None)?;
            }
        }
        Step::RssUdp4 { iface } => match rss_udp4_has_ports(iface) {
            None => return Ok(Some("変更なし（この NIC では設定を確認できない）".into())),
            Some(true) => return Ok(Some("変更なし（すでにポートが対象）".into())),
            Some(false) => {
                state.append(&argv(&[
                    "ethtool",
                    "-N",
                    iface,
                    "rx-flow-hash",
                    "udp4",
                    "sd",
                ]))?;
                output(
                    &argv(&["ethtool", "-N", iface, "rx-flow-hash", "udp4", "sdfn"]),
                    None,
                )?;
            }
        },
        Step::GratuitousArp { iface } => {
            let result = crate::garp::announce(iface, GARP_WAIT, GARP_INTERVAL);
            return Ok(Some(crate::garp::describe(iface, &result)));
        }
        Step::Warn { text } => return Ok(Some(format!("警告：{text}"))),
        Step::CheckLro { iface } => {
            return Ok(match lro_on(iface) {
                Some(true) => Some(format!(
                    "警告：LRO が on。XDP を載せられない（ethtool -K {iface} lro off）"
                )),
                Some(false) => Some("off".into()),
                None => Some("確認できない".into()),
            });
        }
    }
    Ok(None)
}

/// プレフィックスで決まる手順の状態ファイル（`<状態ファイル>.map`）。
/// 先頭の行に、適用したプレフィックスを `#prefix=` で書く。
pub fn map_state_path(state_path: &Path) -> PathBuf {
    let mut name = state_path.as_os_str().to_owned();
    name.push(".map");
    PathBuf::from(name)
}

/// 適用済みのプレフィックス（`net up`・`mapex prefix` が通常経路に設定したもの）。
pub fn applied_prefix(state_path: &Path) -> Option<Ipv6Prefix> {
    let text = std::fs::read_to_string(map_state_path(state_path)).ok()?;
    text.lines()
        .find_map(|l| l.strip_prefix("#prefix="))?
        .parse()
        .ok()
}

/// 管理用の IF に付いているサブネットと重なる（含む・含まれる）セグメントのサブネット・静的経路の宛先を返す。
/// 重なると、管理用のネットワーク宛ての通信がセグメントへ向かう（または、その逆になる）。
fn mgmt_conflicts(settings: &Settings, mgmt: &[(String, Ipv4Prefix)]) -> Vec<String> {
    let mut found = Vec::new();
    for (iface, net) in mgmt {
        let on = format!(
            "管理用の IF {iface} のサブネット {}/{}",
            net.addr(),
            net.len()
        );
        for seg in &settings.segments.segments {
            let n = seg.network();
            if segments::overlaps(&n, net) {
                found.push(format!(
                    "セグメント {}（{}/{}）が、{on} と重なる",
                    seg.name,
                    n.addr(),
                    n.len()
                ));
            }
        }
        for route in &settings.segments.routes {
            if segments::overlaps(&route.to, net) {
                found.push(format!(
                    "静的経路の宛先 {}/{} が、{on} と重なる",
                    route.to.addr(),
                    route.to.len()
                ));
            }
        }
    }
    found
}

/// `ip -o -4 addr show dev <IF>` の出力から、IF に付いているサブネットを取り出す。
fn parse_addr_subnets(text: &str) -> Vec<Ipv4Prefix> {
    text.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let cidr = words.by_ref().skip_while(|w| *w != "inet").nth(1)?;
            let (addr, len) = cidr.split_once('/')?;
            let (addr, len): (Ipv4Addr, u8) = (addr.parse().ok()?, len.parse().ok()?);
            (len <= 32).then(|| segments::network_of(addr, len))
        })
        .collect()
}

/// 管理用の IF の ARP の設定：その IF に付いているアドレスへの要求にだけ応答し（`arp_ignore=1`）、送る要求の
/// 送信元も、その IF のアドレスにする（`arp_announce=2`）。
///
/// カーネルの既定では、どの IF も、ホストの持つすべてのアドレスへの ARP に応答する。管理用のポートを家の LAN と
/// 同じスイッチにつなぐと、ルーターの LAN 側のアドレスへの ARP に管理用の IF も応答し、端末がそちらへ送った通信は
/// 管理用の IF の制限で破棄される（サブネットが違っても起きる）。IF が無い場合（`exists` が false）は何も入れない。
fn mgmt_arp_steps(ifaces: &[String], exists: impl Fn(&str) -> bool) -> Vec<Step> {
    ifaces
        .iter()
        .filter(|iface| !iface.contains('.') && exists(iface))
        .flat_map(|iface| {
            [("arp_ignore", "1"), ("arp_announce", "2")].map(|(name, value)| Step::Sysctl {
                key: format!("net.ipv4.conf.{iface}.{name}"),
                value: value.into(),
            })
        })
        .collect()
}

/// 管理用の IF の状態（検査用）。
struct MgmtIface {
    name: String,
    /// 付いているサブネット（読めなければ理由）
    nets: Result<Vec<Ipv4Prefix>, String>,
    /// IF が有効（管理上の UP）か。分からなければ true
    up: bool,
}

/// 管理用のネットワークとの重なりの検査の結果。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct MgmtCheck {
    /// 重なり（`net up` はエラーにして、何も変更しない）
    pub conflicts: Vec<String>,
    /// 検査できなかった IF（`net up` は警告を出して続ける）
    pub warnings: Vec<String>,
}

/// 管理用の IF の状態から、検査の結果を作る。
fn mgmt_check_from(settings: &Settings, ifaces: Vec<MgmtIface>) -> MgmtCheck {
    let has_segments =
        !settings.segments.segments.is_empty() || !settings.segments.routes.is_empty();
    let lan = settings
        .lan_address
        .map(|(addr, len)| segments::network_of(addr, len));
    let mut mgmt = Vec::new();
    let mut conflicts = Vec::new();
    let mut warnings = Vec::new();
    for MgmtIface { name, nets, up } in ifaces {
        let why = match nets {
            Ok(nets) if nets.is_empty() => "に IPv4 アドレスが無い".to_string(),
            Ok(nets) => {
                for net in nets {
                    // 家の LAN と同じサブネットが、有効な管理用の IF にも付いていると、main の経路表に同じ宛先の
                    // 接続経路が 2 つ入り、ルーター自身から LAN の端末への通信が管理用の IF から出る
                    if up && lan.is_some_and(|lan| segments::overlaps(&lan, &net)) {
                        let lan = lan.unwrap();
                        conflicts.push(format!(
                            "家の LAN のサブネット {}/{} が、管理用の IF {name}（有効）のサブネット {}/{} と重なる\
                             （管理用の IF を別のサブネットにするか、ip link set {name} down で無効にしてから実行する）",
                            lan.addr(),
                            lan.len(),
                            net.addr(),
                            net.len()
                        ));
                    }
                    mgmt.push((name.clone(), net));
                }
                continue;
            }
            Err(e) => format!("のアドレスを読めない（{e}）"),
        };
        if has_segments {
            warnings.push(format!(
                "管理用の IF {name} {why}ので、セグメント・静的経路が管理用のネットワークと重なるかを検査していない"
            ));
        }
    }
    conflicts.extend(mgmt_conflicts(settings, &mgmt));
    MgmtCheck {
        conflicts,
        warnings,
    }
}

/// 家の LAN・セグメント・静的経路が、管理用の IF のサブネットと重なるかを検査する（`net up`・`net plan`）。
pub fn mgmt_check(settings: &Settings) -> MgmtCheck {
    let ifaces = settings
        .mgmt_ifaces
        .iter()
        .map(|iface| {
            let args = ["ip", "-o", "-4", "addr", "show", "dev", iface].map(String::from);
            let nets = output(&args, None)
                .map(|text| parse_addr_subnets(&text))
                .map_err(|e| format!("{e:#}"));
            // /sys/class/net/<IF>/flags の最下位ビットが IFF_UP
            let up = std::fs::read_to_string(format!("/sys/class/net/{iface}/flags"))
                .ok()
                .and_then(|t| u32::from_str_radix(t.trim().trim_start_matches("0x"), 16).ok())
                .is_none_or(|flags| flags & 1 != 0);
            MgmtIface {
                name: iface.clone(),
                nets,
                up,
            }
        })
        .collect();
    mgmt_check_from(settings, ifaces)
}

/// `net up` の実行時の検査：重なりがあればエラーにする（何も変更する前に呼ぶ）。
fn check_mgmt_conflicts(settings: &Settings) -> anyhow::Result<()> {
    let check = mgmt_check(settings);
    for w in &check.warnings {
        eprintln!("警告: {w}");
    }
    if !check.conflicts.is_empty() {
        bail!(
            "管理用のネットワークと重なる設定がある（何も変更していない）:\n  {}",
            check.conflicts.join("\n  ")
        );
    }
    Ok(())
}

/// 中断の要求（SIGTERM・SIGINT・SIGHUP）を受けたか。`guard_signals` を呼んだプロセスでだけ true になる。
static INTERRUPTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_interrupt(_: libc::c_int) {
    INTERRUPTED.store(true, std::sync::atomic::Ordering::SeqCst);
}

fn interrupted() -> bool {
    INTERRUPTED.load(std::sync::atomic::Ordering::SeqCst)
}

/// `mapex net up`・`net down` の実行中に SIGTERM などを受けても、途中で終わらないようにする
/// （例：systemd が、起動の途中の unit を止める）。シグナルは記録するだけにして、`net up` は手順の区切りで
/// 元に戻してから終わり、`net down`（元に戻す処理）は最後まで実行する。
/// 途中で終わると、状態ファイルの無いまま設定が残ることがあり、次の `net up` が失敗する。
pub fn guard_signals() {
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: ハンドラーは、アトミックな変数への書き込みだけを行う
        unsafe { libc::signal(sig, on_interrupt as *const () as libc::sighandler_t) };
    }
}

/// `mapex net up`：プレフィックスによらない手順を実行し、プレフィックスがあれば残りも実行する。
/// 設定の IF のうち、まだ現れていないもの。戻り値は（必須の IF、管理用の IF）。
/// 必須は、WAN・家の LAN・セグメント・予備の回線の IF。管理用の IF は、無くても `net up` は続ける。
fn absent_ifaces(settings: &Settings, exists: impl Fn(&str) -> bool) -> (Vec<String>, Vec<String>) {
    let mut required = vec![settings.wan_iface.clone(), settings.lan_iface.clone()];
    required.extend(settings.segments.segments.iter().map(|g| g.iface.clone()));
    required.extend(settings.backup.iter().map(|b| b.iface.clone()));
    let mut seen = Vec::new();
    required.retain(|i| {
        let new = !seen.contains(i);
        seen.push(i.clone());
        new && !exists(i)
    });
    let mgmt = settings
        .mgmt_ifaces
        .iter()
        .filter(|i| !seen.contains(i) && !exists(i))
        .cloned()
        .collect();
    (required, mgmt)
}

/// 設定の IF が現れるのを待つ。起動の直後は、NIC のドライバーが IF を作る前に実行されることがある。
/// 必須の IF が `wait` のうちに現れなければ、何も変更せずにエラーにする。
fn wait_ifaces(settings: &Settings, wait: Duration) -> anyhow::Result<()> {
    let exists = |i: &str| Path::new(&format!("/sys/class/net/{i}")).exists();
    let started = std::time::Instant::now();
    let mut announced = false;
    loop {
        let (required, mgmt) = absent_ifaces(settings, exists);
        if required.is_empty() && mgmt.is_empty() {
            if announced {
                println!("IF が現れた（{:.1} 秒後）", started.elapsed().as_secs_f32());
            }
            return Ok(());
        }
        if interrupted() {
            bail!("中断された。何も変更していない");
        }
        if started.elapsed() >= wait {
            if !required.is_empty() {
                bail!(
                    "IF {} が {} 秒待っても現れない。何も変更していない",
                    required.join("・"),
                    wait.as_secs()
                );
            }
            eprintln!(
                "警告：管理用の IF {} が現れない（その IF の設定を除いて続ける）",
                mgmt.join("・")
            );
            return Ok(());
        }
        if !announced {
            announced = true;
            let names: Vec<String> = required.iter().chain(&mgmt).cloned().collect();
            println!(
                "IF {} が現れるのを待つ（最大 {} 秒）",
                names.join("・"),
                wait.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

pub fn up_all(settings: &Settings, state_path: &Path, iface_wait: Duration) -> anyhow::Result<()> {
    if state_path.exists() {
        bail!(
            "状態ファイル {} がある（すでに適用済み）。先に mapex net down を実行する",
            state_path.display()
        );
    }
    wait_ifaces(settings, iface_wait)?;
    check_mgmt_conflicts(settings)?;
    up(&plan_base(settings), state_path, None)?;
    match settings.effective_prefix() {
        Ok(Some(prefix)) => {
            if let Err(e) = apply_map(settings, state_path, &prefix) {
                eprintln!("プレフィックスで決まる設定に失敗したため、すべて元に戻します");
                down(state_path)?;
                return Err(e);
            }
        }
        Ok(None) => println!(
            "プレフィックスが無いので、トンネルと NAT は設定していない（受け取ったときに mapex prefix が設定する）"
        ),
        Err(e) => {
            down(state_path)?;
            return Err(e);
        }
    }
    // 最後の手順の実行中に中断の要求を受けた場合も、元に戻して失敗にする
    if interrupted() {
        eprintln!("中断の要求（シグナル）を受けたので、すべて元に戻します");
        let failed = down_all(state_path)?;
        if failed > 0 {
            bail!("中断された。元に戻す処理が {failed} 件失敗した（上の表示を確認する）");
        }
        bail!("中断された。変更は元に戻した");
    }
    Ok(())
}

fn apply_map(settings: &Settings, state_path: &Path, prefix: &Ipv6Prefix) -> anyhow::Result<()> {
    let params = settings.params_for(prefix)?;
    let mut steps = plan_map(settings, &params)?;
    steps.extend(plan_lan6(settings, prefix));
    up(
        &steps,
        &map_state_path(state_path),
        Some(&format!("#prefix={prefix}")),
    )
}

/// `mapex net down`：プレフィックスで決まる設定、それ以外の順に元に戻す。戻り値は、失敗したコマンドの数。
pub fn down_all(state_path: &Path) -> anyhow::Result<usize> {
    let _lock = lock(state_path);
    let map = map_state_path(state_path);
    let mut failed = 0;
    let backup = backup_state_path(state_path);
    let backup_dns = backup_dns_state_path(state_path);
    if backup_dns.exists() {
        failed += down(&backup_dns)?;
    }
    if backup.exists() {
        failed += down(&backup)?;
    }
    if map.exists() {
        failed += down(&map)?;
    }
    Ok(failed + down(state_path)?)
}

/// 状態ファイルを排他でロックする（`mapex prefix` と `mapex run` が同時に作り直さないようにする）。
/// 状態ファイルが無ければ None。ロックは、戻り値を破棄したときに外れる。
fn lock(state_path: &Path) -> Option<std::fs::File> {
    use std::os::fd::AsRawFd;
    let file = std::fs::File::open(state_path).ok()?;
    // SAFETY: 開いているファイルの fd を渡すだけ
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    Some(file)
}

/// プレフィックスが変わったときに、通常経路のプレフィックスで決まる設定を作り直す。
/// `net up` が実行されていなければ何もしない（戻り値は false）。同じプレフィックスが適用済みなら何もしない。
pub fn refresh_map(
    settings: &Settings,
    state_path: &Path,
    prefix: Option<&Ipv6Prefix>,
) -> anyhow::Result<bool> {
    let Some(_lock) = lock(state_path) else {
        return Ok(false);
    };
    // ロックを待つあいだに net down が実行された場合
    if !state_path.exists() {
        return Ok(false);
    }
    refresh_map_locked(settings, state_path, prefix).map(|()| true)
}

fn refresh_map_locked(
    settings: &Settings,
    state_path: &Path,
    prefix: Option<&Ipv6Prefix>,
) -> anyhow::Result<()> {
    if applied_prefix(state_path).as_ref() == prefix {
        return Ok(());
    }
    let map = map_state_path(state_path);
    if map.exists() {
        let failed = down(&map)?;
        if failed > 0 {
            bail!("前のプレフィックスの設定を元に戻すコマンドが {failed} 件失敗した");
        }
    }
    match prefix {
        Some(prefix) => apply_map(settings, state_path, prefix),
        None => Ok(()),
    }
}

/// `net up` が置く設定の断片（chrony・systemd-resolved・rsyslog）。
fn file_steps(settings: &Settings) -> Vec<Step> {
    plan_base(settings)
        .into_iter()
        .filter(|s| matches!(s, Step::File { .. }))
        .collect()
}

/// 設定の断片のうち、2 つの設定で違うものの置き場所（片方にしか無いものを含む）。
pub fn changed_files(old: &Settings, new: &Settings) -> Vec<PathBuf> {
    let (old, new) = (file_steps(old), file_steps(new));
    let path = |s: &Step| match s {
        Step::File { path, .. } => path.clone(),
        _ => unreachable!("file_steps は File だけを返す"),
    };
    let mut changed: Vec<PathBuf> = old
        .iter()
        .filter(|s| !new.contains(s))
        .chain(new.iter().filter(|s| !old.contains(s)))
        .map(path)
        .collect();
    changed.sort();
    changed.dedup();
    changed
}

/// 設定の断片を除いた `net up` の手順が、2 つの設定で同じか（同じなら、断片の置き直しだけで適用できる）。
pub fn same_except_files(old: &Settings, new: &Settings) -> bool {
    let rest = |s: &Settings| -> Vec<String> {
        plan_base(s)
            .iter()
            .filter(|s| !matches!(s, Step::File { .. }))
            .map(Step::describe)
            .collect()
    };
    rest(old) == rest(new)
}

/// 状態ファイルの内容から、断片 `path` を元に戻すコマンド（読み直しのコマンドと `rm -f`）を除く。
fn state_without_file(text: &str, path: &str, reload: &[String]) -> String {
    let rm = format!("rm\t-f\t{path}");
    let reload = reload.join("\t");
    let lines: Vec<&str> = text.lines().collect();
    let mut keep = vec![true; lines.len()];
    for i in 0..lines.len() {
        if lines[i] == rm {
            keep[i] = false;
            // 読み直しのコマンドは、rm の直前に書いてある
            if i > 0 && !reload.is_empty() && lines[i - 1] == reload {
                keep[i - 1] = false;
            }
        }
    }
    lines
        .iter()
        .zip(keep)
        .filter(|(_, k)| *k)
        .map(|(l, _)| format!("{l}\n"))
        .collect()
}

/// `net up` が置いた設定の断片だけを、新しい設定に合わせて置き直す（ほかの設定には触れない）。
/// 変わった断片を消し（状態ファイルの元に戻すコマンドも除く）、新しい断片を置いて、サービスに読み直させる。
/// `net up` が実行されていなければ何もしない（戻り値は false）。
pub fn refresh_files(old: &Settings, new: &Settings, state_path: &Path) -> anyhow::Result<bool> {
    let Some(_lock) = lock(state_path) else {
        return Ok(false);
    };
    if !state_path.exists() {
        return Ok(false);
    }
    let changed = changed_files(old, new);
    let of = |s: &Settings| -> Vec<Step> {
        file_steps(s)
            .into_iter()
            .filter(|s| matches!(s, Step::File { path, .. } if changed.contains(path)))
            .collect()
    };
    let (old_steps, new_steps) = (of(old), of(new));
    let mut text = std::fs::read_to_string(state_path)
        .with_context(|| format!("状態ファイル {} を読めない", state_path.display()))?;
    for step in &old_steps {
        if let Step::File { path, reload, .. } = step {
            text = state_without_file(&text, &path.to_string_lossy(), reload);
        }
    }
    // 一時ファイルに書いてから置き換える（権限 600 のまま）
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut tmp = state_path.as_os_str().to_owned();
        tmp.push(".new");
        let tmp = PathBuf::from(tmp);
        let _ = std::fs::remove_file(&tmp);
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .and_then(|mut f| f.write_all(text.as_bytes()))
            .with_context(|| format!("{} を書けない", tmp.display()))?;
        // ロックは、元のファイル（fd）に掛かったままになる。この後の操作は、この関数の中で終わる
        std::fs::rename(&tmp, state_path)
            .with_context(|| format!("状態ファイル {} を置き換えられない", state_path.display()))?;
    }
    let state = State {
        path: state_path.to_path_buf(),
    };
    for step in &old_steps {
        let Step::File { path, reload, .. } = step else {
            continue;
        };
        std::fs::remove_file(path)
            .or_else(|e| match e.kind() {
                std::io::ErrorKind::NotFound => Ok(()),
                _ => Err(e),
            })
            .with_context(|| format!("{} を消せない", path.display()))?;
        // 標準出力に書けなくても（呼び出し元が先に終わった場合）、続ける
        let _ = writeln!(std::io::stdout(), "断片を消した: {}", path.display());
        // 新しい設定でも置く断片は、置いた後に読み直させる
        let again = new_steps
            .iter()
            .any(|n| matches!(n, Step::File { path: p, .. } if p == path));
        if !again && !reload.is_empty() {
            output(reload, None)?;
        }
    }
    for step in &new_steps {
        execute(step, &state)?;
        let _ = writeln!(
            std::io::stdout(),
            "{}",
            step.describe().lines().next().unwrap_or_default()
        );
    }
    Ok(true)
}

/// 状態ファイル（元に戻すコマンドの一覧）から、mapex が入れた `ip rule` を、入れ直すコマンド（add）の形で返す。
fn rules_in_state(text: &str) -> Vec<Argv> {
    text.lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| l.split('\t').collect::<Vec<_>>())
        .filter(|a| a.len() > 3 && a[..3] == ["ip", "rule", "del"])
        .map(|a| {
            let mut v = argv(&["ip", "rule", "add"]);
            v.extend(a[3..].iter().map(|s| s.to_string()));
            v
        })
        .collect()
}

/// `ip rule add pref <番号> …` の番号。
fn rule_pref(rule: &[String]) -> Option<u32> {
    let i = rule.iter().position(|a| a == "pref")?;
    rule.get(i + 1)?.parse().ok()
}

/// `ip rule show` の表示と比べて、件数が足りない番号（pref）を返す。
/// 同じ番号に複数の rule を入れることがあるので、番号ごとの件数で比べる。
fn missing_rule_prefs(expected: &[Argv], shown: &str) -> Vec<u32> {
    let count_shown = |pref: u32| {
        shown
            .lines()
            .filter(|l| {
                l.split(':')
                    .next()
                    .and_then(|p| p.trim().parse::<u32>().ok())
                    == Some(pref)
            })
            .count()
    };
    let mut prefs: Vec<u32> = expected.iter().filter_map(|r| rule_pref(r)).collect();
    prefs.sort_unstable();
    prefs.dedup();
    prefs.retain(|&pref| {
        let want = expected
            .iter()
            .filter(|r| rule_pref(r) == Some(pref))
            .count();
        count_shown(pref) < want
    });
    prefs
}

/// 状態ファイル（`net up` の分、プレフィックスの分、予備の回線の分）にある `ip rule`。
fn expected_rules(state_path: &Path) -> Vec<Argv> {
    [
        state_path.to_path_buf(),
        map_state_path(state_path),
        backup_state_path(state_path),
        backup_dns_state_path(state_path),
    ]
    .iter()
    .filter_map(|p| std::fs::read_to_string(p).ok())
    .flat_map(|text| rules_in_state(&text))
    .collect()
}

/// mapex が入れた `ip rule` が残っているかを確認し、消えていれば入れ直す。戻り値は、入れ直した件数。
/// systemd-networkd は、再起動・再設定（`netplan apply` など）のときに、自分が入れていない rule を消す
/// （既定の `ManageForeignRoutingPolicyRules=yes`）。消えると、XDP の転送は続くが、ルーター自身の IPv4 と
/// 通常経路の転送が止まる。`mapex run` が周期的に呼ぶ。
pub fn ensure_rules(state_path: &Path) -> anyhow::Result<usize> {
    let show = || output(&argv(&["ip", "rule", "show"]), None);
    // 消えていないあいだは、ロックを取らない（表示のコマンドを 1 回実行するだけ）
    let expected = expected_rules(state_path);
    if expected.is_empty() || missing_rule_prefs(&expected, &show()?).is_empty() {
        return Ok(0);
    }
    // mapex prefix・net down が作り直している途中でないことを、ロックを取ってから確認し直す
    let Some(_lock) = lock(state_path) else {
        return Ok(0);
    };
    let expected = expected_rules(state_path);
    let missing = missing_rule_prefs(&expected, &show()?);
    let mut added = 0;
    let mut failed = None;
    for rule in expected
        .iter()
        .filter(|r| rule_pref(r).is_some_and(|p| missing.contains(&p)))
    {
        match output(rule, None) {
            Ok(_) => added += 1,
            // 同じ番号の rule のうち、残っていたもの
            Err(e) if format!("{e:#}").contains("File exists") => {}
            Err(e) => failed = Some(e),
        }
    }
    match failed {
        Some(e) => Err(e),
        None => Ok(added),
    }
}

/// 手順を順に実行する。途中で失敗したら、そこまでの変更を元に戻してからエラーを返す。
/// `header` は、状態ファイルの先頭に書く行（`#` で始まる。元に戻す処理では読み飛ばす）。
pub fn up(steps: &[Step], state_path: &Path, header: Option<&str>) -> anyhow::Result<()> {
    if state_path.exists() {
        bail!(
            "状態ファイル {} がある（すでに適用済み）。先に mapex net down を実行する",
            state_path.display()
        );
    }
    if let Some(dir) = state_path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("{} を作れない", dir.display()))?;
    }
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(state_path)
            .with_context(|| format!("状態ファイル {} を作れない", state_path.display()))?;
    }
    let state = State {
        path: state_path.to_path_buf(),
    };
    if let Some(header) = header {
        std::fs::write(state_path, format!("{header}\n"))
            .with_context(|| format!("状態ファイル {} に書けない", state_path.display()))?;
    }
    for (i, step) in steps.iter().enumerate() {
        let title = step.describe();
        let title = title.lines().next().unwrap_or_default();
        if interrupted() {
            eprintln!(
                "[{}/{}] {title}  … 中断の要求（シグナル）を受けたので実行しない",
                i + 1,
                steps.len()
            );
            eprintln!("ここまでの変更を元に戻します");
            let failed = down(state_path)?;
            if failed > 0 {
                bail!("中断された。元に戻す処理が {failed} 件失敗した（上の表示を確認する）");
            }
            bail!("中断された。ここまでの変更は元に戻した");
        }
        match execute(step, &state) {
            Ok(None) => println!("[{}/{}] {title}", i + 1, steps.len()),
            Ok(Some(note)) => println!("[{}/{}] {title}  … {note}", i + 1, steps.len()),
            Err(e) => {
                eprintln!("[{}/{}] {title}  … 失敗: {e:#}", i + 1, steps.len());
                eprintln!("ここまでの変更を元に戻します");
                let failed = down(state_path)?;
                if failed > 0 {
                    bail!(
                        "手順 {} で失敗した。元に戻す処理も {failed} 件失敗した（上の表示を確認する）",
                        i + 1
                    );
                }
                bail!("手順 {} で失敗した。ここまでの変更は元に戻した", i + 1);
            }
        }
    }
    Ok(())
}

/// 状態ファイルのコマンドを逆順に実行して、状態ファイルを消す。戻り値は、失敗したコマンドの数。
pub fn down(state_path: &Path) -> anyhow::Result<usize> {
    let text = match std::fs::read_to_string(state_path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            println!(
                "状態ファイル {} が無い（適用されていない）",
                state_path.display()
            );
            return Ok(0);
        }
        Err(e) => {
            return Err(e)
                .with_context(|| format!("状態ファイル {} を読めない", state_path.display()));
        }
    };
    let mut failed = 0;
    for line in text
        .lines()
        .rev()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let args: Argv = line.split('\t').map(str::to_string).collect();
        match output(&args, None) {
            Ok(_) => println!("戻す: {}", args.join(" ")),
            Err(e) => {
                failed += 1;
                eprintln!("戻す: {}  … 失敗: {e:#}", args.join(" "));
            }
        }
    }
    std::fs::remove_file(state_path)
        .with_context(|| format!("状態ファイル {} を消せない", state_path.display()))?;
    Ok(failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{FileConfig, SettingsArgs};

    #[test]
    fn fragments_changed_and_state_edit() {
        let (base, _) = settings(|t| t.to_string());
        let (ntp, _) = settings(|t| format!("{t}\n[ntp]\nenabled = true\n"));
        let (ntp2, _) =
            settings(|t| format!("{t}\n[ntp]\nenabled = true\nservers = [\"192.0.2.1\"]\n"));
        assert!(changed_files(&base, &base).is_empty());
        let chrony = [PathBuf::from("/etc/chrony/conf.d/mapex.conf")];
        assert_eq!(changed_files(&base, &ntp), chrony);
        assert_eq!(changed_files(&ntp, &ntp2), chrony);
        assert_eq!(changed_files(&ntp, &base), chrony);
        // [ntp] の変更は、断片のほかの手順を変えない。[lan] address の変更は変える
        assert!(same_except_files(&base, &ntp2));
        let (lan, _) = settings(|t| t.replace("192.168.1.1/24", "192.168.1.2/24"));
        assert!(!same_except_files(&base, &lan));
        // 状態ファイルから、断片の分（読み直しと rm）だけを除く
        let state = "ip\tlink\tset\tlan0\tdown\n\
systemctl\ttry-restart\tchrony.service\n\
rm\t-f\t/etc/chrony/conf.d/mapex.conf\n\
rm\t-f\t/etc/rsyslog.d/60-mapex.conf\n";
        let reload = argv(&["systemctl", "try-restart", "chrony.service"]);
        assert_eq!(
            state_without_file(state, "/etc/chrony/conf.d/mapex.conf", &reload),
            "ip\tlink\tset\tlan0\tdown\nrm\t-f\t/etc/rsyslog.d/60-mapex.conf\n"
        );
        // 読み直しのコマンドが無い断片は、rm だけを除く
        assert_eq!(
            state_without_file(state, "/etc/rsyslog.d/60-mapex.conf", &[]),
            "ip\tlink\tset\tlan0\tdown\nsystemctl\ttry-restart\tchrony.service\nrm\t-f\t/etc/chrony/conf.d/mapex.conf\n"
        );
    }

    #[test]
    fn absent_ifaces_required_and_mgmt() {
        let (s, _) = settings(|t| t.to_string());
        assert_eq!(absent_ifaces(&s, |_| true), (vec![], vec![]));
        let (req, mgmt) = absent_ifaces(&s, |_| false);
        assert_eq!(req, ["wan0", "lan0"]);
        assert_eq!(mgmt, ["mgmt0"]);
        let (req, mgmt) = absent_ifaces(&s, |i| i != "mgmt0");
        assert!(req.is_empty());
        assert_eq!(mgmt, ["mgmt0"]);
    }

    #[test]
    fn rules_from_state_and_missing_prefs() {
        let state = "#prefix=2001:db8:42:a700::/56\n\
ip\tlink\tdel\tmap0\n\
ip\trule\tdel\tpref\t1000\tiif\tlan0\tlookup\t100\n\
ip\trule\tdel\tpref\t1000\tiif\tseg0\tlookup\t100\n\
ip\trule\tdel\tpref\t32800\tlookup\t100\n";
        let rules = rules_in_state(state);
        let joined: Vec<String> = rules.iter().map(|r| r.join(" ")).collect();
        assert_eq!(
            joined,
            [
                "ip rule add pref 1000 iif lan0 lookup 100",
                "ip rule add pref 1000 iif seg0 lookup 100",
                "ip rule add pref 32800 lookup 100",
            ]
        );
        let all = "0:\tfrom all lookup local\n\
1000:\tfrom all iif lan0 lookup 100\n\
1000:\tfrom all iif seg0 lookup 100\n\
32766:\tfrom all lookup main\n\
32767:\tfrom all lookup default\n\
32800:\tfrom all lookup 100\n";
        assert!(missing_rule_prefs(&rules, all).is_empty());
        // 同じ番号の 2 件のうち 1 件だけ消えた場合も、その番号を返す
        let one = all.replace("1000:\tfrom all iif seg0 lookup 100\n", "");
        assert_eq!(missing_rule_prefs(&rules, &one), [1000]);
        // networkd が消した後（カーネルの既定の 3 件だけ）
        let none = "0:\tfrom all lookup local\n32766:\tfrom all lookup main\n32767:\tfrom all lookup default\n";
        assert_eq!(missing_rule_prefs(&rules, none), [1000, 32800]);
        assert!(missing_rule_prefs(&[], none).is_empty());
    }

    fn settings(edit: impl Fn(&str) -> String) -> (Settings, MapParams) {
        let s = try_settings(edit).unwrap();
        let p = s.params().unwrap();
        (s, p)
    }

    fn try_settings(edit: impl Fn(&str) -> String) -> anyhow::Result<Settings> {
        let text = r#"
[interfaces]
wan0 = "wan0"
lan0 = "lan0"
mgmt0 = "mgmt0"
[roles]
wan = "wan0"
lan = ["lan0"]
management = ["mgmt0", "lan"]
[map]
rule_ipv6 = "2001:db8::/40"
rule_ipv4 = "192.0.2.0/24"
ea_bits = 16
psid_offset = 4
br_address = "2001:db8:ffff::1"
prefix = "2001:db8:42:a700::/56"
[lan]
address = "192.168.1.1/24"
[datapath]
mode = "xdp"
"#;
        Settings::resolve(
            Some(FileConfig::parse(&edit(text))?),
            &SettingsArgs::default(),
        )
    }

    #[test]
    fn xdp_mode_leaves_only_reserved_ports_to_kernel() {
        let (s, p) = settings(|t| t.to_string());
        // PSID 167 の最後のブロック：15 * 4096 + 167 * 16 = 64112
        assert_eq!(kernel_port_ranges(&s, &p).unwrap(), [(64112, 64127)]);
        let nat = nat_ruleset(&s, p.ipv4, &kernel_port_ranges(&s, &p).unwrap());
        assert!(
            nat.contains("numgen inc mod 1 vmap { 0 : jump ps0 }"),
            "{nat}"
        );
        assert!(
            nat.contains("meta l4proto udp snat to 192.0.2.66:64112-64127"),
            "{nat}"
        );
        assert_eq!(nat.matches("snat to").count(), 3, "{nat}");
        assert!(nat.contains("maxseg size set 1420"));
        assert!(nat.contains("ip saddr != 192.0.2.66 counter name not_natted drop"));
    }

    #[test]
    fn fallback_mode_gives_all_ports_to_kernel() {
        let (s, p) = settings(|t| t.replace("mode = \"xdp\"", "mode = \"fallback\""));
        let ranges = kernel_port_ranges(&s, &p).unwrap();
        assert_eq!(ranges.len(), 15);
        assert_eq!((ranges[0], ranges[14]), ((6768, 6783), (64112, 64127)));
        let nat = nat_ruleset(&s, p.ipv4, &ranges);
        assert!(nat.contains("numgen inc mod 15 vmap"), "{nat}");
        assert_eq!(nat.matches("snat to").count(), 45);
        // 通常経路だけの場合は、NIC の RSS・LRO には触れない
        let steps = plan(&s, &p).unwrap();
        // NAT のテーブルは、トンネルへ転送する設定より先
        let pos = |f: &dyn Fn(&Step) -> bool| steps.iter().position(f).unwrap();
        let nat = pos(&|st| matches!(st, Step::Nft { table, .. } if table == NAT_TABLE));
        let tunnel =
            pos(&|st| matches!(st, Step::Cmd { run, .. } if run.iter().any(|a| a == "tunnel")));
        let rule =
            pos(&|st| matches!(st, Step::Cmd { run, .. } if run.iter().any(|a| a == "rule")));
        assert!(nat < tunnel && tunnel < rule);
        assert!(
            !steps
                .iter()
                .any(|x| matches!(x, Step::RssUdp4 { .. } | Step::CheckLro { .. }))
        );
    }

    #[test]
    fn reserved_ports_change_kernel_ranges() {
        let (s, p) =
            settings(|t| t.replace("mode = \"xdp\"", "mode = \"xdp\"\nreserved_ports = 32"));
        assert_eq!(
            kernel_port_ranges(&s, &p).unwrap(),
            [(60016, 60031), (64112, 64127)]
        );
        let (s, p) = settings(|t| {
            t.replace(
                "mode = \"xdp\"",
                "mode = \"xdp\"\nreserved_ports = 0\nmss = 0",
            )
        });
        let nat = nat_ruleset(&s, p.ipv4, &kernel_port_ranges(&s, &p).unwrap());
        assert!(
            !nat.contains("snat to") && !nat.contains("numgen") && !nat.contains("maxseg"),
            "{nat}"
        );
        assert!(nat.contains("not_natted drop"));
    }

    #[test]
    fn firewall_rules() {
        let (s, p) = settings(|t| t.to_string());
        let fw = fw_ruleset(&s, p.br_address);
        assert!(fw.contains("iifname \"wan0\" jump in_wan"), "{fw}");
        assert!(fw.contains("ip6 saddr 2001:db8:ffff::1 meta l4proto 4 accept"));
        assert!(fw.contains("iifname \"wan0\" ip6 saddr 2001:db8:ffff::1 meta l4proto 4 notrack"));
        assert!(fw.contains("ip6 daddr 2001:db8:ffff::1 meta l4proto 4 notrack"));
        assert!(fw.contains("iifname { \"mgmt0\" } jump in_mgmt"));
        assert!(fw.contains("tcp dport 22 accept"));
        // WAN 側のチェーンには SSH を通すルールが無い
        let in_wan = fw
            .split("chain in_wan")
            .nth(1)
            .unwrap()
            .split('}')
            .next()
            .unwrap()
            .to_string();
        assert!(!in_wan.contains("dport 22"), "{in_wan}");
        assert!(fw.contains("oifname { \"mgmt0\" } counter name forward_dropped drop"));
        // トンネルから届く転送は、応答だけ通す（forward のチェーンの最後の 2 行）
        let forward = fw.split("chain forward {").nth(1).unwrap();
        let forward = forward.split("\n    }").next().unwrap();
        let lines: Vec<&str> = forward.lines().map(str::trim).collect();
        assert_eq!(
            &lines[lines.len() - 2..],
            [
                "iifname \"map0\" ct state established,related accept",
                "iifname \"map0\" counter name forward_tunnel_dropped drop",
            ],
            "{forward}"
        );
        assert!(fw.contains("counter forward_tunnel_dropped { }"));
        // 管理用の IF が無い設定では、そのチェーンとルールを出さない
        let (s, p) = settings(|t| {
            t.replace(
                "management = [\"mgmt0\", \"lan\"]",
                "management = [\"lan\"]",
            )
        });
        let fw = fw_ruleset(&s, p.br_address);
        assert!(!fw.contains("in_mgmt") && !fw.contains("{  }"), "{fw}");
    }

    #[test]
    fn plan_order_and_undo() {
        let (s, p) = settings(|t| t.to_string());
        let steps = plan(&s, &p).unwrap();
        // 制限のテーブルが最初。プレフィックスで決まる手順は、NAT のテーブルが最初
        assert!(matches!(&steps[0], Step::Nft { table, .. } if table == FW_TABLE));
        assert!(
            matches!(&plan_map(&s, &p).unwrap()[0], Step::Nft { table, .. } if table == NAT_TABLE)
        );
        let pos = |f: &dyn Fn(&Step) -> bool| steps.iter().position(f).unwrap();
        let fw = pos(&|x| matches!(x, Step::Nft { table, .. } if table == FW_TABLE));
        let wan_up = pos(&|x| matches!(x, Step::LinkUp { iface } if iface == "wan0"));
        assert!(fw < wan_up);
        assert!(steps.contains(&Step::Addr {
            iface: "lan0".into(),
            addr: "192.168.1.1/24".into(),
            nodad: false
        }));
        assert!(steps.contains(&Step::Addr {
            iface: "wan0".into(),
            addr: "2001:db8:42:a700:c0:2:4200:a700/128".into(),
            nodad: true,
        }));
        let tunnel = steps
            .iter()
            .find_map(|x| match x {
                Step::Cmd { run, undo } if run.contains(&"tunnel".to_string()) => {
                    Some((run.join(" "), undo.clone()))
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(
            tunnel.0,
            "ip -6 tunnel add map0 mode ipip6 local 2001:db8:42:a700:c0:2:4200:a700 remote 2001:db8:ffff::1 encaplimit none"
        );
        assert_eq!(tunnel.1.unwrap().join(" "), "ip -6 tunnel del map0");
        let rules: Vec<String> = steps
            .iter()
            .filter_map(|x| match x {
                Step::Cmd {
                    run,
                    undo: Some(undo),
                } if run[1] == "rule" => Some(format!("{} / {}", run.join(" "), undo.join(" "))),
                _ => None,
            })
            .collect();
        assert_eq!(
            rules,
            [
                "ip rule add pref 1000 iif lan0 lookup 100 / ip rule del pref 1000 iif lan0 lookup 100",
                "ip rule add pref 32800 lookup 100 / ip rule del pref 32800 lookup 100",
            ]
        );
        // main の経路表には触れない
        assert!(!steps.iter().any(|x| matches!(x, Step::Cmd { run, .. } if run[1] == "route" && !run.contains(&"table".to_string()))));
    }

    #[test]
    fn parse_ethtool_output() {
        let addr_only =
            "UDP over IPV4 flows use these fields for computing Hash flow key:\nIP SA\nIP DA\n";
        let with_ports = "UDP over IPV4 flows use these fields for computing Hash flow key:\nIP SA\nIP DA\nL4 bytes 0 & 1 [TCP/UDP src port]\nL4 bytes 2 & 3 [TCP/UDP dst port]\n";
        assert_eq!(parse_rss_has_ports(addr_only), Some(false));
        assert_eq!(parse_rss_has_ports(with_ports), Some(true));
        assert_eq!(parse_rss_has_ports(""), None);
        assert_eq!(
            parse_lro_on("tcp-segmentation-offload: on\nlarge-receive-offload: off\n"),
            Some(false)
        );
        assert_eq!(parse_lro_on("large-receive-offload: on\n"), Some(true));
        assert_eq!(
            parse_lro_on("large-receive-offload: off [fixed]\n"),
            Some(false)
        );
        assert_eq!(parse_lro_on("rx-checksumming: on\n"), None);
    }

    #[test]
    fn ntp_places_chrony_fragment_last() {
        // 既定（[ntp] なし）では、ファイルを置かない
        let (s, _) = settings(|t| t.to_string());
        assert!(
            !plan_base(&s)
                .iter()
                .any(|st| matches!(st, Step::File { .. }))
        );
        let (s, _) = settings(|t| format!("{t}\n[ntp]\nenabled = true\n"));
        let steps = plan_base(&s);
        let Some(Step::File {
            path,
            content,
            reload,
            ..
        }) = steps.last()
        else {
            panic!("最後の手順が File でない: {:?}", steps.last());
        };
        assert_eq!(path, Path::new("/etc/chrony/conf.d/mapex.conf"));
        assert!(
            content.contains("binddevice lan0\nallow 192.168.1.0/24\n"),
            "{content}"
        );
        assert_eq!(reload.join(" "), "systemctl try-restart chrony.service");
    }

    const SEGMENTS: &str = r#"
[[segments]]
name = "transit"
iface = "lan1"
address = "198.51.100.1/30"
[[segments]]
name = "closed"
iface = "lan2"
address = "198.51.100.9/29"
internet = false
input = "open"
[[routes]]
to = "198.51.100.128/25"
via = "198.51.100.2"
[[forward_rules]]
from = "transit"
to = "lan"
proto = "tcp"
dport = [22]
"#;

    #[test]
    fn no_segments_changes_nothing() {
        let (s, p) = settings(|t| t.to_string());
        let fw = fw_ruleset(&s, s.rule.br_address);
        assert!(!fw.contains("segment"));
        let base: Vec<String> = plan_base(&s).iter().map(Step::describe).collect();
        assert!(!base.iter().any(|l| l.contains("table 100")));
        let rules = plan_map(&s, &p)
            .unwrap()
            .iter()
            .filter(|st| matches!(st, Step::Cmd { run, .. } if run[1] == "rule"))
            .count();
        assert_eq!(rules, 2);
    }

    #[test]
    fn backup_plan_and_ruleset() {
        // 無効（既定）では、何も足さない
        let (s, _) = settings(|t| t.to_string());
        assert!(s.backup.is_none());
        assert!(!fw_ruleset(&s, s.rule.br_address).contains("backup"));
        let base: Vec<String> = plan_base(&s).iter().map(Step::describe).collect();
        assert!(
            !base
                .iter()
                .any(|l| l.contains("101") || l.contains("backup"))
        );

        let (s, _) = settings(|t| {
            format!(
                "{t}{SEGMENTS}\n[backup]\nenabled = true\niface = \"bk0\"\nmonitor_target = \"203.0.113.10\"\nstate = \"/nonexistent/mapex-backup\"\n"
            )
        });
        let base: Vec<String> = plan_base(&s).iter().map(Step::describe).collect();
        for want in [
            "sysctl net.ipv6.conf.bk0.disable_ipv6=1",
            "ip link set bk0 up",
            "ip route replace unreachable default metric 4294967295 table 101",
            "ip rule add pref 998 fwmark 0x6d70 lookup 100",
            // 接続経路と静的経路は、予備の回線の経路表にも入れる
            "ip route add 192.168.1.0/24 dev lan0 table 101",
            "ip route add 198.51.100.0/30 dev lan1 table 101",
            "ip route add 198.51.100.128/25 via 198.51.100.2 dev lan1 table 101",
        ] {
            assert!(base.iter().any(|l| l == want), "{want} が無い: {base:#?}");
        }
        assert!(base.iter().any(
            |l| l.contains("table ip mapex_backup") && l.contains("oifname \"bk0\" masquerade")
        ));
        // 既定の経路は、DHCP で受け取るまで入れない
        assert!(!base.iter().any(|l| l.contains("default via")));
        // 切り替えの rule：家の LAN と、インターネットへ出すセグメント、ルーター自身
        let sw: Vec<String> = plan_backup_switch(&s).iter().map(Step::describe).collect();
        assert_eq!(
            sw,
            [
                "ip rule add pref 999 iif lan0 lookup 101",
                "ip rule add pref 999 iif lan1 lookup 101",
                "ip rule add pref 32799 lookup 101",
            ]
        );
        let fw = fw_ruleset(&s, s.rule.br_address);
        for want in [
            "iifname \"bk0\" jump in_backup",
            "udp sport 67 udp dport 68 accept",
            "counter name backup_input_dropped drop",
            "iifname \"bk0\" ct state established,related accept",
            "iifname \"bk0\" counter name backup_dropped drop",
            "oifname \"bk0\" meta nfproto ipv4 iifname { \"lan0\", \"lan1\" } accept",
            "oifname \"bk0\" counter name backup_dropped drop",
        ] {
            assert!(fw.lines().any(|l| l.trim() == want), "{want} が無い:\n{fw}");
        }
        assert_eq!(
            backup_route_argv("replace", "bk0", Some(Ipv4Addr::new(198, 51, 100, 201))).join(" "),
            "ip route replace default via 198.51.100.201 dev bk0 metric 10 table 101"
        );
        assert_eq!(
            backup_route_argv("del", "bk0", None).join(" "),
            "ip route del default metric 10 table 101"
        );
    }

    #[test]
    fn segment_services() {
        const SVC: &str = "\n[dns]\nenabled = true\n[ntp]\nenabled = true\n";
        let with = |services: &str| {
            format!(
                "{SVC}[[segments]]\nname = \"transit\"\niface = \"lan1\"\naddress = \"198.51.100.1/30\"\nservices = {services}\n"
            )
        };
        // 指定なし：セグメントからの DNS・NTP は通さない。chrony は LAN の IF に固定する
        let (s, _) = settings(|t| format!("{t}{}", with("[]")));
        let fw = fw_ruleset(&s, s.rule.br_address);
        assert!(
            !fw.contains("dport 53") && !fw.contains("dport 123"),
            "{fw}"
        );
        let sv = &s.lan_services;
        assert!(!sv.dnsmasq_config("lan0", None).contains("interface=lan1"));
        assert!(
            sv.chrony_fragment_content("lan0")
                .unwrap()
                .contains("binddevice lan0")
        );

        let (s, _) = settings(|t| format!("{t}{}", with("[\"dns\", \"ntp\"]")));
        let fw = fw_ruleset(&s, s.rule.br_address);
        let chain = fw.split("chain in_segment {").nth(1).unwrap();
        let chain = chain.split("\n    }").next().unwrap();
        let lines: Vec<&str> = chain
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        assert_eq!(
            &lines[lines.len() - 3..],
            [
                "iifname \"lan1\" meta l4proto { tcp, udp } th dport 53 accept",
                "iifname \"lan1\" udp dport 123 accept",
                "counter name segment_input_dropped drop",
            ]
        );
        let sv = &s.lan_services;
        let conf = sv.dnsmasq_config("lan0", None);
        assert!(
            conf.contains(
                "interface=lan0\ninterface=lan1\nno-dhcp-interface=lan1\nexcept-interface=lo\n"
            ),
            "{conf}"
        );
        let frag = sv.chrony_fragment_content("lan0").unwrap();
        // 待ち受けの IF は固定しない。応答を返す相手は、家の LAN とそのセグメント（と、その先の静的経路の宛先）だけ
        let allow: Vec<&str> = frag.lines().filter(|l| l.starts_with("allow")).collect();
        assert!(
            !frag.contains("binddevice") && allow.len() >= 2 && allow[0] == "allow 192.168.1.0/24",
            "{frag}"
        );
        assert!(
            allow
                .iter()
                .all(|l| l.starts_with("allow ") && !l.contains(':') && !l.ends_with("/0")),
            "{frag}"
        );

        // dns だけ：chrony は LAN の IF に固定したまま
        let (s, _) = settings(|t| format!("{t}{}", with("[\"dns\"]")));
        assert!(
            s.lan_services
                .chrony_fragment_content("lan0")
                .unwrap()
                .contains("binddevice lan0")
        );
        assert!(!fw_ruleset(&s, s.rule.br_address).contains("dport 123"));

        // 提供するサービスが有効でない、知らない名前はエラー
        for text in [
            "[[segments]]\nname = \"t\"\niface = \"lan1\"\naddress = \"198.51.100.1/30\"\nservices = [\"dns\"]\n".to_string(),
            "[[segments]]\nname = \"t\"\niface = \"lan1\"\naddress = \"198.51.100.1/30\"\nservices = [\"ntp\"]\n".to_string(),
            with("[\"dhcp\"]"),
        ] {
            assert!(try_settings(|t| format!("{t}{text}")).is_err(), "{text}");
        }
    }

    #[test]
    fn backup_dns_rules() {
        let a: Ipv4Addr = "198.51.100.53".parse().unwrap();
        let b: Ipv4Addr = "203.0.113.53".parse().unwrap();
        assert!(plan_backup_dns(&[]).is_empty());
        // 同じサーバーが 2 回あっても、rule は 1 つ
        let lines: Vec<String> = plan_backup_dns(&[a, b, a])
            .iter()
            .map(Step::describe)
            .collect();
        assert_eq!(
            lines,
            [
                "ip rule add pref 997 to 198.51.100.53/32 lookup 101",
                "ip rule add pref 997 to 203.0.113.53/32 lookup 101",
            ]
        );
        // 監視の印（998）と、LAN から来た通信の切り替え（999）より先に評価される
        const _: () = assert!(
            RULE_PREF_BACKUP_DNS < RULE_PREF_MONITOR && RULE_PREF_MONITOR < RULE_PREF_BACKUP_LAN
        );
    }

    #[test]
    fn syslog_fragment_and_snmp_rule() {
        // 無効（既定）では、何も足さない
        let (s, _) = settings(|t| t.to_string());
        assert!(s.syslog.is_none() && s.snmp.is_none());
        assert!(
            !plan_base(&s)
                .iter()
                .any(|st| matches!(st, Step::File { .. }))
        );
        assert!(!fw_ruleset(&s, s.rule.br_address).contains("161"));

        let (s, _) = settings(|t| {
            format!(
                "{t}\n[syslog]\nenabled = true\nserver = \"192.168.1.5\"\n[snmp]\nenabled = true\ncommunity = \"test-comm\"\nallow_from = [\"192.168.1.20\"]\n"
            )
        });
        let steps = plan_base(&s);
        let files: Vec<(&PathBuf, bool, String)> = steps
            .iter()
            .filter_map(|st| match st {
                Step::File { path, secret, .. } => Some((path, *secret, st.describe())),
                _ => None,
            })
            .collect();
        // SNMP の設定は net up では置かない（専用の unit が生成する）
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, &PathBuf::from("/etc/rsyslog.d/60-mapex.conf"));
        assert!(!files[0].1 && files[0].2.contains("*.notice action(type=\"omfwd\""));
        assert!(files[0].2.contains("systemctl try-restart rsyslog.service"));
        assert!(!steps.iter().any(|st| st.describe().contains("test-comm")));
        // 管理用の IF で、SNMP を通す
        let fw = fw_ruleset(&s, s.rule.br_address);
        let chain = fw.split("chain in_mgmt {").nth(1).unwrap();
        let chain = chain.split("\n    }").next().unwrap();
        assert!(chain.lines().any(|l| l.trim() == "udp dport 161 accept"));
    }

    #[test]
    fn mgmt_conflicts_are_found() {
        let (s, _) = settings(|t| format!("{t}{SEGMENTS}"));
        let net = |a: &str, len| {
            (
                "mgmt0".to_string(),
                segments::network_of(a.parse().unwrap(), len),
            )
        };
        // ip -o -4 addr の出力から、サブネットを取り出す
        let text = "2: mgmt0    inet 203.0.113.7/24 brd 203.0.113.255 scope global mgmt0\\       valid_lft forever preferred_lft forever\n";
        assert_eq!(parse_addr_subnets(text), [net("203.0.113.0", 24).1]);
        assert!(parse_addr_subnets("").is_empty());
        // 重ならない
        assert!(mgmt_conflicts(&s, &[net("203.0.113.0", 24)]).is_empty());
        // 管理用のサブネットが、セグメント（/30・/29）と静的経路の宛先（/25）を含む
        let found = mgmt_conflicts(&s, &[net("198.51.100.0", 24)]);
        assert_eq!(found.len(), 3, "{found:#?}");
        // 静的経路の宛先（/25）が、管理用のサブネット（/28）を含む
        let found = mgmt_conflicts(&s, &[net("198.51.100.144", 28)]);
        assert_eq!(found.len(), 1, "{found:#?}");
        assert!(
            found[0].contains("静的経路の宛先 198.51.100.128/25"),
            "{found:#?}"
        );
    }

    #[test]
    fn mgmt_check_warns_when_unchecked() {
        let (s, _) = settings(|t| format!("{t}{SEGMENTS}"));
        let net = segments::network_of("198.51.100.0".parse().unwrap(), 24);
        // アドレスが無い IF・読めない IF は警告。ほかの IF の重なりは、そのまま見つかる
        let ifc = |name: &str, nets, up| MgmtIface {
            name: name.into(),
            nets,
            up,
        };
        let check = mgmt_check_from(
            &s,
            vec![
                ifc("mgmt0", Ok(vec![]), true),
                ifc("mgmt1", Err("no such device".into()), true),
                ifc("mgmt2", Ok(vec![net]), true),
            ],
        );
        assert_eq!(check.conflicts.len(), 3, "{check:#?}");
        assert_eq!(check.warnings.len(), 2, "{check:#?}");
        assert!(check.warnings[0].contains("管理用の IF mgmt0 に IPv4 アドレスが無いので"));
        assert!(
            check.warnings[1]
                .contains("管理用の IF mgmt1 のアドレスを読めない（no such device）ので")
        );
        // セグメントも静的経路も無ければ、アドレスの無い IF の警告は出さない
        let (s, _) = settings(|t| t.to_string());
        let check = mgmt_check_from(&s, vec![ifc("mgmt0", Ok(vec![]), true)]);
        assert_eq!(check, MgmtCheck::default());
        // 家の LAN（192.168.1.0/24）と同じサブネットが、有効な管理用の IF に付いている → エラー
        let same = segments::network_of("192.168.1.0".parse().unwrap(), 24);
        let check = mgmt_check_from(&s, vec![ifc("mgmt0", Ok(vec![same]), true)]);
        assert_eq!(check.conflicts.len(), 1, "{check:#?}");
        assert!(
            check.conflicts[0]
                .contains("家の LAN のサブネット 192.168.1.0/24 が、管理用の IF mgmt0（有効）"),
            "{check:#?}"
        );
        // 含む・含まれる関係でも同じ。無効（down）の IF と、重ならないサブネットは対象にしない
        let wide = segments::network_of("192.168.0.0".parse().unwrap(), 16);
        assert_eq!(
            mgmt_check_from(&s, vec![ifc("mgmt0", Ok(vec![wide]), true)])
                .conflicts
                .len(),
            1
        );
        assert_eq!(
            mgmt_check_from(&s, vec![ifc("mgmt0", Ok(vec![same]), false)]),
            MgmtCheck::default()
        );
        assert_eq!(
            mgmt_check_from(&s, vec![ifc("mgmt0", Ok(vec![net]), true)]),
            MgmtCheck::default()
        );
    }

    #[test]
    fn mgmt_arp_sysctl() {
        let ifaces = ["mgmt0".to_string(), "gone0".to_string()];
        let steps: Vec<String> = mgmt_arp_steps(&ifaces, |i| i == "mgmt0")
            .iter()
            .map(Step::describe)
            .collect();
        assert_eq!(
            steps,
            [
                "sysctl net.ipv4.conf.mgmt0.arp_ignore=1",
                "sysctl net.ipv4.conf.mgmt0.arp_announce=2"
            ]
        );
    }

    #[test]
    fn gratuitous_arp_after_lan_address() {
        let (s, _) = settings(|t| t.to_string());
        let steps = plan_base(&s);
        let addr = steps
            .iter()
            .position(|st| matches!(st, Step::Addr { iface, .. } if iface == "lan0"))
            .expect("LAN のアドレス");
        assert_eq!(
            steps[addr + 1],
            Step::GratuitousArp {
                iface: "lan0".into()
            }
        );
    }

    #[test]
    fn dns_use_for_router_places_resolved_fragment() {
        // 既定（use_for_router なし）では、置かない
        let (s, _) = settings(|t| format!("{t}\n[dns]\nenabled = true\n"));
        assert!(
            !plan_base(&s)
                .iter()
                .any(|st| matches!(st, Step::File { .. }))
        );
        let (s, _) = settings(|t| format!("{t}\n[dns]\nenabled = true\nuse_for_router = true\n"));
        let steps = plan_base(&s);
        let Some(Step::File {
            path,
            content,
            reload,
            ..
        }) = steps.last()
        else {
            panic!("最後の手順が File でない: {:?}", steps.last());
        };
        assert_eq!(path, Path::new("/etc/systemd/resolved.conf.d/mapex.conf"));
        assert!(
            content.ends_with("[Resolve]\nDNS=192.168.1.1\nDomains=~.\n"),
            "{content}"
        );
        assert_eq!(
            reload.join(" "),
            "systemctl try-reload-or-restart systemd-resolved.service"
        );
        // [dns] が無効なら、use_for_router は効かない
        let (s, _) = settings(|t| format!("{t}\n[dns]\nenabled = false\nuse_for_router = true\n"));
        assert!(s.lan_services.resolved_fragment_content().is_none());
    }

    #[test]
    fn segments_plan_and_ruleset() {
        let (s, p) = settings(|t| format!("{t}{SEGMENTS}"));
        assert_eq!(s.local_prefixes.len(), 4);
        let base: Vec<String> = plan_base(&s).iter().map(Step::describe).collect();
        for want in [
            "ip link set lan1 up",
            "ip addr add 198.51.100.1/30 dev lan1",
            "ip addr add 198.51.100.9/29 dev lan2",
            "ip route add 192.168.1.0/24 dev lan0 table 100",
            "ip route add 198.51.100.0/30 dev lan1 table 100",
            "ip route add 198.51.100.8/29 dev lan2 table 100",
            "ip route add 198.51.100.128/25 via 198.51.100.2 dev lan1",
            "ip route add 198.51.100.128/25 via 198.51.100.2 dev lan1 table 100",
        ] {
            assert!(base.iter().any(|l| l == want), "{want} が無い: {base:#?}");
        }
        // トンネルの経路表を引くのは、家の LAN と、インターネットへ出すセグメントだけ
        let map: Vec<String> = plan_map(&s, &p)
            .unwrap()
            .iter()
            .map(Step::describe)
            .collect();
        assert!(
            map.iter()
                .any(|l| l == "ip rule add pref 1000 iif lan1 lookup 100")
        );
        assert!(!map.iter().any(|l| l.contains("iif lan2")));
        let fw = fw_ruleset(&s, s.rule.br_address);
        for want in [
            "counter segment_dropped { }",
            "iifname \"lan1\" jump in_segment",
            "iifname \"lan2\" oifname \"map0\" counter name segment_dropped drop",
            "oifname \"lan2\" iifname \"map0\" counter name segment_dropped drop",
            "iifname \"lan0\" oifname \"lan1\" jump forward_segment",
            "iifname \"lan2\" oifname \"lan1\" jump forward_segment",
            "ct state established,related accept",
            "iifname \"lan1\" oifname \"lan0\" meta nfproto ipv4 tcp dport { 22 } accept",
        ] {
            assert!(fw.lines().any(|l| l.trim() == want), "{want} が無い:\n{fw}");
        }
        // input = "open" のセグメントは、ルーター自身宛てを制限しない。同じ IF の中の転送は対象にしない
        assert!(!fw.contains("iifname \"lan2\" jump in_segment"));
        assert!(!fw.contains("iifname \"lan0\" oifname \"lan0\""));
        // forward_segment の最後は破棄
        let chain = fw.split("chain forward_segment {").nth(1).unwrap();
        let last = chain
            .split("\n    }")
            .next()
            .unwrap()
            .trim()
            .lines()
            .last()
            .unwrap()
            .trim();
        assert_eq!(last, "counter name segment_dropped drop");
    }

    fn with_lan6(text: &str) -> String {
        format!("{text}\n[lan_ipv6]\nenabled = true\n")
    }

    #[test]
    fn lan_ipv6_is_off_by_default() {
        let (s, _) = settings(|t| t.to_string());
        assert_eq!(s.lan_ipv6_subnet, None);
        let fw = fw_ruleset(&s, s.rule.br_address);
        assert!(!fw.contains("forward6") && !fw.contains("lan6"));
        assert!(
            !plan_base(&s)
                .iter()
                .any(|st| matches!(st, Step::Sysctl { key, .. } if key.contains("ipv6")))
        );
        assert!(plan_lan6(&s, &"2001:db8:42:a700::/56".parse().unwrap()).is_empty());
    }

    #[test]
    fn lan_ipv6_base_enables_forwarding_and_filters() {
        let (s, _) = settings(with_lan6);
        assert_eq!(s.lan_ipv6_subnet, Some(1));
        let base = plan_base(&s);
        assert!(
            base.iter()
                .any(|st| matches!(st, Step::Sysctl { key, value }
            if key == "net.ipv6.conf.all.forwarding" && value == "1"))
        );
        let fw = fw_ruleset(&s, s.rule.br_address);
        // LAN と WAN の間の IPv6 だけを、専用のチェーンへ送る。その後の「WAN を通る転送は破棄」は残る
        let forward = fw.split("chain forward {").nth(1).unwrap();
        let out = forward
            .find("meta nfproto ipv6 iifname \"lan0\" oifname \"wan0\" jump forward6_out")
            .unwrap();
        let inn = forward
            .find("meta nfproto ipv6 iifname \"wan0\" oifname \"lan0\" jump forward6_in")
            .unwrap();
        let drop = forward
            .find("iifname \"wan0\" counter name forward_dropped drop")
            .unwrap();
        assert!(out < drop && inn < drop);
        // 管理用の IF との間の転送の破棄は、IPv6 の規則より前
        assert!(forward.find("iifname { \"mgmt0\" }").unwrap() < out);
        assert!(fw.contains("ip6 saddr != @lan6 counter name forward6_spoofed drop"));
        assert!(fw.contains("ip6 daddr != @lan6 counter name forward6_dropped drop"));
        let inbound = fw.split("chain forward6_in {").nth(1).unwrap();
        assert!(inbound.contains("ct state established,related accept"));
        assert!(
            inbound
                .trim_end()
                .ends_with("counter name forward6_dropped drop\n    }\n}")
        );
    }

    #[test]
    fn lan_ipv6_prefix_steps() {
        let (s, _) = settings(with_lan6);
        let steps = plan_lan6(&s, &"2001:db8:42:a700::/56".parse().unwrap());
        let text: Vec<String> = steps.iter().map(Step::describe).collect();
        assert_eq!(
            text,
            [
                "nft add element inet mapex_fw lan6 { 2001:db8:42:a701::/64 }",
                "ip -6 route add unreachable 2001:db8:42:a700::/56",
                "ip addr add 2001:db8:42:a701::1/64 dev lan0",
            ]
        );
        // 元に戻すコマンド
        assert!(matches!(&steps[0], Step::Cmd { undo: Some(u), .. }
            if u.join(" ") == "nft delete element inet mapex_fw lan6 { 2001:db8:42:a701::/64 }"));
        assert!(matches!(&steps[1], Step::Cmd { undo: Some(u), .. }
            if u.join(" ") == "ip -6 route del unreachable 2001:db8:42:a700::/56"));
    }

    #[test]
    fn lan_ipv6_subnet_id_and_prefix_without_room() {
        let (s, _) = settings(|t| format!("{t}\n[lan_ipv6]\nenabled = true\nsubnet_id = 16\n"));
        let steps = plan_lan6(&s, &"2001:db8:42:a700::/56".parse().unwrap());
        assert!(steps[2].describe().contains("2001:db8:42:a710::1/64"));
        // 受け取ったプレフィックスに /64 の余りが無い場合は、警告だけ（IPv4 の設定は止めない）
        let steps = plan_lan6(&s, &"2001:db8:42:a700::/64".parse().unwrap());
        assert!(matches!(&steps[..], [Step::Warn { .. }]));
        // 番号 0 と、固定のプレフィックスの範囲を超える番号は、設定のエラー
        for bad in ["subnet_id = 0", "subnet_id = 256"] {
            let text = format!(
                "[interfaces]\nwan0 = \"wan0\"\nlan0 = \"lan0\"\n[roles]\nwan = \"wan0\"\nlan = [\"lan0\"]\n[map]\nrule_ipv6 = \"2001:db8::/40\"\nrule_ipv4 = \"192.0.2.0/24\"\nea_bits = 16\npsid_offset = 4\nbr_address = \"2001:db8:ffff::1\"\nprefix = \"2001:db8:42:a700::/56\"\n[lan_ipv6]\nenabled = true\n{bad}\n"
            );
            assert!(
                Settings::resolve(
                    Some(FileConfig::parse(&text).unwrap()),
                    &SettingsArgs::default()
                )
                .is_err(),
                "{bad}"
            );
        }
    }
}
