//! 設定ファイル（TOML）と CLI の引数から、動作に使う設定を決める。
//!
//! 優先順位は、CLI の引数 → 設定ファイル → 既定値。ファイルの形は `config/mapex.example.toml` を参照。
//! 値の検査はここで行い、エラーには設定ファイルのキー名を入れる。

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context as _, anyhow, bail};
use clap::{Args, ValueEnum};
use mapex_common::nat::{MAX_LOCAL_PREFIXES, Timeouts};
use mapex_common::port::PortSet;
use mapex_core::{CeAddressFormat, Ipv4Prefix, Ipv6Prefix, MapParams, MapRule};
use serde::Deserialize;

/// 通常経路のトンネル（ip6tnl）の IF 名。
pub const TUNNEL_IFACE: &str = "map0";

/// 既定値（`mapex run --help` の説明と同じ）。
pub const DEFAULT_MAX_SHARED_CONNS: u32 = 4096;
pub const DEFAULT_MSS: u16 = 1420;
/// LAN 側に割り当てる /64 の番号の既定値（0 は CE アドレスが使う）。
pub const DEFAULT_LAN_IPV6_SUBNET: u32 = 1;
pub const DEFAULT_TUNNEL_MTU: u16 = 1460;
pub const DEFAULT_GC_INTERVAL_MS: u64 = 1000;
pub const DEFAULT_UDP_TIMEOUT: u32 = 300;
pub const DEFAULT_ICMP_TIMEOUT: u32 = 60;
pub const DEFAULT_TCP_ESTABLISHED_TIMEOUT: u32 = 7440;
pub const DEFAULT_TCP_TRANSITORY_TIMEOUT: u32 = 240;
pub const DEFAULT_TCP_CLOSED_TIMEOUT: u32 = 10;

/// XDP の動作モード。
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Mode {
    /// ドライバ内で実行する（veth・ixgbe が対応）
    Native,
    /// sk_buff を作った後で実行する（どの IF でも動くが遅い）
    Skb,
}

/// データ転送の方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Datapath {
    /// XDP で転送する。通常経路には、残したポートだけを使わせる
    Xdp,
    /// 通常経路（ip6tnl + nftables）だけで転送する。全ポートを通常経路が使う
    Fallback,
}

/// 設定ファイルと共通の CLI の引数。`run`・`net up`・`net plan` で同じものを使う。
/// 引数で指定した値は、設定ファイルの値より優先する。
#[derive(Debug, Args, Default)]
pub struct SettingsArgs {
    /// 設定ファイル（TOML）。省略時は、必要な値をすべて引数で指定する
    #[arg(short, long)]
    pub config: Option<PathBuf>,
    /// LAN 側の IF 名（lan_ingress を載せる）
    #[arg(long)]
    pub lan_iface: Option<String>,
    /// WAN 側の IF 名（wan_ingress を載せる）
    #[arg(long)]
    pub wan_iface: Option<String>,
    /// XDP の動作モード（既定は native）
    #[arg(short, long, value_enum)]
    pub mode: Option<Mode>,
    /// ルール IPv6 プレフィックス（例：2001:db8::/40）
    #[arg(long)]
    pub rule_ipv6: Option<Ipv6Prefix>,
    /// ルール IPv4 プレフィックス（例：192.0.2.0/24）
    #[arg(long)]
    pub rule_ipv4: Option<Ipv4Prefix>,
    /// EA ビット長
    #[arg(long)]
    pub ea_bits: Option<u8>,
    /// PSID オフセット
    #[arg(long)]
    pub psid_offset: Option<u8>,
    /// BR の IPv6 アドレス
    #[arg(long)]
    pub br_address: Option<Ipv6Addr>,
    /// CE アドレスの形式（draft03 | rfc7597）。既定は実回線（v6プラス系）の形式の draft03
    #[arg(long)]
    pub ce_address_format: Option<CeAddressFormat>,
    /// 受け取った IPv6 プレフィックス（例：2001:db8:42:a700::/56）
    #[arg(long)]
    pub prefix: Option<Ipv6Prefix>,
    /// NAT せずに通常経路へ渡す宛先（LAN 側のサブネットなど）。最大 4 個。
    /// 省略時は、設定ファイルの [lan] address のサブネット
    #[arg(long = "local-prefix")]
    pub local_prefixes: Vec<Ipv4Prefix>,
    /// 通常経路（ip6tnl + nftables）に残すポートの数。ポートセットの末尾から取る。
    /// 1 ブロックのポート数の倍数で指定する。既定は 1 ブロック分
    #[arg(long)]
    pub reserved_ports: Option<u32>,
    /// 使い回しで割り当てる通信の数の上限（全プロトコルの合計。既定は 4096）。
    /// XDP の外側ポートがすべて使用中のときに、相手が違う通信でポートを使い回す
    #[arg(long)]
    pub max_shared_conns: Option<u32>,
    /// WAN の受信を、cpumap でこの CPU（カンマ区切り）へ振り分ける。省略時は振り分けない
    /// （受信キューの CPU で処理する）。設定ファイルの値を上書きする。空の指定（--wan-spread-cpus=）で無効にする
    #[arg(long, value_delimiter = ',', num_args = 0..)]
    pub wan_spread_cpus: Option<Vec<u32>>,
    /// 振り分け先の CPU ごとのキューの長さ（パケット数。既定は 2048、1〜16384）。満杯のあいだに届いた
    /// パケットは破棄される（wan_spread_drop_queue）
    #[arg(long)]
    pub wan_spread_queue: Option<u32>,
    /// TCP SYN の MSS の上限（既定は 1420）。0 なら書き換えない
    #[arg(long)]
    pub mss: Option<u16>,
    /// トンネルの MTU（既定は 1460）。これを超える IPv4 パケットは通常経路へ渡す
    #[arg(long)]
    pub tunnel_mtu: Option<u16>,
    /// 通信が無い UDP を NAT 表に残す秒数（既定は 300。RFC 4787 REQ-5 の推奨値）
    #[arg(long)]
    pub udp_timeout: Option<u32>,
    /// ICMP echo（既定は 60。RFC 5508 REQ-2 の下限）
    #[arg(long)]
    pub icmp_timeout: Option<u32>,
    /// TCP：接続が成立している（既定は 7440。RFC 5382 REQ-5 の下限 2 時間 4 分）
    #[arg(long)]
    pub tcp_established_timeout: Option<u32>,
    /// TCP：成立前、または片方だけ FIN を見た（既定は 240。RFC 5382 REQ-5 の下限 4 分）
    #[arg(long)]
    pub tcp_transitory_timeout: Option<u32>,
    /// TCP：RST を見た、または両方向の FIN を見た（既定は 10）
    #[arg(long)]
    pub tcp_closed_timeout: Option<u32>,
    /// NAT 表を片付ける間隔（ミリ秒。既定は 1000）
    #[arg(long)]
    pub gc_interval_ms: Option<u64>,
    /// 受け取ったプレフィックスの状態ファイル（`mapex prefix` が書く）。
    /// プレフィックスを固定で指定していない場合に読む
    #[arg(long)]
    pub prefix_state: Option<PathBuf>,
}

/// 設定ファイルの形。書かれていないキーは None のままにして、後で既定値を入れる。
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    #[serde(default)]
    interfaces: BTreeMap<String, String>,
    roles: Option<FileRoles>,
    map: Option<FileMap>,
    lan: Option<FileLan>,
    lan_ipv6: Option<FileLanIpv6>,
    dhcp: Option<crate::lansvc::FileDhcp>,
    dns: Option<crate::lansvc::FileDns>,
    ntp: Option<crate::lansvc::FileNtp>,
    services: Option<crate::lansvc::FileServices>,
    #[serde(default)]
    segments: Vec<crate::segments::FileSegment>,
    #[serde(default)]
    routes: Vec<crate::segments::FileRoute>,
    #[serde(default)]
    forward_rules: Vec<crate::segments::FileForwardRule>,
    #[serde(default)]
    port_forwards: Vec<crate::pf::FilePortForward>,
    backup: Option<crate::backup::FileBackup>,
    syslog: Option<crate::mgmtsvc::FileSyslog>,
    snmp: Option<crate::mgmtsvc::FileSnmp>,
    datapath: Option<FileDatapath>,
    timeouts: Option<FileTimeouts>,
    /// 通知（未実装）。読み飛ばす
    #[allow(dead_code)]
    notify: Option<toml::Value>,
    /// 管理画面（`mapex serve`）の設定。ここでは読み飛ばす（内容の検査は管理画面の側が行う）
    #[allow(dead_code)]
    console: Option<toml::Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileRoles {
    wan: Option<String>,
    lan: Option<Vec<String>>,
    management: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileMap {
    rule_ipv6: Option<String>,
    rule_ipv4: Option<String>,
    ea_bits: Option<u8>,
    psid_offset: Option<u8>,
    br_address: Option<String>,
    ce_address_format: Option<String>,
    prefix: Option<String>,
    /// 受け取ったプレフィックスの状態ファイル（固定の prefix が無い場合に読む）
    prefix_state: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileLan {
    address: Option<String>,
}

/// LAN 側へのネイティブ IPv6 の提供。
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileLanIpv6 {
    /// 有効にするか（既定は false。false のあいだ、IPv6 の転送は行わない）
    enabled: Option<bool>,
    /// 受け取ったプレフィックスの中の、LAN 側に割り当てる /64 の番号（既定は 1。0 は CE アドレスが使う）
    subnet_id: Option<u32>,
    /// LAN 側へ RA を送るか（既定は false。dnsmasq が送る。端末は SLAAC でアドレスを作る）
    ra: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileDatapath {
    mode: Option<String>,
    xdp_mode: Option<String>,
    reserved_ports: Option<u32>,
    max_shared_conns: Option<u32>,
    /// WAN の受信の振り分け先の CPU。省略・空は振り分けない
    wan_spread_cpus: Option<Vec<u32>>,
    /// 振り分け先の CPU ごとのキューの長さ（パケット数）
    wan_spread_queue: Option<u32>,
    mss: Option<u16>,
    tunnel_mtu: Option<u16>,
    gc_interval_ms: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileTimeouts {
    udp: Option<u32>,
    icmp: Option<u32>,
    tcp_established: Option<u32>,
    tcp_transitory: Option<u32>,
    tcp_closed: Option<u32>,
}

impl FileConfig {
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        toml::from_str(text).map_err(|e| anyhow!("設定ファイルを読めない: {e}"))
    }

    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("設定ファイル {} を開けない", path.display()))?;
        Self::parse(&text).with_context(|| format!("設定ファイル {}", path.display()))
    }
}

/// 通信が無い状態で NAT 表の要素を残す時間（秒）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeoutSecs {
    pub udp: u32,
    pub icmp: u32,
    pub tcp_established: u32,
    pub tcp_transitory: u32,
    pub tcp_closed: u32,
}

impl TimeoutSecs {
    pub fn to_timeouts(self) -> Timeouts {
        Timeouts::from_secs(
            self.udp,
            self.icmp,
            self.tcp_established,
            self.tcp_transitory,
            self.tcp_closed,
        )
    }
}

/// 検査済みの設定。
#[derive(Debug, Clone)]
pub struct Settings {
    /// WAN 側の物理 IF 名
    pub wan_iface: String,
    /// LAN 側の物理 IF 名
    pub lan_iface: String,
    /// 管理用の物理 IF 名（`[roles] management` のうち、"lan" 以外）
    pub mgmt_ifaces: Vec<String>,
    pub datapath: Datapath,
    pub xdp_mode: Mode,
    pub rule: MapRule,
    /// 受け取ったプレフィックス（固定で指定した場合）
    pub prefix: Option<Ipv6Prefix>,
    /// LAN 側の IF に付ける IPv4 アドレスとプレフィックス長
    pub lan_address: Option<(Ipv4Addr, u8)>,
    /// LAN 側へネイティブ IPv6 を提供する場合の、LAN 側に割り当てる /64 の番号（None は提供しない）
    pub lan_ipv6_subnet: Option<u32>,
    /// LAN 側のサービス（DHCP・DNS の中継・RA・時刻）
    pub lan_services: crate::lansvc::LanServices,
    /// 家の LAN 以外のセグメント、静的経路、セグメント間の許可
    pub segments: crate::segments::Segments,
    /// ポート開放（静的 NAPT）。無効の行も含む
    pub port_forwards: Vec<crate::pf::PortForward>,
    /// 予備の回線（無効なら None）
    pub backup: Option<crate::backup::Backup>,
    /// ログの転送（無効なら None）
    pub syslog: Option<crate::mgmtsvc::Syslog>,
    /// SNMP（無効なら None）
    pub snmp: Option<crate::mgmtsvc::Snmp>,
    /// NAT せずに通常経路へ渡す宛先
    pub local_prefixes: Vec<Ipv4Prefix>,
    /// 通常経路に残すポートの数（None は 1 ブロック分）
    pub reserved_ports: Option<u32>,
    pub max_shared_conns: u32,
    /// WAN の受信の振り分け先の CPU（空は振り分けない）
    pub wan_spread_cpus: Vec<u32>,
    /// 振り分け先の CPU ごとのキューの長さ（パケット数）
    pub wan_spread_queue: u32,
    pub mss: u16,
    pub tunnel_mtu: u16,
    pub timeouts: TimeoutSecs,
    pub gc_interval_ms: u64,
    /// 受け取ったプレフィックスの状態ファイル
    pub prefix_state: PathBuf,
}

/// `key` の値を `T` として読む。
fn parse_key<T: FromStr>(key: &str, value: &str) -> anyhow::Result<T>
where
    T::Err: std::fmt::Display,
{
    value
        .parse()
        .map_err(|e| anyhow!("{key} = \"{value}\" を読めない: {e}"))
}

/// IF 名として使えるか（Linux の IFNAMSIZ）。文字は、英数字と `-_.@:` だけにする
/// （IF 名は、nftables の規則やコマンドの引数にそのまま入れるので、引用符などの記号を通さない）。
fn check_ifname(key: &str, name: &str) -> anyhow::Result<()> {
    if name.is_empty()
        || name.len() > 15
        || name == "."
        || name == ".."
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.@:".contains(c))
    {
        bail!(
            "{key} = \"{name}\" は IF 名として使えない（1〜15 文字。使える文字は、英数字と - _ . @ :）"
        );
    }
    Ok(())
}

/// `"192.168.1.1/24"` の形を、アドレスとプレフィックス長に分ける。
pub(crate) fn parse_host_cidr(key: &str, value: &str) -> anyhow::Result<(Ipv4Addr, u8)> {
    let bad = || anyhow!("{key} = \"{value}\" を読めない（例：192.168.1.1/24）");
    let (addr, len) = value.split_once('/').ok_or_else(bad)?;
    let addr: Ipv4Addr = addr.parse().map_err(|_| bad())?;
    let len: u8 = len.parse().map_err(|_| bad())?;
    if !(1..=30).contains(&len) {
        bail!("{key} = \"{value}\" のプレフィックス長は 1〜30 で指定する");
    }
    let host_mask = u32::MAX >> len;
    let host = u32::from(addr) & host_mask;
    if host == 0 || host == host_mask {
        bail!(
            "{key} = \"{value}\" は、ネットワークアドレスまたはブロードキャストアドレスになっている"
        );
    }
    Ok((addr, len))
}

impl Settings {
    /// 設定ファイル（あれば）と引数から設定を決め、値を検査する。
    pub fn resolve(file: Option<FileConfig>, args: &SettingsArgs) -> anyhow::Result<Self> {
        let has_file = file.is_some();
        let file = file.unwrap_or_default();
        let roles = file.roles.unwrap_or_default();
        let map = file.map.unwrap_or_default();
        let lan = file.lan.unwrap_or_default();
        let dp = file.datapath.unwrap_or_default();
        let to = file.timeouts.unwrap_or_default();

        // ---- IF（論理名 → 物理 IF 名） ----
        for (logical, physical) in &file.interfaces {
            check_ifname(&format!("[interfaces] {logical}"), physical)?;
        }
        for (i, (a, pa)) in file.interfaces.iter().enumerate() {
            if let Some((b, _)) = file.interfaces.iter().skip(i + 1).find(|(_, pb)| *pb == pa) {
                bail!("[interfaces] {a} と {b} が同じ物理 IF（{pa}）を指している");
            }
        }
        let physical = |key: &str, logical: &str| -> anyhow::Result<String> {
            file.interfaces
                .get(logical)
                .cloned()
                .ok_or_else(|| anyhow!("{key} の \"{logical}\" が [interfaces] に無い"))
        };
        let wan_logical = roles.wan.as_deref();
        let lan_logical: &[String] = roles.lan.as_deref().unwrap_or(&[]);
        if lan_logical.len() > 1 {
            bail!(
                "[roles] lan に 2 つ以上のポートがある（{}）。LAN 側のブリッジは未対応",
                lan_logical.join(", ")
            );
        }
        if let (Some(w), Some(l)) = (wan_logical, lan_logical.first())
            && w == l
        {
            bail!("[roles] wan と lan が同じポート（{w}）を指している");
        }
        let wan_iface = match (&args.wan_iface, wan_logical) {
            (Some(name), _) => name.clone(),
            (None, Some(logical)) => physical("[roles] wan", logical)?,
            (None, None) if has_file => {
                bail!("WAN 側の IF が無い（[roles] wan または --wan-iface）")
            }
            (None, None) => bail!("WAN 側の IF が無い（--wan-iface または --config）"),
        };
        let lan_iface = match (&args.lan_iface, lan_logical.first()) {
            (Some(name), _) => name.clone(),
            (None, Some(logical)) => physical("[roles] lan", logical)?,
            (None, None) if has_file => {
                bail!("LAN 側の IF が無い（[roles] lan または --lan-iface）")
            }
            (None, None) => bail!("LAN 側の IF が無い（--lan-iface または --config）"),
        };
        check_ifname("--wan-iface", &wan_iface)?;
        check_ifname("--lan-iface", &lan_iface)?;
        if wan_iface == lan_iface {
            bail!("WAN 側と LAN 側が同じ IF（{wan_iface}）になっている");
        }
        let mut mgmt_ifaces = Vec::new();
        for logical in roles.management.as_deref().unwrap_or(&[]) {
            // "lan" は LAN 側（[roles] lan のセグメント）を指す。IF 名ではない
            if logical == "lan" {
                continue;
            }
            let name = physical("[roles] management", logical)?;
            if name == wan_iface {
                bail!("[roles] management に WAN 側の IF（{logical}）は指定できない");
            }
            if name == lan_iface {
                bail!("[roles] management で LAN 側を指すときは \"lan\" と書く（{logical}）");
            }
            if !mgmt_ifaces.contains(&name) {
                mgmt_ifaces.push(name);
            }
        }

        // ---- MAP ルール ----
        fn required<T>(
            cli: Option<T>,
            file: Option<T>,
            key: &str,
            flag: &str,
        ) -> anyhow::Result<T> {
            cli.or(file)
                .ok_or_else(|| anyhow!("{key} が無い（設定ファイルの [map] {key} または {flag}）"))
        }
        let from_file = |key: &str, v: &Option<String>| -> anyhow::Result<Option<_>> {
            v.as_deref()
                .map(|s| parse_key(&format!("[map] {key}"), s))
                .transpose()
        };
        let rule_ipv6: Ipv6Prefix = required(
            args.rule_ipv6,
            from_file("rule_ipv6", &map.rule_ipv6)?,
            "rule_ipv6",
            "--rule-ipv6",
        )?;
        let rule_ipv4: Ipv4Prefix = required(
            args.rule_ipv4,
            map.rule_ipv4
                .as_deref()
                .map(|s| parse_key("[map] rule_ipv4", s))
                .transpose()?,
            "rule_ipv4",
            "--rule-ipv4",
        )?;
        let ea_bits = required(args.ea_bits, map.ea_bits, "ea_bits", "--ea-bits")?;
        let psid_offset = required(
            args.psid_offset,
            map.psid_offset,
            "psid_offset",
            "--psid-offset",
        )?;
        let br_address: Ipv6Addr = required(
            args.br_address,
            map.br_address
                .as_deref()
                .map(|s| parse_key("[map] br_address", s))
                .transpose()?,
            "br_address",
            "--br-address",
        )?;
        let ce_address_format: CeAddressFormat =
            match (args.ce_address_format, &map.ce_address_format) {
                (Some(f), _) => f,
                (None, Some(s)) => parse_key("[map] ce_address_format", s)?,
                (None, None) => CeAddressFormat::Draft03,
            };
        let prefix: Option<Ipv6Prefix> = match (args.prefix, &map.prefix) {
            (Some(p), _) => Some(p),
            (None, Some(s)) => Some(parse_key("[map] prefix", s)?),
            (None, None) => None,
        };
        let rule = MapRule {
            ipv6_prefix: rule_ipv6,
            ipv4_prefix: rule_ipv4,
            ea_bits,
            psid_offset,
            explicit_psid: None,
            br_address,
            ce_address_format,
        };
        rule.validate().context("MAP ルールが正しくない")?;

        // ---- LAN ----
        let lan_address = lan
            .address
            .as_deref()
            .map(|s| parse_host_cidr("[lan] address", s))
            .transpose()?;
        // ---- LAN 側のネイティブ IPv6 ----
        let lan6 = file.lan_ipv6.unwrap_or_default();
        let lan6_ra = lan6.ra.unwrap_or(false);
        let lan_ipv6_subnet = if lan6.enabled.unwrap_or(false) {
            let id = lan6.subnet_id.unwrap_or(DEFAULT_LAN_IPV6_SUBNET);
            if id == 0 {
                bail!(
                    "[lan_ipv6] subnet_id = 0 は未対応（CE アドレスと同じ /64 を LAN 側に使う構成。現在は 1 以上を指定する）"
                );
            }
            Some(id)
        } else {
            None
        };
        // ---- データ転送 ----
        let datapath = match dp.mode.as_deref() {
            None | Some("xdp") => Datapath::Xdp,
            Some("fallback") => Datapath::Fallback,
            Some(other) => bail!("[datapath] mode = \"{other}\" は使えない（xdp | fallback）"),
        };
        // ---- セグメント、静的経路、セグメント間の許可 ----
        let segments = crate::segments::Segments::resolve(
            file.segments,
            file.routes,
            file.forward_rules,
            &crate::segments::Context {
                wan_iface: &wan_iface,
                lan_iface: &lan_iface,
                mgmt_ifaces: &mgmt_ifaces,
                lan_address,
                xdp: datapath == Datapath::Xdp,
            },
            |logical| file.interfaces.get(logical).cloned(),
            check_ifname,
        )?;
        // ---- 予備の回線 ----
        let backup = match file.backup {
            Some(fb) if fb.enabled => {
                let iface = fb
                    .iface
                    .as_ref()
                    .map(|n| file.interfaces.get(n).cloned().unwrap_or_else(|| n.clone()));
                if let Some(name) = &iface {
                    check_ifname("[backup] iface", name)?;
                    if *name == wan_iface
                        || *name == lan_iface
                        || mgmt_ifaces.contains(name)
                        || segments.segments.iter().any(|g| g.iface == *name)
                    {
                        bail!("[backup] iface = \"{name}\" は、ほかの役割の IF と重なっている");
                    }
                }
                if datapath != Datapath::Xdp {
                    bail!(
                        "[backup] は、[datapath] mode = \"xdp\" のときだけ使える（監視と切り替えは mapex run が行う）"
                    );
                }
                crate::backup::Backup::resolve(fb, iface)?
            }
            _ => None,
        };
        // ---- ログの転送、SNMP ----
        let syslog = file
            .syslog
            .map(crate::mgmtsvc::Syslog::resolve)
            .transpose()?
            .flatten();
        let snmp = file
            .snmp
            .map(|f| crate::mgmtsvc::Snmp::resolve(f, lan_address))
            .transpose()?
            .flatten();
        // NAT せずに通常経路へ渡す宛先：家の LAN、セグメントのネットワーク、静的経路の宛先
        let local_prefixes = if !args.local_prefixes.is_empty() {
            args.local_prefixes.clone()
        } else {
            let mut v = Vec::new();
            if let Some((addr, len)) = lan_address {
                let network = Ipv4Addr::from(u32::from(addr) & !(u32::MAX >> len));
                v.push(Ipv4Prefix::new(network, len).context("[lan] address")?);
            }
            for p in segments.local_prefixes() {
                if !v.contains(&p) {
                    v.push(p);
                }
            }
            v
        };
        if local_prefixes.len() > MAX_LOCAL_PREFIXES {
            bail!(
                "NAT せずに通常経路へ渡す宛先（家の LAN、[[segments]]、[[routes]]、--local-prefix）は、合わせて {MAX_LOCAL_PREFIXES} 個まで（{} 個ある）",
                local_prefixes.len()
            );
        }
        let xdp_mode = match (args.mode, dp.xdp_mode.as_deref()) {
            (Some(m), _) => m,
            (None, None | Some("native")) => Mode::Native,
            (None, Some("skb")) => Mode::Skb,
            (None, Some(other)) => {
                bail!("[datapath] xdp_mode = \"{other}\" は使えない（native | skb）")
            }
        };
        let max_shared_conns = args
            .max_shared_conns
            .or(dp.max_shared_conns)
            .unwrap_or(DEFAULT_MAX_SHARED_CONNS);
        let wan_spread_cpus = args
            .wan_spread_cpus
            .clone()
            .or_else(|| dp.wan_spread_cpus.clone())
            .unwrap_or_default();
        if wan_spread_cpus.len() > mapex_common::nat::MAX_WAN_SPREAD_CPUS {
            bail!(
                "wan_spread_cpus（--wan-spread-cpus）は {} 個まで",
                mapex_common::nat::MAX_WAN_SPREAD_CPUS
            );
        }
        for (i, cpu) in wan_spread_cpus.iter().enumerate() {
            if wan_spread_cpus[..i].contains(cpu) {
                bail!("wan_spread_cpus（--wan-spread-cpus）に同じ CPU（{cpu}）が 2 回ある");
            }
        }
        let wan_spread_queue = args
            .wan_spread_queue
            .or(dp.wan_spread_queue)
            .unwrap_or(mapex_common::nat::DEFAULT_WAN_SPREAD_QUEUE);
        if !(1..=mapex_common::nat::MAX_WAN_SPREAD_QUEUE).contains(&wan_spread_queue) {
            bail!(
                "wan_spread_queue（--wan-spread-queue）は 1〜{}",
                mapex_common::nat::MAX_WAN_SPREAD_QUEUE
            );
        }
        if max_shared_conns == 0 {
            bail!("max_shared_conns（--max-shared-conns）は 1 以上");
        }
        let tunnel_mtu = args
            .tunnel_mtu
            .or(dp.tunnel_mtu)
            .unwrap_or(DEFAULT_TUNNEL_MTU);
        if tunnel_mtu < 576 {
            bail!("tunnel_mtu（--tunnel-mtu）は 576 以上");
        }
        let mss = args
            .mss
            .or(dp.mss)
            .unwrap_or(DEFAULT_MSS.min(tunnel_mtu - 40));
        if mss != 0 && (mss < 216 || mss > tunnel_mtu - 40) {
            bail!(
                "mss（--mss）は 0（書き換えない）または 216〜{}（tunnel_mtu - 40）",
                tunnel_mtu - 40
            );
        }
        let gc_interval_ms = args
            .gc_interval_ms
            .or(dp.gc_interval_ms)
            .unwrap_or(DEFAULT_GC_INTERVAL_MS);
        if gc_interval_ms == 0 {
            bail!("gc_interval_ms（--gc-interval-ms）は 1 以上");
        }

        // ---- タイムアウト ----
        let timeouts = TimeoutSecs {
            udp: args.udp_timeout.or(to.udp).unwrap_or(DEFAULT_UDP_TIMEOUT),
            icmp: args
                .icmp_timeout
                .or(to.icmp)
                .unwrap_or(DEFAULT_ICMP_TIMEOUT),
            tcp_established: args
                .tcp_established_timeout
                .or(to.tcp_established)
                .unwrap_or(DEFAULT_TCP_ESTABLISHED_TIMEOUT),
            tcp_transitory: args
                .tcp_transitory_timeout
                .or(to.tcp_transitory)
                .unwrap_or(DEFAULT_TCP_TRANSITORY_TIMEOUT),
            tcp_closed: args
                .tcp_closed_timeout
                .or(to.tcp_closed)
                .unwrap_or(DEFAULT_TCP_CLOSED_TIMEOUT),
        };
        for (key, secs) in [
            ("udp", timeouts.udp),
            ("icmp", timeouts.icmp),
            ("tcp_established", timeouts.tcp_established),
            ("tcp_transitory", timeouts.tcp_transitory),
            ("tcp_closed", timeouts.tcp_closed),
        ] {
            // 上限は、表の時刻の単位（u32）に収まる範囲
            if !(1..=86400 * 30).contains(&secs) {
                bail!("[timeouts] {key} = {secs} は使えない（1 秒〜30 日）");
            }
        }

        let mut lan_services = crate::lansvc::LanServices::resolve(
            file.dhcp,
            file.dns,
            file.ntp,
            file.services,
            lan_address,
            lan_ipv6_subnet.is_some(),
            lan6_ra,
        )?;
        lan_services.set_segments(&segments.segments, &segments.routes, &lan_iface)?;

        // ポート開放の端末を置けるネットワーク：家の LAN と、XDP で転送するセグメント
        let mut pf_nets = Vec::new();
        if let Some((address, prefix_len)) = lan_address {
            pf_nets.push(crate::pf::LanNet {
                address,
                prefix_len,
                iface: lan_iface.clone(),
            });
        }
        for s in segments.segments.iter().filter(|s| s.xdp) {
            pf_nets.push(crate::pf::LanNet {
                address: s.address,
                prefix_len: s.prefix_len,
                iface: s.iface.clone(),
            });
        }
        let file_port_forwards = file.port_forwards;

        let mut settings = Settings {
            wan_iface,
            lan_iface,
            mgmt_ifaces,
            datapath,
            xdp_mode,
            rule,
            prefix,
            lan_address,
            lan_ipv6_subnet,
            lan_services,
            segments,
            port_forwards: Vec::new(),
            backup,
            syslog,
            snmp,
            local_prefixes,
            reserved_ports: args.reserved_ports.or(dp.reserved_ports),
            max_shared_conns,
            wan_spread_cpus,
            wan_spread_queue,
            mss,
            tunnel_mtu,
            timeouts,
            gc_interval_ms,
            prefix_state: args
                .prefix_state
                .clone()
                .or_else(|| map.prefix_state.clone())
                .unwrap_or_else(|| PathBuf::from(crate::prefix::DEFAULT_STATE)),
        };
        // 残すポートの数はルールだけで決まる。固定のプレフィックスがあれば、計算できることも確認する
        let xdp_slots = settings.xdp_slots()?;
        // ポート開放：外側ポートは、PSID に関係なく決まる分（範囲と、通常経路に残した分）をここで検査する
        let layout = match settings.datapath {
            Datapath::Xdp => Some((settings.port_shape()?, xdp_slots)),
            Datapath::Fallback => None,
        };
        settings.port_forwards = crate::pf::resolve(file_port_forwards, &pf_nets, layout)?;
        if let Some(prefix) = &settings.prefix {
            let params = settings.params_for(prefix)?;
            // 固定のプレフィックスでは、自分のポートセットかどうかも決まる
            if let Some(message) = settings
                .port_forward_errors(&params.ports)
                .into_iter()
                .next()
            {
                bail!("{message}");
            }
            // 固定のプレフィックスでは、LAN 側の /64 を割り当てられることも確認する
            settings
                .lan_ipv6_prefix(prefix)
                .map_err(|e| anyhow!("[lan_ipv6]: {e}"))?;
        }
        Ok(settings)
    }

    /// 引数（と、指定されていれば設定ファイル）から設定を決める。
    pub fn from_args(args: &SettingsArgs) -> anyhow::Result<Self> {
        let file = args.config.as_deref().map(FileConfig::load).transpose()?;
        Self::resolve(file, args)
    }

    /// 使うプレフィックス。固定の指定があればそれ、無ければ状態ファイルの有効なもの。
    pub fn effective_prefix(&self) -> anyhow::Result<Option<Ipv6Prefix>> {
        match self.prefix {
            Some(p) => Ok(Some(p)),
            None => crate::prefix::read_valid(&self.prefix_state),
        }
    }

    /// MAP-E のパラメータを計算する。プレフィックスが無ければエラー。
    #[cfg(test)]
    pub fn params(&self) -> anyhow::Result<MapParams> {
        let prefix = self.effective_prefix()?.ok_or_else(|| {
            anyhow!(
                "受け取ったプレフィックスが無い（設定ファイルの [map] prefix、--prefix、または状態ファイル {}）",
                self.prefix_state.display()
            )
        })?;
        self.params_for(&prefix)
    }

    /// LAN 側に割り当てる /64（ネイティブ IPv6 を提供しない設定なら None）。
    pub fn lan_ipv6_prefix(
        &self,
        prefix: &Ipv6Prefix,
    ) -> Result<Option<Ipv6Prefix>, mapex_core::MapError> {
        self.lan_ipv6_subnet
            .map(|id| mapex_core::lan_subnet(prefix, id))
            .transpose()
    }

    /// 指定したプレフィックスで MAP-E のパラメータを計算する。
    pub fn params_for(&self, prefix: &Ipv6Prefix) -> anyhow::Result<MapParams> {
        mapex_core::compute(&self.rule, prefix).context("MAP-E のパラメータを計算できない")
    }

    /// ポートセットの形（PSID は 0）。ルールだけで決まる。
    pub fn port_shape(&self) -> anyhow::Result<PortSet> {
        let psid_len = self.rule.psid_len().context("MAP ルールが正しくない")?;
        PortSet::new(self.rule.psid_offset, psid_len, 0)
            .map_err(|e| anyhow!("MAP ルールのポートセットが正しくない: {e}"))
    }

    /// ポートの総数と、1 ブロックのポート数。ルールだけで決まる（PSID の値には関係しない）。
    pub fn port_layout(&self) -> anyhow::Result<(u32, u32)> {
        let ports = self.port_shape()?;
        Ok((ports.count(), ports.block_size()))
    }

    /// 有効なポート開放のうち、外側ポートが `ports`（自分のポートセット）の XDP が使う分に無いものの、誤りの文。
    /// 通常経路だけで転送する設定では空。
    pub fn port_forward_errors(&self, ports: &PortSet) -> Vec<String> {
        let Ok(slots) = self.xdp_slots() else {
            return Vec::new();
        };
        if self.datapath == Datapath::Fallback {
            return Vec::new();
        }
        self.port_forwards
            .iter()
            .enumerate()
            .filter(|(_, f)| f.enabled)
            .filter_map(|(i, f)| {
                crate::pf::slot_of(ports, slots, f.external_port, true)
                    .err()
                    .map(|e| {
                        format!(
                            "[[port_forwards]] の {} 番目 external_port = {} は使えない：{e}",
                            i + 1,
                            f.external_port
                        )
                    })
            })
            .collect()
    }

    /// XDP の NAT 表が使う slot の数を決める。通常経路だけで転送する場合は 0。
    pub fn xdp_slots(&self) -> anyhow::Result<u32> {
        let (count, block) = self.port_layout()?;
        if self.datapath == Datapath::Fallback {
            return Ok(0);
        }
        let reserved = self.reserved_ports.unwrap_or(block);
        if !reserved.is_multiple_of(block) {
            bail!(
                "reserved_ports（--reserved-ports）は 1 ブロックのポート数（{block}）の倍数で指定する"
            );
        }
        if reserved >= count {
            bail!(
                "reserved_ports（--reserved-ports）の {reserved} がポートの総数（{count}）以上で、XDP が使う分が残らない"
            );
        }
        Ok(count - reserved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 学習用の仮ルール（ドキュメント用アドレス）の設定ファイル。
    const STUDY: &str = r#"
[interfaces]
wan0 = "enp1s0f0"
lan0 = "enp1s0f1"
mgmt0 = "enp3s0"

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
ce_address_format = "draft03"
prefix = "2001:db8:42:a700::/56"

[lan]
address = "192.168.1.1/24"

[datapath]
mode = "xdp"
xdp_mode = "native"

[notify.syslog]
enabled = false
"#;

    fn resolve(text: &str, args: &SettingsArgs) -> anyhow::Result<Settings> {
        Settings::resolve(Some(FileConfig::parse(text)?), args)
    }

    fn err(text: &str) -> String {
        format!("{:#}", resolve(text, &SettingsArgs::default()).unwrap_err())
    }

    #[test]
    fn study_file_with_defaults() {
        let s = resolve(STUDY, &SettingsArgs::default()).unwrap();
        assert_eq!(
            (s.wan_iface.as_str(), s.lan_iface.as_str()),
            ("enp1s0f0", "enp1s0f1")
        );
        assert_eq!(s.mgmt_ifaces, ["enp3s0"]);
        assert_eq!((s.datapath, s.xdp_mode), (Datapath::Xdp, Mode::Native));
        assert_eq!(s.lan_address, Some((Ipv4Addr::new(192, 168, 1, 1), 24)));
        assert_eq!(s.local_prefixes, ["192.168.1.0/24".parse().unwrap()]);
        assert_eq!(
            (s.mss, s.tunnel_mtu, s.max_shared_conns),
            (1420, 1460, 4096)
        );
        assert_eq!(s.gc_interval_ms, 1000);
        assert_eq!(
            s.timeouts,
            TimeoutSecs {
                udp: 300,
                icmp: 60,
                tcp_established: 7440,
                tcp_transitory: 240,
                tcp_closed: 10
            }
        );
        let p = s.params().unwrap();
        assert_eq!(p.ipv4, Ipv4Addr::new(192, 0, 2, 66));
        assert_eq!(p.ports.psid(), 167);
        // 240 ポートのうち末尾の 1 ブロック（16 ポート）を通常経路に残す
        assert_eq!(s.xdp_slots().unwrap(), 224);
    }

    #[test]
    fn repository_example_is_readable() {
        // リポジトリの例（config/mapex.example.toml）が、このプログラムで読めること
        let text = include_str!("../../../config/mapex.example.toml");
        let s = resolve(text, &SettingsArgs::default()).unwrap();
        assert_eq!(s.rule.ce_address_format, CeAddressFormat::Draft03);
        assert_eq!(s.mgmt_ifaces.len(), 1);
    }

    #[test]
    fn cli_overrides_file() {
        let args = SettingsArgs {
            wan_iface: Some("wan0".into()),
            lan_iface: Some("lan0".into()),
            mode: Some(Mode::Skb),
            prefix: Some("2001:db8:42:a800::/56".parse().unwrap()),
            ce_address_format: Some(CeAddressFormat::Rfc7597),
            reserved_ports: Some(32),
            udp_timeout: Some(3),
            mss: Some(1400),
            local_prefixes: vec!["10.0.0.0/8".parse().unwrap()],
            ..Default::default()
        };
        let s = resolve(STUDY, &args).unwrap();
        assert_eq!(
            (s.wan_iface.as_str(), s.lan_iface.as_str()),
            ("wan0", "lan0")
        );
        assert_eq!(s.xdp_mode, Mode::Skb);
        assert_eq!(s.rule.ce_address_format, CeAddressFormat::Rfc7597);
        assert_eq!(s.timeouts.udp, 3);
        assert_eq!(s.timeouts.icmp, 60);
        assert_eq!(s.mss, 1400);
        assert_eq!(s.local_prefixes, ["10.0.0.0/8".parse().unwrap()]);
        let p = s.params().unwrap();
        assert_eq!(p.ports.psid(), 168);
        assert_eq!(s.xdp_slots().unwrap(), 208);
    }

    #[test]
    fn file_values_for_datapath_and_timeouts() {
        let text = STUDY.replace(
            "xdp_mode = \"native\"",
            "xdp_mode = \"skb\"\nreserved_ports = 32\nmax_shared_conns = 100\nwan_spread_cpus = [2, 3]\nmss = 1300\ntunnel_mtu = 1400\ngc_interval_ms = 500\n\n[timeouts]\nudp = 30\ntcp_closed = 5",
        );
        let s = resolve(&text, &SettingsArgs::default()).unwrap();
        assert_eq!(s.xdp_mode, Mode::Skb);
        assert_eq!((s.reserved_ports, s.max_shared_conns), (Some(32), 100));
        assert_eq!(s.wan_spread_cpus, [2, 3]);
        assert_eq!(s.wan_spread_queue, 2048);
        let args = SettingsArgs {
            wan_spread_queue: Some(64),
            ..Default::default()
        };
        assert_eq!(resolve(&text, &args).unwrap().wan_spread_queue, 64);
        // 引数が設定ファイルより優先。空の指定で無効にできる
        let args = SettingsArgs {
            wan_spread_cpus: Some(vec![]),
            ..Default::default()
        };
        assert!(resolve(&text, &args).unwrap().wan_spread_cpus.is_empty());
        let args = SettingsArgs {
            wan_spread_cpus: Some(vec![5]),
            ..Default::default()
        };
        assert_eq!(resolve(&text, &args).unwrap().wan_spread_cpus, [5]);
        assert!(
            resolve(STUDY, &SettingsArgs::default())
                .unwrap()
                .wan_spread_cpus
                .is_empty()
        );
        assert_eq!((s.mss, s.tunnel_mtu, s.gc_interval_ms), (1300, 1400, 500));
        assert_eq!(
            (s.timeouts.udp, s.timeouts.tcp_closed, s.timeouts.icmp),
            (30, 5, 60)
        );
    }

    #[test]
    fn without_file_all_from_cli() {
        let args = SettingsArgs {
            wan_iface: Some("wan0".into()),
            lan_iface: Some("lan0".into()),
            rule_ipv6: Some("2001:db8::/40".parse().unwrap()),
            rule_ipv4: Some("192.0.2.0/24".parse().unwrap()),
            ea_bits: Some(16),
            psid_offset: Some(4),
            br_address: Some("2001:db8:ffff::1".parse().unwrap()),
            prefix: Some("2001:db8:42:a700::/56".parse().unwrap()),
            ..Default::default()
        };
        let s = Settings::resolve(None, &args).unwrap();
        // 既定の CE アドレスの形式は draft03
        assert_eq!(s.rule.ce_address_format, CeAddressFormat::Draft03);
        assert!(s.mgmt_ifaces.is_empty() && s.local_prefixes.is_empty());
        let missing = SettingsArgs {
            br_address: None,
            ..args
        };
        let e = format!("{:#}", Settings::resolve(None, &missing).unwrap_err());
        assert!(
            e.contains("br_address") && e.contains("--br-address"),
            "{e}"
        );
    }

    #[test]
    fn fallback_mode_uses_no_xdp_slots() {
        let s = resolve(
            &STUDY.replace("mode = \"xdp\"", "mode = \"fallback\""),
            &SettingsArgs::default(),
        )
        .unwrap();
        assert_eq!(s.datapath, Datapath::Fallback);
        assert_eq!(s.xdp_slots().unwrap(), 0);
    }

    #[test]
    fn prefix_is_optional_in_file() {
        let s = resolve(
            &STUDY.replace("prefix = \"2001:db8:42:a700::/56\"", ""),
            &SettingsArgs::default(),
        )
        .unwrap();
        assert!(s.prefix.is_none());
        // 残すポートの数は、プレフィックスが無くても決まる
        assert_eq!(s.xdp_slots().unwrap(), 224);
        assert_eq!(s.prefix_state, PathBuf::from("/run/mapex/prefix"));
        let s = Settings {
            prefix_state: "/nonexistent/mapex-prefix".into(),
            ..s
        };
        assert!(format!("{:#}", s.params().unwrap_err()).contains("[map] prefix"));
    }

    #[test]
    fn errors_name_the_key() {
        let cases: &[(&str, &str, &str)] = &[
            (
                "ea_bits = 16",
                "ea_bits = 16\nunknown_key = 1",
                "unknown_key",
            ),
            (
                "rule_ipv6 = \"2001:db8::/40\"",
                "rule_ipv6 = \"2001:db8::\"",
                "[map] rule_ipv6",
            ),
            (
                "rule_ipv4 = \"192.0.2.0/24\"",
                "rule_ipv4 = \"192.0.2.0/33\"",
                "[map] rule_ipv4",
            ),
            (
                "br_address = \"2001:db8:ffff::1\"",
                "br_address = \"192.0.2.1\"",
                "[map] br_address",
            ),
            (
                "ce_address_format = \"draft03\"",
                "ce_address_format = \"draft04\"",
                "[map] ce_address_format",
            ),
            ("ea_bits = 16", "", "ea_bits が無い"),
            ("ea_bits = 16", "ea_bits = \"16\"", "ea_bits"),
            (
                "prefix = \"2001:db8:42:a700::/56\"",
                "prefix = \"2001:db9:42:a700::/56\"",
                "MAP-E のパラメータ",
            ),
            ("wan = \"wan0\"", "wan = \"wan9\"", "[roles] wan"),
            ("wan = \"wan0\"", "", "[roles] wan または --wan-iface"),
            ("wan = \"wan0\"", "wan = \"lan0\"", "同じポート"),
            (
                "lan = [\"lan0\"]",
                "lan = [\"lan0\", \"mgmt0\"]",
                "ブリッジは未対応",
            ),
            ("lan = [\"lan0\"]", "lan = []", "LAN 側の IF が無い"),
            (
                "management = [\"mgmt0\", \"lan\"]",
                "management = [\"wan0\"]",
                "WAN 側の IF",
            ),
            (
                "management = [\"mgmt0\", \"lan\"]",
                "management = [\"mgmt1\"]",
                "[roles] management",
            ),
            ("mgmt0 = \"enp3s0\"", "mgmt0 = \"enp1s0f0\"", "同じ物理 IF"),
            (
                "lan0 = \"enp1s0f1\"",
                "lan0 = \"this-name-is-too-long\"",
                "[interfaces] lan0",
            ),
            (
                "address = \"192.168.1.1/24\"",
                "address = \"192.168.1.0/24\"",
                "[lan] address",
            ),
            (
                "address = \"192.168.1.1/24\"",
                "address = \"192.168.1.1\"",
                "[lan] address",
            ),
            ("mode = \"xdp\"", "mode = \"dpdk\"", "[datapath] mode"),
            (
                "xdp_mode = \"native\"",
                "xdp_mode = \"offload\"",
                "[datapath] xdp_mode",
            ),
            (
                "xdp_mode = \"native\"",
                "reserved_ports = 8",
                "reserved_ports",
            ),
            (
                "xdp_mode = \"native\"",
                "reserved_ports = 240",
                "reserved_ports",
            ),
            (
                "xdp_mode = \"native\"",
                "max_shared_conns = 100\nwan_spread_cpus = [2, 2]",
                "同じ CPU",
            ),
            (
                "xdp_mode = \"native\"",
                "wan_spread_queue = 0",
                "wan_spread_queue",
            ),
            (
                "xdp_mode = \"native\"",
                "wan_spread_queue = 16385",
                "wan_spread_queue",
            ),
            (
                "xdp_mode = \"native\"",
                "max_shared_conns = 0",
                "max_shared_conns",
            ),
            ("xdp_mode = \"native\"", "mss = 1421", "mss"),
            ("xdp_mode = \"native\"", "tunnel_mtu = 500", "tunnel_mtu"),
            (
                "xdp_mode = \"native\"",
                "gc_interval_ms = 0",
                "gc_interval_ms",
            ),
            (
                "xdp_mode = \"native\"",
                "[timeouts]\nudp = 0",
                "[timeouts] udp",
            ),
        ];
        for (from, to, expected) in cases {
            assert!(STUDY.contains(from), "{from}");
            let e = err(&STUDY.replace(from, to));
            assert!(e.contains(expected), "{from} → {to}: {e}");
        }
    }

    #[test]
    fn ifname_characters() {
        for ok in [
            "enp1s0f0",
            "lan0",
            "eth0.100",
            "br-lan",
            "veth_a@if2",
            "eth0:1",
        ] {
            assert!(check_ifname("k", ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            "a b",
            "lan0\"",
            "a;b",
            "a{b",
            "a\nb",
            "ａ",
            "x234567890123456",
        ] {
            assert!(check_ifname("k", bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn port_forwards_are_checked_against_the_port_set() {
        // 学習用のルール：PSID 167。slot 2 のポートは 6770
        let pf = |ext: u16, ip: &str| {
            format!(
                "{STUDY}[[port_forwards]]\nname = \"web\"\nproto = \"tcp\"\nexternal_port = {ext}\ninternal_ip = \"{ip}\"\ninternal_port = 8080\n"
            )
        };
        let s = resolve(&pf(6770, "192.168.1.10"), &SettingsArgs::default()).unwrap();
        assert_eq!(s.port_forwards.len(), 1);
        let f = &s.port_forwards[0];
        assert_eq!(
            (
                f.name.as_deref(),
                f.external_port,
                f.internal_port,
                f.enabled
            ),
            (Some("web"), 6770, 8080, true)
        );
        assert_eq!(f.iface, "enp1s0f1");
        // 固定のプレフィックスでは、PSID の違うポートも誤りになる
        assert!(err(&pf(6786, "192.168.1.10")).contains("自分のポートセットに無い"));
        assert!(
            err(&pf(80, "192.168.1.10")).contains("[[port_forwards]] の 1 番目 external_port = 80")
        );
        assert!(err(&pf(15 * 4096 + 167 * 16, "192.168.1.10")).contains("通常経路に残した"));
        assert!(err(&pf(6770, "192.168.2.10")).contains("internal_ip"));
        // プレフィックスが固定でなければ、PSID の違うポートは通る（mapex run が、入れる時点で判定する）
        let no_prefix =
            pf(6786, "192.168.1.10").replace("prefix = \"2001:db8:42:a700::/56\"\n", "");
        let s = resolve(&no_prefix, &SettingsArgs::default()).unwrap();
        assert_eq!(s.port_forwards.len(), 1);
        let other = PortSet::new(4, 8, 167).unwrap();
        assert_eq!(s.port_forward_errors(&other).len(), 1);
        assert!(
            s.port_forward_errors(&PortSet::new(4, 8, 168).unwrap())
                .is_empty()
        );
        // 通常経路だけで転送する設定では、外側ポートを検査しない
        let fb = pf(80, "192.168.1.10").replace("mode = \"xdp\"", "mode = \"fallback\"");
        let s = resolve(&fb, &SettingsArgs::default()).unwrap();
        assert!(s.port_forward_errors(&other).is_empty());
        // 書かなければ空
        assert!(
            resolve(STUDY, &SettingsArgs::default())
                .unwrap()
                .port_forwards
                .is_empty()
        );
    }

    #[test]
    fn unknown_section_is_rejected_but_notify_is_ignored() {
        assert!(err(&format!("{STUDY}\n[typo]\nx = 1\n")).contains("typo"));
        resolve(
            &format!("{STUDY}\n[notify.snmp]\nenabled = true\nversion = \"v3\"\n"),
            &SettingsArgs::default(),
        )
        .unwrap();
        // 管理画面の設定は、内容を見ずに読み飛ばす（管理画面の側が検査する）
        resolve(
            &format!("{STUDY}\n[console]\nenabled = true\nanything = [1, 2]\n"),
            &SettingsArgs::default(),
        )
        .unwrap();
    }
}
