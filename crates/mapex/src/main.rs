//! mapex の制御プレーン（CLI／デーモン）。
//!
//! - `run`：MAP ルールからパラメータを計算して BPF マップに入れ、`lan_ingress` を LAN の IF、
//!   `wan_ingress` を WAN の IF に載せる。動いているあいだ NAT 表を片付ける
//! - `stats`：カウンターと NAT 表の使用数を表示する
//! - `dummy`：何もしない XDP プログラムを IF に載せる
//! - `prefix`：受け取ったプレフィックス（DHCPv6-PD）を、動いている mapex と通常経路に伝える
//! - `net`：通常経路（ip6tnl + nftables）とルーター自身宛ての通信の制限を設定する・元に戻す
//! - `port-forwards`：ポート開放（`[[port_forwards]]`）の状態を表示する
//! - `serve`：管理画面（mapex console）の API サーバー（`console/`）

mod backup;
mod cfgcmd;
mod config;
mod console;
mod events;
mod garp;
mod gc;
mod lansvc;
#[macro_use]
mod mgmtsvc;
mod net;
mod pf;
mod prefix;
mod segments;

use std::ffi::CString;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context as _, bail};
use aya::maps::{Array, CpuMap, HashMap, Map, MapData, MapError, PerCpuArray, ProgramArray};
use aya::programs::{Program, RawTracePoint, Xdp, XdpMode};
use clap::{Parser, Subcommand};
use mapex_common::nat::{
    Conn, DP_FLAG_ENABLED, DpConfig, FlowKey, Fwd2, LocalPrefix, MAX_LOCAL_PREFIXES, MODE_PINNED,
    NatEntry, NatKey, OWNER_FREE, PinStat, Proto, RevKey, Stat, time_units,
};
use mapex_core::{Ipv6Prefix, MapParams};

use crate::config::{Datapath, Mode, Settings, SettingsArgs};
use crate::gc::{Gc, NatMaps};

/// eBPF 側のマップ名（`crates/mapex-ebpf/src/main.rs` の static の名前）。
/// XDP を載せた後の gratuitous ARP：リンクが戻るのを待つ時間（ONU をつないだ ixgbe で約 9 秒かかった）と、送る間隔
const GARP_WINDOW: Duration = Duration::from_secs(30);
const GARP_INTERVAL: Duration = Duration::from_secs(1);
/// mapex が入れた `ip rule` が残っているかを確認する間隔。
const RULE_CHECK_INTERVAL: Duration = Duration::from_secs(10);
const CONFIG_MAP: &str = "CONFIG";
const STATS_MAP: &str = "STATS";
const NAT_FWD_MAP: &str = "NAT_FWD";
const NAT_CLAIM_MAP: &str = "NAT_CLAIM";
const NAT_MODE_MAP: &str = "NAT_MODE";
/// lan_ingress から移る先のプログラムの表と、その添字（eBPF 側の `TAIL_*` と同じ順）。
const LAN_TAIL_MAP: &str = "LAN_TAIL";
const LAN_TAIL_PROGRAMS: [&str; 3] = ["lan_alloc", "lan_share", "lan_retry"];
const NAT_FWD2_MAP: &str = "NAT_FWD2";
const NAT_REV2_MAP: &str = "NAT_REV2";
const PIN_STATS_MAP: &str = "PIN_STATS";
/// ポート開放を入れる・外すときに、処理の途中のパケットが終わるのを待つ時間。
const PIN_SETTLE: Duration = Duration::from_millis(50);
const WAN_CPUS_MAP: &str = "WAN_CPUS";
const WAN_SPREAD_MAP: &str = "WAN_SPREAD";
const WAN_CPUS_ID_MAP: &str = "WAN_CPUS_ID";
/// cpumap のキューで破棄された数を数えるプログラムと、付ける先の tracepoint。
const CPUMAP_ENQUEUE_PROGRAM: &str = "cpumap_enqueue";
const CPUMAP_ENQUEUE_TRACEPOINT: &str = "xdp_cpumap_enqueue";
/// 検証器が 1 つのプログラムで調べる命令数の上限（カーネルの BPF_COMPLEXITY_LIMIT_INSNS）。
const VERIFIER_INSN_LIMIT: u32 = 1_000_000;

const fn nat_map(proto: Proto) -> &'static str {
    match proto {
        Proto::Tcp => "NAT_TCP",
        Proto::Udp => "NAT_UDP",
        Proto::Icmp => "NAT_ICMP",
    }
}

#[derive(Debug, Parser)]
#[command(name = "mapex", about = "XDP で動く MAP-E ルーター")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// lan_ingress と wan_ingress を載せ、Ctrl-C まで NAT 表を片付けながら動く
    Run {
        #[command(flatten)]
        settings: SettingsArgs,
        /// `mapex net up` の状態ファイル。受け取ったプレフィックスが変わった・無くなったときに、
        /// 通常経路の設定（トンネル、NAT）を作り直すために使う。net up を実行していなければ何もしない
        #[arg(long, default_value = net::DEFAULT_STATE)]
        net_state: PathBuf,
    },
    /// カウンター（全 CPU の合計）と NAT 表の使用数を表示する
    Stats {
        /// カウンターを CPU ごとに表示する（0 でないものだけ。`名前 cpu<番号>=<値> ...`）
        #[arg(long)]
        per_cpu: bool,
    },
    /// ポート開放（設定の `[[port_forwards]]`）の状態を表示する：設定、受け取ったプレフィックス、
    /// 動いている `mapex run` の NAT 表を合わせた結果。何も変更しない
    PortForwards {
        #[command(flatten)]
        settings: SettingsArgs,
        /// JSON の 1 行で出力する
        #[arg(long)]
        json: bool,
    },
    /// すべてのプログラムをロードして（IF には載せない）、検証器が調べた命令数を表示する
    Verifier,
    /// 何もしない XDP プログラム（XDP_PASS）を IF に載せ、Ctrl-C まで待つ
    Dummy {
        /// 載せる先の IF 名
        #[arg(short, long)]
        iface: String,
        /// XDP の動作モード
        #[arg(short, long, value_enum, default_value_t = Mode::Native)]
        mode: Mode,
    },
    /// 通常経路（ip6tnl + nftables）と、ルーター自身宛ての通信の制限を設定する・元に戻す
    #[command(subcommand)]
    Net(NetCommand),
    /// 受け取ったプレフィックス（DHCPv6-PD）を状態ファイルに書き、通常経路の設定を作り直す。
    /// 動いている `mapex run` は、状態ファイルの変化を見て設定を更新する
    #[command(subcommand)]
    Prefix(PrefixCommand),
    /// 専用の unit で動かすサービスの設定ファイルを生成する：dnsmasq（LAN 側の DHCP・DNS の中継・RA）と
    /// snmpd（SNMP）。起動・停止は unit（mapex-dnsmasq・mapex-snmpd）が行う。
    /// 時刻（chrony）の設定の断片は `mapex net up` が置き、ホストの chrony.service が読む
    #[command(subcommand)]
    Svc(SvcCommand),
    /// 予備の回線（設定の `[backup]`）。DHCP で受け取った内容の記録と、状態の表示。
    /// 監視と切り替えは `mapex run` が行う
    #[command(subcommand)]
    Backup(BackupCommand),
    /// 管理画面（mapex console）の API サーバーを動かす。設定の `[console]` が有効なときだけ動く。
    /// `mapex serve passwd` で管理者パスワードを設定する
    Serve(console::ServeArgs),
    /// 設定ファイルの検査・比較・適用（管理画面と SSH から、同じ手順で使う）。
    /// 終了コード：0＝成功、1＝検査や適用の失敗、2＝使い方の誤り
    Config {
        #[command(flatten)]
        test: cfgcmd::TestArgs,
        #[command(subcommand)]
        cmd: ConfigCommand,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// 新しい設定ファイルを検査する（何も変更しない）
    Validate {
        /// 新しい設定ファイル
        #[arg(long)]
        file: PathBuf,
        /// 結果を JSON で出力する
        #[arg(long)]
        json: bool,
    },
    /// 現在の設定ファイルとの差分と、適用の影響を表示する（何も変更しない）
    Diff {
        /// 新しい設定ファイル
        #[arg(long)]
        file: PathBuf,
        /// 実行するコマンドとファイルの場所のキー（[services] など）が現在の設定と違えば、エラーにする（管理画面からの適用で使う）
        #[arg(long)]
        lock_paths: bool,
        #[command(flatten)]
        args: cfgcmd::CfgArgs,
    },
    /// 新しい設定を適用して、確認待ちに入る。時間のうちに confirm が無ければ、自動で元の設定に戻す
    Apply {
        /// 新しい設定ファイル
        #[arg(long)]
        file: PathBuf,
        /// 確認待ちの時間（秒）
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        /// 実行するコマンドとファイルの場所のキー（[services] など）が現在の設定と違えば、エラーにする（管理画面からの適用で使う）
        #[arg(long)]
        lock_paths: bool,
        #[command(flatten)]
        args: cfgcmd::CfgArgs,
    },
    /// 確認待ちの適用を確定する
    Confirm {
        #[command(flatten)]
        args: cfgcmd::CfgArgs,
    },
    /// 確認待ちの適用を取り消して、元の設定に戻す
    Rollback {
        /// 確認待ちのタイマーからの実行（確認待ちでなければ、何もしない）
        #[arg(long)]
        auto: bool,
        #[command(flatten)]
        args: cfgcmd::CfgArgs,
    },
    /// 状態（確認待ちかどうか、残りの時間、直近の結果）を表示する
    Status {
        #[command(flatten)]
        args: cfgcmd::CfgArgs,
    },
    /// 確認待ちのまま再起動された場合に、元の設定へ戻す（mapex-net の起動の前に実行する）
    Recover {
        #[command(flatten)]
        args: cfgcmd::CfgArgs,
    },
    /// 履歴（確定した適用の前の設定。新しいものが 1 番）の一覧
    History {
        #[command(flatten)]
        args: cfgcmd::CfgArgs,
    },
    /// 履歴の設定を適用する（apply と同じく、確認待ちに入る）
    RestoreFromHistory {
        /// 履歴の番号（1 が最も新しい）
        n: usize,
        /// 確認待ちの時間（秒）
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        /// 実行するコマンドとファイルの場所のキー（[services] など）が現在の設定と違えば、エラーにする（管理画面からの適用で使う）
        #[arg(long)]
        lock_paths: bool,
        #[command(flatten)]
        args: cfgcmd::CfgArgs,
    },
}

#[derive(Debug, Subcommand)]
enum BackupCommand {
    /// dhcpcd のフックから実行する。環境変数（reason、new_routers など）を読み、状態ファイルと、
    /// 予備の回線の経路表の既定の経路を更新する
    Hook {
        #[command(flatten)]
        settings: SettingsArgs,
        #[arg(long, default_value = net::DEFAULT_STATE)]
        net_state: PathBuf,
    },
    /// 現在の回線（主回線・予備の回線）と、DHCP で受け取った内容を表示する
    Show {
        #[command(flatten)]
        settings: SettingsArgs,
        #[arg(long, default_value = net::DEFAULT_STATE)]
        net_state: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
enum SvcCommand {
    /// 設定ファイルを生成して書く（unit の ExecStartPre から実行する）
    Gen {
        /// 対象のサービス
        #[arg(value_enum, default_value_t = lansvc::Which::All)]
        which: lansvc::Which,
        #[command(flatten)]
        settings: SettingsArgs,
    },
    /// 生成する内容を表示する（何も書かない）
    Plan {
        #[command(flatten)]
        settings: SettingsArgs,
    },
    /// サービスを動かす設定かどうかを、終了コードで返す（0：動かす、1：動かさない、255：設定の誤り。
    /// unit の ExecCondition 用）
    Needed {
        #[arg(value_enum)]
        which: lansvc::Which,
        #[command(flatten)]
        settings: SettingsArgs,
    },
}

#[derive(Debug, Subcommand)]
enum PrefixCommand {
    /// プレフィックスを設定する
    Set {
        /// 受け取ったプレフィックス（例：2001:db8:42:a700::/56）
        prefix: Ipv6Prefix,
        /// 有効期間（秒）。省略時は期限なし
        #[arg(long)]
        valid_secs: Option<u32>,
        /// DHCPv6 で受け取った DNS サーバーに当たる値（カンマ区切り。確認用）
        #[arg(long, value_delimiter = ',')]
        dns: Vec<std::net::Ipv6Addr>,
        #[command(flatten)]
        settings: SettingsArgs,
        /// `mapex net up` の状態ファイル
        #[arg(long, default_value = net::DEFAULT_STATE)]
        net_state: PathBuf,
    },
    /// プレフィックスを消す（通常経路のトンネルと NAT を外し、XDP の転送を止める）
    Clear {
        #[command(flatten)]
        settings: SettingsArgs,
        #[arg(long, default_value = net::DEFAULT_STATE)]
        net_state: PathBuf,
    },
    /// dhcpcd のフックから実行する。環境変数（reason、new_dhcp6_ia_pd1_prefix1 など）を読んで、
    /// 設定する・消す・何もしないを決める
    Hook {
        #[command(flatten)]
        settings: SettingsArgs,
        #[arg(long, default_value = net::DEFAULT_STATE)]
        net_state: PathBuf,
    },
    /// 状態ファイルの内容と、計算したパラメータを表示する
    Show {
        #[command(flatten)]
        settings: SettingsArgs,
    },
}

#[derive(Debug, Subcommand)]
enum NetCommand {
    /// 設定する。途中で失敗したら、そこまでの変更を元に戻す
    Up {
        #[command(flatten)]
        settings: SettingsArgs,
        /// 状態ファイル（元に戻すコマンドの記録）
        #[arg(long, default_value = net::DEFAULT_STATE)]
        state: PathBuf,
        /// 設定の IF が現れるのを待つ時間（秒）。起動の直後に、NIC の IF が作られる前に実行された場合のため
        #[arg(long, default_value_t = 30)]
        iface_wait: u64,
    },
    /// `net up` の変更を元に戻す
    Down {
        /// 状態ファイル
        #[arg(long, default_value = net::DEFAULT_STATE)]
        state: PathBuf,
    },
    /// `net up` が実行する内容を表示する（何も変更しない）
    Plan {
        #[command(flatten)]
        settings: SettingsArgs,
    },
}

fn xdp_mode_flags(mode: Mode) -> XdpMode {
    match mode {
        Mode::Native => XdpMode::Driver,
        Mode::Skb => XdpMode::Skb,
    }
}

/// mapex-core の計算結果からデータプレーンの設定を作る。
fn dp_config(
    params: &MapParams,
    xdp_slots: u32,
    wan_ifindex: u32,
    args: &Settings,
) -> anyhow::Result<DpConfig> {
    if args.local_prefixes.len() > MAX_LOCAL_PREFIXES {
        bail!("--local-prefix は {MAX_LOCAL_PREFIXES} 個まで");
    }
    let mut local = [LocalPrefix::UNUSED; MAX_LOCAL_PREFIXES];
    for (slot, prefix) in local.iter_mut().zip(&args.local_prefixes) {
        let mask = if prefix.is_empty() {
            0
        } else {
            u32::MAX << (32 - u32::from(prefix.len()))
        };
        *slot = LocalPrefix {
            addr: prefix.addr().octets(),
            mask: mask.to_be_bytes(),
        };
    }
    Ok(DpConfig {
        br_addr: params.br_address.octets(),
        ce_addr: params.ce_address.octets(),
        ipv4: params.ipv4.octets(),
        ports: params.ports,
        xdp_slots,
        wan_ifindex,
        mss: args.mss,
        tunnel_mtu: args.tunnel_mtu,
        flags: DP_FLAG_ENABLED,
        pad: 0,
        local,
    })
}

fn ifindex(name: &str) -> anyhow::Result<u32> {
    let c = CString::new(name).context("IF 名に NUL が含まれている")?;
    // SAFETY: c は NUL で終わる文字列
    match unsafe { libc::if_nametoindex(c.as_ptr()) } {
        0 => bail!("IF {name} が見つからない"),
        index => Ok(index),
    }
}

/// 表の時刻の単位での現在時刻。XDP 側の bpf_ktime_get_ns() と同じ CLOCK_MONOTONIC を読む。
fn now_units() -> u32 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: ts は有効な timespec
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    time_units(ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64)
}

fn ebpf_loader_bytes() -> &'static [u8] {
    // eBPF のオブジェクトはビルド時にバイナリへ埋め込む
    aya::include_bytes_aligned!(concat!(env!("OUT_DIR"), "/mapex"))
}

fn raise_memlock() {
    // 古いカーネル向けに memlock の上限を外す（https://lwn.net/Articles/837122/）
    let rlim = libc::rlimit {
        rlim_cur: libc::RLIM_INFINITY,
        rlim_max: libc::RLIM_INFINITY,
    };
    unsafe { libc::setrlimit(libc::RLIMIT_MEMLOCK, &rlim) };
}

fn load<'a>(ebpf: &'a mut aya::Ebpf, name: &str) -> anyhow::Result<&'a mut Xdp> {
    let program: &mut Xdp = ebpf
        .program_mut(name)
        .with_context(|| format!("XDP プログラム {name} が見つからない"))?
        .try_into()?;
    // 同じプログラムを複数の IF に載せる場合（lan_ingress）は、ロードは最初の 1 回だけ
    if program.fd().is_err() {
        program
            .load()
            .with_context(|| format!("{name} をロードできない（検証器の出力を確認する）"))?;
    }
    Ok(program)
}

fn attach(ebpf: &mut aya::Ebpf, name: &str, iface: &str, mode: Mode) -> anyhow::Result<()> {
    let program = load(ebpf, name)?;
    program
        .attach(iface, xdp_mode_flags(mode))
        .with_context(|| format!("{iface} に {name}（{mode:?}）を載せられない"))?;
    Ok(())
}

/// Ctrl-C または SIGTERM まで待つ。
async fn wait_for_signal() -> anyhow::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate())?;
    tokio::select! {
        r = tokio::signal::ctrl_c() => r?,
        _ = term.recv() => {}
    }
    Ok(())
}

/// BPF マップ上の NAT 表。
struct BpfNat {
    rev: [(Proto, Array<MapData, NatEntry>); 3],
    fwd: HashMap<MapData, NatKey, u32>,
    claim: HashMap<MapData, u32, u8>,
    mode: HashMap<MapData, u32, u16>,
    fwd2: HashMap<MapData, FlowKey, Fwd2>,
    rev2: HashMap<MapData, RevKey, Conn>,
    pin_stats: PerCpuArray<MapData, PinStat>,
    slots: u32,
}

/// bpf_map_update_elem のフラグ：キーが無いときだけ追加する。
const BPF_NOEXIST: u64 = 1;

/// `NAT_CLAIM`・`NAT_MODE` のキー。
const fn slot_key(proto: Proto, slot: u32) -> u32 {
    ((proto as u32) << 16) | slot
}

/// ハッシュ表の全要素を読む。読んでいる途中で XDP が消した要素は飛ばす。
fn all<K: aya::Pod, V: aya::Pod>(map: &HashMap<MapData, K, V>) -> anyhow::Result<Vec<(K, V)>> {
    let mut out = Vec::new();
    for item in map.iter() {
        match item {
            Ok(kv) => out.push(kv),
            Err(e) => not_found_ok(Err(e))?,
        }
    }
    Ok(out)
}

impl BpfNat {
    fn take(ebpf: &mut aya::Ebpf, slots: u32) -> anyhow::Result<Self> {
        let mut take = |name: &str| {
            ebpf.take_map(name)
                .with_context(|| format!("マップ {name} が見つからない"))
        };
        let mut rev = |proto: Proto| -> anyhow::Result<_> {
            Ok((proto, Array::try_from(take(nat_map(proto))?)?))
        };
        let rev = [rev(Proto::Tcp)?, rev(Proto::Udp)?, rev(Proto::Icmp)?];
        Ok(Self {
            rev,
            fwd: HashMap::try_from(take(NAT_FWD_MAP)?)?,
            claim: HashMap::try_from(take(NAT_CLAIM_MAP)?)?,
            mode: HashMap::try_from(take(NAT_MODE_MAP)?)?,
            fwd2: HashMap::try_from(take(NAT_FWD2_MAP)?)?,
            rev2: HashMap::try_from(take(NAT_REV2_MAP)?)?,
            pin_stats: PerCpuArray::try_from(take(PIN_STATS_MAP)?)?,
            slots,
        })
    }

    /// NAT 表をすべて空にする（プレフィックスが変わったとき）。
    fn clear_all(&mut self) -> anyhow::Result<()> {
        for (_, table) in &mut self.rev {
            for slot in 0..self.slots {
                table.set(slot, NatEntry::FREE, 0)?;
            }
        }
        fn clear<K: aya::Pod, V: aya::Pod>(map: &mut HashMap<MapData, K, V>) -> anyhow::Result<()> {
            let keys: Vec<K> = map.keys().collect::<Result<_, _>>()?;
            for key in keys {
                not_found_ok(map.remove(&key))?;
            }
            Ok(())
        }
        clear(&mut self.fwd)?;
        clear(&mut self.claim)?;
        clear(&mut self.mode)?;
        clear(&mut self.fwd2)?;
        clear(&mut self.rev2)?;
        Ok(())
    }

    fn table(&self, proto: Proto) -> &Array<MapData, NatEntry> {
        match self.rev.iter().find(|(p, _)| *p == proto) {
            Some((_, table)) => table,
            None => unreachable!("rev は 3 つのプロトコルをすべて持つ"),
        }
    }
}

/// キーが無いエラーを「無い」として扱う。
fn not_found_ok(r: Result<(), MapError>) -> anyhow::Result<()> {
    match r {
        Ok(()) | Err(MapError::KeyNotFound) => Ok(()),
        Err(MapError::SyscallError(e)) if e.io_error.raw_os_error() == Some(libc::ENOENT) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

impl NatMaps for BpfNat {
    fn slots(&self) -> u32 {
        self.slots
    }

    fn entry(&self, proto: Proto, slot: u32) -> anyhow::Result<NatEntry> {
        Ok(self.table(proto).get(&slot, 0)?)
    }

    fn set_entry(&mut self, proto: Proto, slot: u32, entry: NatEntry) -> anyhow::Result<()> {
        for (p, table) in &mut self.rev {
            if *p == proto {
                table.set(slot, entry, 0)?;
            }
        }
        Ok(())
    }

    fn mode_set(&mut self, proto: Proto, slot: u32, mode: u16) -> anyhow::Result<()> {
        Ok(self.mode.insert(slot_key(proto, slot), mode, 0)?)
    }

    fn mode_remove(&mut self, proto: Proto, slot: u32) -> anyhow::Result<()> {
        not_found_ok(self.mode.remove(&slot_key(proto, slot)))
    }

    fn claim_remove(&mut self, proto: Proto, slot: u32) -> anyhow::Result<()> {
        not_found_ok(self.claim.remove(&slot_key(proto, slot)))
    }

    fn claim_try(&mut self, proto: Proto, slot: u32) -> anyhow::Result<bool> {
        match self.claim.insert(slot_key(proto, slot), 1, BPF_NOEXIST) {
            Ok(()) => Ok(true),
            Err(MapError::SyscallError(e)) if e.io_error.raw_os_error() == Some(libc::EEXIST) => {
                Ok(false)
            }
            Err(e) => Err(e.into()),
        }
    }

    fn fwd_get(&self, key: &NatKey) -> anyhow::Result<Option<u32>> {
        match self.fwd.get(key, 0) {
            Ok(slot) => Ok(Some(slot)),
            Err(e) => not_found_ok(Err(e)).map(|()| None),
        }
    }

    fn fwd_set(&mut self, key: &NatKey, slot: u32) -> anyhow::Result<()> {
        Ok(self.fwd.insert(key, slot, 0)?)
    }

    fn pin_reset(&mut self, pin: u16) -> anyhow::Result<()> {
        let cpus = aya::util::nr_cpus().map_err(|(_, e)| e)?;
        let zeros = aya::maps::PerCpuValues::try_from(vec![PinStat::default(); cpus])?;
        Ok(self.pin_stats.set(u32::from(pin), zeros, 0)?)
    }

    fn fwd_remove(&mut self, key: &NatKey) -> anyhow::Result<()> {
        not_found_ok(self.fwd.remove(key))
    }

    fn fwd2_all(&self) -> anyhow::Result<Vec<(FlowKey, Fwd2)>> {
        all(&self.fwd2)
    }

    fn fwd2_remove(&mut self, key: &FlowKey) -> anyhow::Result<()> {
        not_found_ok(self.fwd2.remove(key))
    }

    fn rev2_all(&self) -> anyhow::Result<Vec<(RevKey, Conn)>> {
        all(&self.rev2)
    }

    fn rev2_remove(&mut self, key: &RevKey) -> anyhow::Result<()> {
        not_found_ok(self.rev2.remove(key))
    }
}

/// 通知するイベントの判定に使うカウンター（全 CPU の合計）。
fn read_event_counters(stats: &PerCpuArray<MapData, u64>) -> anyhow::Result<events::Counters> {
    let sum =
        |stat: Stat| -> anyhow::Result<u64> { Ok(stats.get(&(stat as u32), 0)?.iter().sum()) };
    Ok(events::Counters {
        new_shared: [
            sum(Stat::LanNewSharedTcp)?,
            sum(Stat::LanNewSharedUdp)?,
            sum(Stat::LanNewSharedIcmp)?,
        ],
        drop_full: [
            sum(Stat::LanDropFullTcp)?,
            sum(Stat::LanDropFullUdp)?,
            sum(Stat::LanDropFullIcmp)?,
        ],
        drop_race: sum(Stat::LanDropRace)?,
    })
}

/// ポート開放の同期の結果を記録する。notice・warning の行には値を書かず、値は続く info の行に出す。
fn log_pins(report: &pf::SyncReport, failed: &mut Vec<String>) {
    if report.changed() {
        notice!(
            "ポート開放を更新した（入れた {} 件、外した {} 件）",
            report.added.len(),
            report.removed.len()
        );
        for f in &report.added {
            println!("  入れた: {f}");
        }
        for f in &report.removed {
            println!("  外した: {f}");
        }
        if report.evicted > 0 {
            println!(
                "  開放する外側ポートを使っていた通信を切った（{} ポート）",
                report.evicted
            );
        }
    }
    if let Some(skipped) = &report.skipped
        && !skipped.is_empty()
    {
        warning!(
            "警告：ポート開放 {} 件は、外側ポートが自分のポートセット（XDP が使う分）に無いので入れていない（詳細は次の行）",
            skipped.len()
        );
        for f in skipped {
            eprintln!("  {f}");
        }
    }
    // 同じ失敗が続くあいだは、1 回だけ記録する
    if report.failed != *failed {
        if !report.failed.is_empty() {
            warning!(
                "警告：ポート開放 {} 件を入れられない（次の周期にやり直す。詳細は次の行）",
                report.failed.len()
            );
            for f in &report.failed {
                eprintln!("  {f}");
            }
            if let Some(e) = &report.error {
                eprintln!("  {e}");
            }
        }
        failed.clone_from(&report.failed);
    } else if report.failed.is_empty()
        && let Some(e) = &report.error
    {
        // 入れられなかった開放は無いが、後始末（外した開放の slot を空きに戻す）が残っている
        eprintln!("ポート開放の後始末をやり直す: {e}");
    }
}

async fn run(raw_args: SettingsArgs, net_state: PathBuf) -> anyhow::Result<()> {
    let args = Settings::from_args(&raw_args)?;
    if args.datapath == Datapath::Fallback {
        bail!("[datapath] mode が fallback（通常経路だけで転送する設定）なので、XDP は載せない");
    }
    let slots = args.xdp_slots()?;
    let wan_ifindex = ifindex(&args.wan_iface)?;
    ifindex(&args.lan_iface)?;
    for iface in args.segments.xdp_ifaces() {
        ifindex(iface)?;
        if net::lro_is_on(iface) {
            warning!(
                "警告：{iface} の LRO が on。XDP を載せられない（ethtool -K {iface} lro off）"
            );
        }
    }
    let timeouts = args.timeouts.to_timeouts();
    // NIC の設定の確認（変更はしない。設定するのは mapex net up）
    for warning in net::nic_warnings(&args.wan_iface, &args.lan_iface) {
        warning!("警告：{warning}");
    }

    let nr_cpus = aya::util::nr_cpus().map_err(|(_, e)| e)? as u32;
    if let Some(cpu) = args.wan_spread_cpus.iter().find(|&&cpu| cpu >= nr_cpus) {
        bail!(
            "wan_spread_cpus（--wan-spread-cpus）の CPU {cpu} は無い（CPU は 0〜{}）",
            nr_cpus - 1
        );
    }

    raise_memlock();
    // NAT 表の大きさを、XDP が使う slot の数に合わせる。行き方向と確保の排他は 3 プロトコル分
    let mut ebpf = aya::EbpfLoader::new()
        .map_max_entries(nat_map(Proto::Tcp), slots)
        .map_max_entries(nat_map(Proto::Udp), slots)
        .map_max_entries(nat_map(Proto::Icmp), slots)
        .map_max_entries(NAT_FWD_MAP, slots * 3)
        .map_max_entries(NAT_CLAIM_MAP, slots * 3)
        .map_max_entries(NAT_MODE_MAP, slots * 3)
        .map_max_entries(NAT_FWD2_MAP, args.max_shared_conns)
        .map_max_entries(NAT_REV2_MAP, args.max_shared_conns)
        // cpumap の大きさは、カーネルが扱える CPU の数以下でなければ作れない
        .map_max_entries(WAN_CPUS_MAP, nr_cpus)
        .load(ebpf_loader_bytes())?;

    // 設定を入れてから載せる（設定が無いあいだ、どちらのプログラムもすべて PASS する）。
    // プレフィックスをまだ受け取っていない場合は、設定を入れずに載せる
    let mut config_map: Array<MapData, DpConfig> = Array::try_from(
        ebpf.take_map(CONFIG_MAP)
            .with_context(|| format!("マップ {CONFIG_MAP} が見つからない"))?,
    )?;
    // 予備の回線に切り替わっているあいだは、設定を入れても転送しない（すべて通常経路へ渡す）。
    // 切り替わった状態は net up の状態ファイルの隣に残るので、起動し直しても引き継ぐ
    let mut on_backup = args.backup.is_some() && net::backup_active(&net_state);
    let monitor = args
        .backup
        .as_ref()
        .map(|b| backup::Monitor::start(b, config::TUNNEL_IFACE, !on_backup));
    if let Some(b) = &args.backup {
        println!(
            "予備の回線 {}：{} を {} 秒ごとに監視（失敗 {} 回で切り替え、成功 {} 回で切り戻し）。現在は{}",
            b.iface,
            b.target,
            b.interval.as_secs(),
            b.fail_count,
            b.recover_count,
            if on_backup {
                "予備の回線"
            } else {
                "主回線"
            },
        );
    }
    let mut backup_warned = false;
    let mut current: Option<(Ipv6Prefix, DpConfig)> = None;
    if let Some(prefix) = args.effective_prefix()? {
        let params = args.params_for(&prefix)?;
        let config = dp_config(&params, slots, wan_ifindex, &args)?;
        config_map.set(0, line_config(config, on_backup), 0)?;
        current = Some((prefix, config));
        print_params("設定", &params, slots);
    } else {
        println!(
            "プレフィックスをまだ受け取っていない（{} を待つ）。それまでは、すべて通常経路へ渡す",
            args.prefix_state.display()
        );
    }
    // lan_ingress から移る先のプログラムをロードして、表に入れる。
    // 表は、このプロセスが持っているあいだだけ有効（閉じるとカーネルが中身を消す）
    let mut tail: ProgramArray<MapData> = ProgramArray::try_from(
        ebpf.take_map(LAN_TAIL_MAP)
            .with_context(|| format!("マップ {LAN_TAIL_MAP} が見つからない"))?,
    )?;
    for (index, name) in LAN_TAIL_PROGRAMS.iter().enumerate() {
        let fd = load(&mut ebpf, name)?.fd()?.try_clone()?;
        tail.set(index as u32, &fd, 0)?;
    }
    // 戻り方向を先に載せる（行き方向だけが XDP になると、戻りが通常経路で NAT 表に当たらない）
    // WAN の受信の振り分け（指定したときだけ）：WAN の IF には wan_spread を載せ、デカプセル化と NAT の
    // 戻しは、cpumap で渡した先の CPU で wan_cpu が行う。cpumap は、このプロセスが持っているあいだだけ有効
    let mut _wan_cpus = None;
    if args.wan_spread_cpus.is_empty() {
        attach(&mut ebpf, "wan_ingress", &args.wan_iface, args.xdp_mode)?;
    } else {
        let fd = load(&mut ebpf, "wan_cpu")?.fd()?.try_clone()?;
        let cpus_map = ebpf
            .take_map(WAN_CPUS_MAP)
            .with_context(|| format!("マップ {WAN_CPUS_MAP} が見つからない"))?;
        let cpus_id = match &cpus_map {
            Map::CpuMap(data) => data.info().map(|info| info.id()),
            _ => bail!("{WAN_CPUS_MAP} が cpumap でない"),
        };
        let mut cpus: CpuMap<MapData> = CpuMap::try_from(cpus_map)?;
        let mut spread: Array<_, u32> = ebpf
            .map_mut(WAN_SPREAD_MAP)
            .with_context(|| format!("マップ {WAN_SPREAD_MAP} が見つからない"))?
            .try_into()?;
        for (i, &cpu) in args.wan_spread_cpus.iter().enumerate() {
            cpus.set(cpu, args.wan_spread_queue, Some(&fd), 0)
                .with_context(|| format!("CPU {cpu} を振り分け先にできない"))?;
            spread.set(1 + i as u32, cpu, 0)?;
        }
        // 数は最後に書く（プログラムを載せる前なので順序は影響しないが、設定の途中の状態を作らない）
        spread.set(0, args.wan_spread_cpus.len() as u32, 0)?;
        // キューが満杯で破棄された数を数える（カーネルの tracepoint に付ける。付けられなくても転送は続ける）
        let counting = (|| -> anyhow::Result<()> {
            let id = cpus_id?;
            let mut ids: Array<_, u32> = ebpf
                .map_mut(WAN_CPUS_ID_MAP)
                .with_context(|| format!("マップ {WAN_CPUS_ID_MAP} が見つからない"))?
                .try_into()?;
            ids.set(0, id, 0)?;
            let program: &mut RawTracePoint = ebpf
                .program_mut(CPUMAP_ENQUEUE_PROGRAM)
                .with_context(|| format!("プログラム {CPUMAP_ENQUEUE_PROGRAM} が見つからない"))?
                .try_into()?;
            program.load()?;
            program.attach(CPUMAP_ENQUEUE_TRACEPOINT)?;
            Ok(())
        })();
        if let Err(e) = &counting {
            eprintln!(
                "警告: cpumap のキューで破棄された数を数えられない（wan_spread_drop_queue は 0 のまま）: {e:#}"
            );
        }
        _wan_cpus = Some(cpus);
        // mapex stats がマップを探すのに使うので、wan_ingress もロードだけしておく
        load(&mut ebpf, "wan_ingress")?;
        attach(&mut ebpf, "wan_spread", &args.wan_iface, args.xdp_mode)?;
        println!(
            "WAN の受信を CPU {:?} へ振り分けます（cpumap、キューの長さ {}）",
            args.wan_spread_cpus, args.wan_spread_queue
        );
    }
    // lan_ingress は、家の LAN と、XDP で転送するセグメントの IF に載せる（NAT 表は共有）
    let lan_ifaces: Vec<&str> = std::iter::once(args.lan_iface.as_str())
        .chain(args.segments.xdp_ifaces())
        .collect();
    for iface in &lan_ifaces {
        attach(&mut ebpf, "lan_ingress", iface, args.xdp_mode)?;
    }
    let mut nat = BpfNat::take(&mut ebpf, slots)?;

    notice!(
        "lan_ingress を {}、wan_ingress を {} に載せました（{:?}）: xdp_slots={} mss={}",
        lan_ifaces.join("・"),
        args.wan_iface,
        args.xdp_mode,
        slots,
        args.mss,
    );

    // systemd（Type=notify）に、XDP を載せ終えたことを伝える。これより後に起動する unit
    // （DHCPv6 のクライアント）が、XDP を載せるときのリンク断に当たらないようにする
    // XDP を載せると、NIC によってはリンクが数秒落ちる。リンクが戻った後に、LAN 側の IF のアドレスの
    // gratuitous ARP を送る（net up が送った分は、リンクが上がっていなければ届いていない）
    for iface in &lan_ifaces {
        let iface = iface.to_string();
        std::thread::spawn(move || {
            let result = garp::announce(&iface, GARP_WINDOW, GARP_INTERVAL);
            println!("{}", garp::describe(&iface, &result));
        });
    }
    // SIGHUP（設定の読み直し）は、起動の完了を伝える前に受けられるようにする
    // （登録の前に届くと、既定の動作でプロセスが終了する）
    let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    sd_notify_ready();

    let mut gc = Gc::default();
    // ポート開放。設定は、SIGHUP（systemctl reload）で読み直す
    let mut forwards = args.port_forwards.clone();
    let mut pins = pf::Pins::default();
    let mut pins_failed: Vec<String> = Vec::new();
    let mut refresh_failed = false;
    let mut rules_checked = std::time::Instant::now();
    let mut rules_failed = false;
    // 通知するイベント（使い回しの開始、割り当てできずに破棄、リンクダウン・復旧）の判定
    let stats: PerCpuArray<MapData, u64> = PerCpuArray::try_from(
        ebpf.take_map(STATS_MAP)
            .with_context(|| format!("マップ {STATS_MAP} が見つからない"))?,
    )?;
    let watch_ifaces = [args.wan_iface.clone(), args.lan_iface.clone()];
    let mut watch = events::Watch::new(
        std::time::Instant::now(),
        vec![
            events::Link {
                role: "WAN",
                iface: args.wan_iface.clone(),
                down_level: mgmtsvc::Level::Crit,
            },
            events::Link {
                role: "LAN",
                iface: args.lan_iface.clone(),
                down_level: mgmtsvc::Level::Warning,
            },
        ],
    );
    let mut interval = tokio::time::interval(Duration::from_millis(args.gc_interval_ms));
    let signal = wait_for_signal();
    tokio::pin!(signal);
    loop {
        tokio::select! {
            r = &mut signal => break r,
            _ = hup.recv() => {
                // 読み直すのはポート開放だけ。ほかの設定は、起動し直すまで変えない
                match Settings::from_args(&raw_args) {
                    Ok(new) => {
                        forwards = new.port_forwards;
                        notice!(
                            "設定を読み直した（ポート開放：有効 {} 件。ほかの設定の変更は、起動し直すまで反映しない）",
                            forwards.iter().filter(|f| f.enabled).count()
                        );
                        interval.reset_immediately();
                    }
                    Err(e) => warn_detail("設定を読み直せない（現在のポート開放のまま続ける）", &e),
                }
            }
            _ = interval.tick() => {
                // プレフィックスを固定で指定していない場合は、状態ファイルの変化を見る
                if args.prefix.is_none() {
                    let wanted = match args.effective_prefix() {
                        Ok(p) => p,
                        Err(e) => {
                            warn_detail("プレフィックスの状態を読めない（現在の設定のまま続ける）", &e);
                            current.map(|(p, _)| p)
                        }
                    };
                    if wanted != current.map(|(p, _)| p) {
                        // 止める → NAT 表を消す → 新しい設定を入れる。共有 IPv4 アドレスと PSID が
                        // 変わるので、通信は引き継げない。XDP は載せたままにする
                        let what = if current.is_some() {
                            "プレフィックスが変わったので設定を更新"
                        } else {
                            "プレフィックスを受け取ったので設定を更新"
                        };
                        if let Some((_, mut old)) = current.take() {
                            old.flags &= !DP_FLAG_ENABLED;
                            config_map.set(0, old, 0)?;
                            // 処理の途中のパケットが NAT 表に書き終わるのを待つ
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                        nat.clear_all().context("NAT 表を消せない")?;
                        gc = Gc::default();
                        pins.reset();
                        watch.nat_cleared();
                        // 通常経路も合わせる（mapex prefix が先に作り直していれば、何もしない）。
                        // DHCPv6 のクライアントが止まったまま期限が切れた場合は、ここでトンネルと NAT を外す
                        if let Err(e) = net::refresh_map(&args, &net_state, wanted.as_ref()) {
                            warn_detail("通常経路の設定を作り直せない", &e);
                        }
                        match wanted {
                            Some(prefix) => match args.params_for(&prefix).and_then(|params| {
                                Ok((dp_config(&params, slots, wan_ifindex, &args)?, params))
                            }) {
                                Ok((config, params)) => {
                                    config_map.set(0, line_config(config, on_backup), 0)?;
                                    current = Some((prefix, config));
                                    // notice の行には値を書かない。計算した値は、続く info の行に出す
                                    notice!("{what}");
                                    print_params(what, &params, slots);
                                }
                                // ルールに合わないプレフィックスでは転送しない（次の変化を待つ）
                                Err(e) => warn_detail(
                                    "受け取ったプレフィックスを使えない",
                                    format_args!("{prefix}: {e:#}"),
                                ),
                            },
                            None => notice!("プレフィックスが無くなった（期限切れ、または消去）。XDP の転送を止め、すべて通常経路へ渡す"),
                        }
                    }
                }
                // 予備の回線：監視の判定が変わったら、切り替える・切り戻す
                if let (Some(b), Some(m)) = (&args.backup, &monitor) {
                    let to_backup = !m.main_up();
                    if to_backup != on_backup {
                        let lease = backup::read(&b.state).unwrap_or(None);
                        if to_backup && lease.is_none() {
                            if !backup_warned {
                                warning!("警告：主回線の監視が失敗したが、予備の回線は既定の経路を受け取っていない（切り替えない）");
                                backup_warned = true;
                            }
                        } else {
                            if to_backup && let Some((_, config)) = &current {
                                // XDP の転送を止める（XDP は載せたまま）。外から見たアドレスが変わるので、通信は引き継げない
                                config_map.set(0, line_config(*config, true), 0)?;
                                tokio::time::sleep(Duration::from_millis(50)).await;
                                nat.clear_all().context("NAT 表を消せない")?;
                                gc = Gc::default();
                                pins.reset();
                                watch.nat_cleared();
                            }
                            match net::backup_switch(&args, &net_state, to_backup) {
                                Ok(true) => {}
                                Ok(false) => warning!("警告：mapex net up が実行されていないので、経路は切り替えていない"),
                                Err(e) => warn_detail("経路を切り替えられない", &e),
                            }
                            // 通常経路で転送していた通信に、前の回線の NAT が残らないようにする
                            if let Err(e) = backup::flush_conntrack_ipv4() {
                                warn_detail("conntrack を消せない", &e);
                            }
                            on_backup = to_backup;
                            backup_warned = false;
                            if let Err(e) = refresh_dns(&args, &net_state) {
                                warn_detail("DNS の上流を切り替えられない", &e);
                            }
                            if !to_backup && let Some((_, config)) = &current {
                                config_map.set(0, *config, 0)?;
                            }
                            notice!(
                                "{}",
                                if to_backup {
                                    "主回線の監視が失敗した。予備の回線へ切り替えた（XDP の転送を止め、通常経路で転送する）"
                                } else {
                                    "主回線の監視が回復した。主回線へ切り戻した"
                                }
                            );
                        }
                    }
                }
                // 通常経路の ip rule：外から消されていたら入れ直す（systemd-networkd の再設定など）
                // 通知するイベント。カウンターを読めないときは、何も記録しない
                let event_now = std::time::Instant::now();
                let up: Vec<bool> = watch_ifaces.iter().map(|i| garp::carrier(i)).collect();
                let mut found = watch.links(event_now, &up);
                if let Ok(counters) = read_event_counters(&stats) {
                    found.extend(watch.counters(event_now, counters));
                }
                for e in found {
                    println!("{}{}", mgmtsvc::level_prefix(e.level), e.text);
                }
                if rules_checked.elapsed() >= RULE_CHECK_INTERVAL {
                    rules_checked = std::time::Instant::now();
                    match net::ensure_rules(&net_state) {
                        Ok(0) => rules_failed = false,
                        Ok(n) => {
                            rules_failed = false;
                            warning!("警告：mapex の ip rule が消えていたので、{n} 件を入れ直した（systemd-networkd の再設定で消えることがある。networkd の設定の断片を確認する）");
                        }
                        // 同じ失敗が続くあいだは、1 回だけ記録する
                        Err(e) if !rules_failed => {
                            rules_failed = true;
                            warn_detail("消えていた ip rule を入れ直せない", &e);
                        }
                        Err(_) => {}
                    }
                }
                if let Some((_, config)) = &current
                    && !on_backup
                {
                    // ポート開放：設定・ポートセットと、NAT 表の固定の割り当てを合わせる（変わっていなければ何もしない）
                    // 表の操作に失敗しても終了しない（終了すると XDP が外れて、リンクが落ちる）。
                    // 失敗した開放は、次の周期にやり直す
                    let report = pins
                        .sync(&mut nat, &mut pf::HostNeigh, &forwards, &config.ports, || {
                            std::thread::sleep(PIN_SETTLE)
                        });
                    log_pins(&report, &mut pins_failed);
                    // 開放する内側のポートが使っていた通常の slot は、片付けが空きにする
                    gc.adopt(&report.retired);
                    match pins.refresh(&mut nat, &mut pf::HostNeigh, std::time::Instant::now()) {
                        Ok(_) => refresh_failed = false,
                        // 同じ失敗が続くあいだは、1 回だけ記録する
                        Err(e) if !refresh_failed => {
                            refresh_failed = true;
                            warn_detail("ポート開放の端末の MAC アドレスを更新できない（次の周期にやり直す）", &e);
                        }
                        Err(_) => {}
                    }
                    gc.tick(&mut nat, now_units(), &timeouts).context("NAT 表の片付けに失敗した")?;
                }
            }
        }
    }
    // ここで ebpf が破棄され、両方の IF から XDP が外れる
}

/// 警告を記録する。warning の行には要約だけを書き、詳細（エラーの内容。失敗したコマンドの引数などに、
/// 契約者固有の値が入ることがある）は、続く info の行に書く。ログの転送（notice 以上）には、要約だけが出る。
fn warn_detail(summary: &str, detail: impl std::fmt::Display) {
    warning!("警告：{summary}（詳細は次の行）");
    eprintln!("  {detail:#}");
}

/// XDP に入れる設定。予備の回線に切り替わっているあいだは、転送を止める印にする。
fn line_config(mut config: DpConfig, on_backup: bool) -> DpConfig {
    if on_backup {
        config.flags &= !DP_FLAG_ENABLED;
    }
    config
}

/// DNS の中継の上流を、現在の回線に合わせて書き直す（主回線：DHCPv6 で受け取った値、
/// 予備の回線：DHCP で受け取った値）。戻り値は、dnsmasq に読み直させたかどうか。
fn refresh_dns(settings: &Settings, net_state: &std::path::Path) -> anyhow::Result<bool> {
    use std::net::IpAddr;
    let list: Vec<IpAddr> = match &settings.backup {
        Some(b) if net::backup_active(net_state) => backup::read(&b.state)?
            .map(|l| l.dns.into_iter().map(IpAddr::V4).collect())
            .unwrap_or_default(),
        _ => prefix::read(&settings.prefix_state)?
            .filter(|l| l.is_valid(prefix::now()))
            .map(|l| l.dns.into_iter().map(IpAddr::V6).collect())
            .unwrap_or_default(),
    };
    lansvc::refresh_dns_upstream(&settings.lan_services, &list)
}

/// `NOTIFY_SOCKET` があれば `READY=1` を送る（systemd の Type=notify）。無ければ何もしない。
fn sd_notify_ready() {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};
    let Some(path) = std::env::var_os("NOTIFY_SOCKET") else {
        return;
    };
    let bytes = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str());
    // 先頭が @ のときは、抽象名前空間のソケット
    let addr = match bytes.strip_prefix(b"@") {
        Some(name) => SocketAddr::from_abstract_name(name),
        None => SocketAddr::from_pathname(&path),
    };
    let sent = addr.and_then(|addr| UnixDatagram::unbound()?.send_to_addr(b"READY=1", &addr));
    if let Err(e) = sent {
        eprintln!("警告：systemd に起動の完了を伝えられない: {e}");
    }
}

/// 計算したパラメータを表示する。
fn print_params(what: &str, params: &MapParams, slots: u32) {
    println!(
        "{what}: ipv4={} psid={} ports={} xdp_slots={} reserved={} ce={} br={}",
        params.ipv4,
        params.ports.psid(),
        params.ports.count(),
        slots,
        params.ports.count() - slots,
        params.ce_address,
        params.br_address,
    );
}

/// `mapex prefix`：状態ファイルを更新し、通常経路のプレフィックスで決まる設定を作り直す。
fn prefix_apply(
    args: &SettingsArgs,
    net_state: &std::path::Path,
    lease: Option<prefix::Lease>,
) -> anyhow::Result<()> {
    let settings = Settings::from_args(args)?;
    if settings.prefix.is_some() {
        bail!(
            "プレフィックスが固定で指定されている（[map] prefix または --prefix）。受け取ったプレフィックスは使われない"
        );
    }
    match lease {
        Some(lease) => {
            // ルールに合わないプレフィックスは、状態ファイルに書かない
            let params = settings.params_for(&lease.prefix)?;
            let changed =
                prefix::read(&settings.prefix_state)?.map(|l| l.prefix) != Some(lease.prefix);
            prefix::write(&settings.prefix_state, &lease)?;
            // DNS の上流（DHCPv6 で受け取った値）を、動いている dnsmasq に反映する
            if refresh_dns(&settings, net_state)? {
                println!("DNS の上流を更新した");
            }
            if !net::refresh_map(&settings, net_state, Some(&lease.prefix))? {
                println!("mapex net up が実行されていないので、通常経路は変更しない");
            }
            if changed {
                print_params("プレフィックスを設定", &params, settings.xdp_slots()?);
            }
        }
        None => {
            let had = prefix::read(&settings.prefix_state)?.is_some();
            prefix::clear(&settings.prefix_state)?;
            if refresh_dns(&settings, net_state)? {
                println!("DNS の上流を消した");
            }
            if !net::refresh_map(&settings, net_state, None)? {
                println!("mapex net up が実行されていないので、通常経路は変更しない");
            }
            if had {
                println!("プレフィックスを消した");
            }
        }
    }
    Ok(())
}

/// 動いている mapex（`run`）のマップの ID を集める。
///
/// ロード済みのプログラムから `lan_ingress`・`lan_share`・`wan_ingress` を探し（それぞれ、ID が
/// 最も大きい、最後にロードされたもの）、それらが参照しているマップを返す。プログラムごとに
/// 参照するマップが違うので、3 つを合わせる。`dummy` だけを載せているプロセスのマップは対象にならない。
fn running_map_ids() -> anyhow::Result<Vec<u32>> {
    const NAMES: [&str; 3] = ["lan_ingress", "lan_share", "wan_ingress"];
    let mut latest: [Option<aya::programs::ProgramInfo>; 3] = [None, None, None];
    for info in aya::programs::loaded_programs() {
        let info = info.context("BPF プログラムの一覧を取得できない")?;
        let Some(i) = NAMES.iter().position(|n| info.name_as_str() == Some(n)) else {
            continue;
        };
        if latest[i].as_ref().is_none_or(|l| info.id() > l.id()) {
            latest[i] = Some(info);
        }
    }
    let mut ids = Vec::new();
    for (name, info) in NAMES.iter().zip(latest) {
        let Some(info) = info else {
            bail!("{name} が見つからない（mapex run が動いていない）");
        };
        let maps = info
            .map_ids()?
            .context("このカーネルでは、プログラムが参照するマップの一覧を取得できない")?;
        ids.extend(maps);
    }
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

/// `ids` の中から、名前が一致するマップを開く。
fn find_map(ids: &[u32], name: &str) -> anyhow::Result<MapData> {
    for &id in ids {
        let map = MapData::from_id(id)?;
        if map.info()?.name_as_str() == Some(name) {
            return Ok(map);
        }
    }
    bail!("マップ {name} が見つからない");
}

/// すべてのプログラムをロードして、検証器が調べた命令数を表示する。IF・tracepoint には載せず、
/// 表示したら終わる（ロードしたプログラムとマップは、終了時にカーネルが片付ける）。
///
/// 検証器が調べた命令数は、カーネル 5.16 以降が報告する。上限は 1 プログラムあたり 100 万。
fn print_verifier() -> anyhow::Result<()> {
    raise_memlock();
    let mut ebpf = aya::EbpfLoader::new()
        .map_max_entries(
            WAN_CPUS_MAP,
            aya::util::nr_cpus().map_err(|(_, e)| e)? as u32,
        )
        .load(ebpf_loader_bytes())?;
    let mut rows = Vec::new();
    for (name, program) in ebpf.programs_mut() {
        let info = match program {
            Program::Xdp(p) => {
                p.load()
                    .with_context(|| format!("{name} をロードできない"))?;
                p.info()?
            }
            Program::RawTracePoint(p) => {
                p.load()
                    .with_context(|| format!("{name} をロードできない"))?;
                p.info()?
            }
            _ => bail!("{name}: 想定していない種類のプログラム"),
        };
        rows.push((
            name.to_string(),
            info.verified_instruction_count(),
            info.size_translated(),
        ));
    }
    rows.sort_by_key(|r| std::cmp::Reverse(r.1));
    println!("# プログラム 検証器が調べた命令数 上限に対する割合 変換後の大きさ（バイト）");
    for (name, verified, translated) in rows {
        let translated = translated.map_or("-".to_string(), |v| v.to_string());
        match verified {
            Some(n) => println!(
                "{name} {n} {:.1}% {translated}",
                f64::from(n) * 100.0 / f64::from(VERIFIER_INSN_LIMIT)
            ),
            None => println!("{name} - - {translated}"),
        }
    }
    println!("# 上限 {VERIFIER_INSN_LIMIT}（1 プログラムあたり）");
    Ok(())
}

fn print_stats(per_cpu: bool) -> anyhow::Result<()> {
    let ids = running_map_ids()?;
    let stats: PerCpuArray<_, u64> = Map::PerCpuArray(find_map(&ids, STATS_MAP)?).try_into()?;
    for &stat in Stat::ALL {
        let values = stats.get(&(stat as u32), 0)?;
        if per_cpu {
            let by_cpu: Vec<String> = values
                .iter()
                .enumerate()
                .filter(|&(_, &v)| v != 0)
                .map(|(cpu, v)| format!("cpu{cpu}={v}"))
                .collect();
            if !by_cpu.is_empty() {
                println!("{} {}", stat.name(), by_cpu.join(" "));
            }
            continue;
        }
        let total: u64 = values.iter().sum();
        println!("{} {total}", stat.name());
    }
    if per_cpu {
        return Ok(());
    }
    // 使い回しの通信（戻り方向の表）を、プロトコルごと・slot ごとに数える
    let rev2: HashMap<_, RevKey, Conn> = Map::HashMap(find_map(&ids, NAT_REV2_MAP)?).try_into()?;
    let mut shared: std::collections::HashMap<u8, std::collections::HashMap<u16, u32>> =
        std::collections::HashMap::new();
    for (rkey, _) in all(&rev2)? {
        *shared
            .entry(rkey.proto)
            .or_default()
            .entry(rkey.slot)
            .or_default() += 1;
    }
    for proto in Proto::ALL {
        let table: Array<_, NatEntry> = Map::Array(find_map(&ids, nat_map(proto))?).try_into()?;
        if proto == Proto::Tcp {
            println!("nat_slots {}", table.len());
        }
        // 使用中の外側ポートの数と、そのうち持ち主（配列の通信）がいる数
        let (mut used, mut owners, mut pinned) = (0u32, 0u32, 0u32);
        for slot in 0..table.len() {
            let entry = table.get(&slot, 0)?;
            used += u32::from(entry.in_use());
            owners += u32::from(entry.owner != OWNER_FREE);
            pinned += u32::from(entry.owner != OWNER_FREE && entry.mode == MODE_PINNED);
        }
        let by_slot = shared.get(&(proto as u8));
        let shared_ports = by_slot.map_or(0, |m| m.len());
        let shared_conns: u32 = by_slot.map_or(0, |m| m.values().sum());
        let name = proto.name();
        // 使用中の外側ポートの数（固定の割り当て＝ポート開放を含む）
        println!("nat_used_{name} {used}");
        // そのうち固定の割り当ての数
        println!("nat_pinned_{name} {pinned}");
        // 通信の数（配列の通信 + 使い回しの通信）
        println!("nat_conn_{name} {}", owners + shared_conns);
        // そのうち使い回しの通信の数と、使い回されている外側ポートの数
        println!("nat_shared_conn_{name} {shared_conns}");
        println!("nat_shared_ports_{name} {shared_ports}");
    }
    Ok(())
}

/// 動いている `mapex run` の NAT 表が、設定のポート開放と合っているか（`mapex config apply` が、読み直させた後に確認する）。
/// 確認できないとき（`mapex run` の表を開けない、プレフィックスが無い）は Ok(true)。
pub(crate) fn port_forwards_applied(settings: &Settings) -> anyhow::Result<bool> {
    let slots = settings.xdp_slots()?;
    let Some(ports) = settings
        .effective_prefix()
        .unwrap_or(None)
        .and_then(|p| settings.params_for(&p).ok())
        .map(|p| p.ports)
    else {
        return Ok(true);
    };
    let Ok(ids) = running_map_ids() else {
        return Ok(true);
    };
    let mut want = 0u32;
    let mut pinned = 0u32;
    for proto in [Proto::Tcp, Proto::Udp] {
        let table: Array<MapData, NatEntry> =
            Map::Array(find_map(&ids, nat_map(proto))?).try_into()?;
        for f in settings
            .port_forwards
            .iter()
            .filter(|f| f.enabled && f.proto == proto)
        {
            let Ok(slot) = pf::slot_of(&ports, slots, f.external_port, true) else {
                continue;
            };
            want += 1;
            let e = table.get(&slot, 0)?;
            if e.mode != MODE_PINNED || e.owner != f.key().owner() {
                return Ok(false);
            }
        }
        // 外した開放が残っていないこと
        for slot in 0..table.len() {
            let e = table.get(&slot, 0)?;
            pinned += u32::from(e.mode == MODE_PINNED && e.owner != OWNER_FREE);
        }
    }
    Ok(pinned == want)
}

/// `mapex port-forwards`：設定の各行の状態を表示する。
///
/// 状態：`active`（入っていて、端末の MAC アドレスも解決済み）、`mac_unresolved`（入っているが未解決）、
/// `disabled`、`no_prefix`、`not_in_port_set`、`not_installed`（mapex run が動いていない・まだ読み直していない）。
fn print_port_forwards(args: &SettingsArgs, json: bool) -> anyhow::Result<()> {
    let settings = Settings::from_args(args)?;
    let slots = settings.xdp_slots()?;
    let ports = settings
        .effective_prefix()
        .unwrap_or(None)
        .and_then(|p| settings.params_for(&p).ok())
        .map(|p| p.ports);
    // 動いている mapex run のマップ（無ければ None）
    type Tables = (
        Array<MapData, NatEntry>,
        Array<MapData, NatEntry>,
        PerCpuArray<MapData, PinStat>,
    );
    let running: Option<Tables> = (|| -> anyhow::Result<Tables> {
        let ids = running_map_ids()?;
        Ok((
            Map::Array(find_map(&ids, nat_map(Proto::Tcp))?).try_into()?,
            Map::Array(find_map(&ids, nat_map(Proto::Udp))?).try_into()?,
            Map::PerCpuArray(find_map(&ids, PIN_STATS_MAP)?).try_into()?,
        ))
    })()
    .ok();
    let mut rows = Vec::new();
    for f in &settings.port_forwards {
        let mut stat = PinStat::default();
        let mut resolved = false;
        let state = if !f.enabled {
            "disabled"
        } else if let Some(ports) = &ports {
            match pf::slot_of(ports, slots, f.external_port, true) {
                Err(_) => "not_in_port_set",
                Ok(slot) => {
                    let entry = running.as_ref().and_then(|(tcp, udp, _)| {
                        let table = if f.proto == Proto::Tcp { tcp } else { udp };
                        table.get(&slot, 0).ok()
                    });
                    match entry {
                        Some(e) if e.mode == MODE_PINNED && e.owner == f.key().owner() => {
                            if let Some((_, _, pin_stats)) = &running
                                && let Ok(values) = pin_stats.get(&u32::from(e.pin), 0)
                            {
                                for v in values.iter() {
                                    stat.in_packets += v.in_packets;
                                    stat.out_packets += v.out_packets;
                                    stat.drop_no_l2 += v.drop_no_l2;
                                }
                            }
                            resolved = e.l2_resolved();
                            if resolved { "active" } else { "mac_unresolved" }
                        }
                        _ => "not_installed",
                    }
                }
            }
        } else {
            "no_prefix"
        };
        rows.push((f, state, resolved, stat));
    }
    let xdp_ports: Vec<u16> = ports
        .map(|p| (0..slots).filter_map(|s| p.port(s)).collect())
        .unwrap_or_default();
    if json {
        let forwards: Vec<_> = rows
            .iter()
            .map(|(f, state, resolved, stat)| {
                serde_json::json!({
                    "name": f.name,
                    "proto": f.proto.name(),
                    "external_port": f.external_port,
                    "internal_ip": f.internal_ip.to_string(),
                    "internal_port": f.internal_port,
                    "enabled": f.enabled,
                    "state": state,
                    "mac_resolved": resolved,
                    "in_packets": stat.in_packets,
                    "out_packets": stat.out_packets,
                    "drop_no_l2": stat.drop_no_l2,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::json!({
                "running": running.is_some(),
                "prefix": ports.is_some(),
                "xdp_ports": xdp_ports,
                "forwards": forwards,
            })
        );
        return Ok(());
    }
    println!(
        "running={} prefix={} xdp_ports={}",
        u8::from(running.is_some()),
        u8::from(ports.is_some()),
        xdp_ports.len()
    );
    for (f, state, _, stat) in rows {
        println!(
            "{} {} {} {} state={state} in_packets={} out_packets={} drop_no_l2={}{}",
            f.proto.name(),
            f.external_port,
            f.internal_ip,
            f.internal_port,
            stat.in_packets,
            stat.out_packets,
            stat.drop_no_l2,
            f.name
                .as_ref()
                .map_or_else(String::new, |n| format!(" name={n:?}")),
        );
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Command::Run {
            settings,
            net_state,
        } => run(settings, net_state).await?,
        Command::Stats { per_cpu } => print_stats(per_cpu)?,
        Command::PortForwards { settings, json } => print_port_forwards(&settings, json)?,
        Command::Serve(args) => console::main(args).await?,
        Command::Verifier => print_verifier()?,
        Command::Config { test, cmd } => {
            // testbed 用の差し替え（隠し引数）を、共通の引数に入れる
            let with = |mut args: cfgcmd::CfgArgs| {
                args.test = test.clone();
                args
            };
            let code = match cmd {
                ConfigCommand::Validate { file, json } => cfgcmd::cmd_validate(&file, json),
                ConfigCommand::Diff {
                    file,
                    lock_paths,
                    args,
                } => cfgcmd::cmd_diff(&args.config, &file, args.json, lock_paths),
                ConfigCommand::Apply {
                    file,
                    timeout,
                    lock_paths,
                    args,
                } => cfgcmd::cmd_apply(&with(args), &file, timeout, lock_paths),
                ConfigCommand::Confirm { args } => cfgcmd::cmd_confirm(&with(args)),
                ConfigCommand::Rollback { auto, args } => cfgcmd::cmd_rollback(&with(args), auto),
                ConfigCommand::Status { args } => cfgcmd::cmd_status(&with(args)),
                ConfigCommand::Recover { args } => cfgcmd::cmd_recover(&with(args)),
                ConfigCommand::History { args } => cfgcmd::cmd_history(&with(args)),
                ConfigCommand::RestoreFromHistory {
                    n,
                    timeout,
                    lock_paths,
                    args,
                } => {
                    let args = with(args);
                    cfgcmd::history_file(&args, n)
                        .and_then(|file| cfgcmd::cmd_apply(&args, &file, timeout, lock_paths))
                }
            }?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Command::Net(NetCommand::Up {
            settings,
            state,
            iface_wait,
        }) => {
            let settings = Settings::from_args(&settings)?;
            net::guard_signals();
            net::up_all(&settings, &state, Duration::from_secs(iface_wait))?;
            println!(
                "設定しました。元に戻す: mapex net down --state {}",
                state.display()
            );
        }
        Command::Net(NetCommand::Down { state }) => {
            net::guard_signals();
            let failed = net::down_all(&state)?;
            if failed > 0 {
                bail!("元に戻すコマンドが {failed} 件失敗した（上の表示を確認する）");
            }
        }
        Command::Net(NetCommand::Plan { settings }) => {
            let settings = Settings::from_args(&settings)?;
            // 管理用のネットワークとの重なりの検査（net up と同じ。重なりがあると、net up は失敗する）
            let check = net::mgmt_check(&settings);
            for w in &check.warnings {
                println!("# 警告：{w}");
            }
            for c in &check.conflicts {
                println!("# エラー（net up は、何も変更せずに失敗する）：{c}");
            }
            let mut steps = net::plan_base(&settings);
            match settings.effective_prefix()? {
                Some(prefix) => {
                    steps.extend(net::plan_map(&settings, &settings.params_for(&prefix)?)?);
                    steps.extend(net::plan_lan6(&settings, &prefix));
                }
                None => println!(
                    "# プレフィックスが無いので、プレフィックスによらない手順だけを表示する"
                ),
            }
            for (i, step) in steps.iter().enumerate() {
                println!("[{}] {}", i + 1, step.describe().trim_end());
            }
        }
        Command::Svc(cmd) => {
            let (which, args) = match &cmd {
                SvcCommand::Gen { which, settings } | SvcCommand::Needed { which, settings } => {
                    (*which, settings)
                }
                SvcCommand::Plan { settings } => (lansvc::Which::All, settings),
            };
            let settings = match (Settings::from_args(args), &cmd) {
                // 「動かさない」（終了コード 1）と区別するため、設定の誤りは 255 で終わる
                (Err(e), SvcCommand::Needed { .. }) => {
                    eprintln!("Error: {e:#}");
                    std::process::exit(255);
                }
                (r, _) => r?,
            };
            let sv = &settings.lan_services;
            let lan_addr = settings.lan_address.map(|(a, _)| a);
            // DNS の上流の既定は、DHCPv6 で受け取った値（状態ファイル。期限切れは使わない）
            let received: Vec<std::net::IpAddr> = prefix::read(&settings.prefix_state)?
                .filter(|l| l.is_valid(prefix::now()))
                .map(|l| l.dns.into_iter().map(std::net::IpAddr::V6).collect())
                .unwrap_or_default();
            match cmd {
                SvcCommand::Gen { .. } => {
                    for path in
                        lansvc::generate(sv, which, &settings.lan_iface, lan_addr, &received)?
                    {
                        println!("生成: {}", path.display());
                    }
                    if which != lansvc::Which::Dnsmasq
                        && let Some(snmp) = &settings.snmp
                    {
                        println!("生成: {}", snmp.generate()?.display());
                    }
                }
                SvcCommand::Plan { .. } => {
                    let files = lansvc::files(sv, which, &settings.lan_iface, lan_addr, &received);
                    if files.is_empty() {
                        println!(
                            "# dnsmasq を使うサービスは、すべて無効（生成するファイルは無い）"
                        );
                    }
                    for (path, content) in files {
                        println!("# ---- {}\n{content}", path.display());
                    }
                    if let Some(snmp) = &settings.snmp {
                        println!(
                            "# ---- {}（権限 600）\n{}",
                            snmp.conf().display(),
                            snmp.config_masked()
                        );
                    }
                    if sv.ntp.is_some() {
                        println!(
                            "# 時刻（[ntp]）：chrony の設定の断片は mapex net up が置く（内容は mapex net plan）"
                        );
                    }
                }
                SvcCommand::Needed { .. } => {
                    let needed = match which {
                        lansvc::Which::Dnsmasq => sv.needs_dnsmasq(),
                        lansvc::Which::Snmpd => settings.snmp.is_some(),
                        lansvc::Which::All => sv.needs_dnsmasq() || settings.snmp.is_some(),
                    };
                    if !needed {
                        std::process::exit(1);
                    }
                }
            }
        }
        Command::Prefix(PrefixCommand::Set {
            prefix,
            valid_secs,
            dns,
            settings,
            net_state,
        }) => {
            let expires = valid_secs.map(|s| prefix::now() + u64::from(s));
            prefix_apply(
                &settings,
                &net_state,
                Some(prefix::Lease {
                    prefix,
                    expires,
                    dns,
                }),
            )?;
        }
        Command::Prefix(PrefixCommand::Clear {
            settings,
            net_state,
        }) => {
            prefix_apply(&settings, &net_state, None)?;
        }
        Command::Prefix(PrefixCommand::Hook {
            settings,
            net_state,
        }) => match prefix::hook_action(|k| std::env::var(k).ok())? {
            prefix::HookAction::Set(p, vltime) => {
                let lease = prefix::Lease {
                    prefix: p,
                    expires: Some(prefix::now() + u64::from(vltime)),
                    dns: prefix::hook_dns(|k| std::env::var(k).ok()),
                };
                prefix_apply(&settings, &net_state, Some(lease))?;
            }
            prefix::HookAction::Clear => {
                // 期限の前の EXPIRE6（dhcpcd は、リンクが落ちると通知する）では、期限まで保持する
                let keep = if std::env::var("reason").as_deref() == Ok("EXPIRE6") {
                    let state = Settings::from_args(&settings)?.prefix_state;
                    prefix::keep_on_expire(prefix::read(&state)?.as_ref(), prefix::now())
                } else {
                    None
                };
                match keep {
                    Some(remaining) => println!(
                        "EXPIRE6 の通知を受けたが、期限まで {remaining} 秒あるので、プレフィックスを保持する（リンク断など。期限は mapex run が扱う）"
                    ),
                    None => prefix_apply(&settings, &net_state, None)?,
                }
            }
            prefix::HookAction::Ignore => {}
        },
        Command::Backup(BackupCommand::Hook {
            settings,
            net_state,
        }) => {
            let settings = Settings::from_args(&settings)?;
            let Some(b) = &settings.backup else {
                bail!("[backup] が有効でない");
            };
            let lease = match backup::hook_action(|k| std::env::var(k).ok())? {
                backup::HookAction::Set(lease) => Some(lease),
                backup::HookAction::Clear => None,
                backup::HookAction::Ignore => return Ok(()),
            };
            if backup::read(&b.state).unwrap_or(None) != lease {
                match &lease {
                    Some(l) => {
                        backup::write(&b.state, l)?;
                        println!("予備の回線：既定の経路 {} を受け取った", l.gateway);
                    }
                    None => {
                        backup::clear(&b.state)?;
                        println!("予備の回線：既定の経路が無くなった");
                    }
                }
            }
            if !net::backup_route(&settings, &net_state, lease.as_ref().map(|l| l.gateway))? {
                println!("mapex net up が実行されていないので、経路は変更しない");
            }
            // 切り替わっているあいだに DNS サーバーが変わった場合、その宛先の ip rule を合わせる
            net::backup_dns_refresh(&settings, &net_state)?;
            refresh_dns(&settings, &net_state)?;
        }
        Command::Backup(BackupCommand::Show {
            settings,
            net_state,
        }) => {
            let settings = Settings::from_args(&settings)?;
            let Some(b) = &settings.backup else {
                println!("予備の回線は無効（[backup]）");
                return Ok(());
            };
            println!(
                "line={}",
                if net::backup_active(&net_state) {
                    "backup"
                } else {
                    "main"
                }
            );
            println!("iface={} monitor_target={}", b.iface, b.target);
            match backup::read(&b.state)? {
                Some(l) => {
                    let dns: Vec<String> = l.dns.iter().map(|a| a.to_string()).collect();
                    println!("gateway={} dns={}", l.gateway, dns.join(","));
                }
                None => println!("gateway=（DHCP で受け取っていない）"),
            }
        }
        Command::Prefix(PrefixCommand::Show { settings }) => {
            let settings = Settings::from_args(&settings)?;
            match prefix::read(&settings.prefix_state)? {
                None => println!("状態ファイル {} は無い", settings.prefix_state.display()),
                Some(lease) => {
                    let now = prefix::now();
                    let left = match lease.expires {
                        None => "期限なし".to_string(),
                        Some(e) if e > now => format!("残り {} 秒", e - now),
                        Some(_) => "期限切れ".to_string(),
                    };
                    println!("prefix={}（{left}）", lease.prefix);
                    if !lease.dns.is_empty() {
                        let list: Vec<String> = lease.dns.iter().map(|a| a.to_string()).collect();
                        println!("dns={}（DHCPv6 で受け取った値。記録だけ）", list.join(" "));
                    }
                    print_params(
                        "計算結果",
                        &settings.params_for(&lease.prefix)?,
                        settings.xdp_slots()?,
                    );
                }
            }
        }
        Command::Dummy { iface, mode } => {
            raise_memlock();
            // オブジェクト全体を読み込むので、cpumap の大きさを CPU の数に合わせる（run と同じ理由）
            let mut ebpf = aya::EbpfLoader::new()
                .map_max_entries(
                    WAN_CPUS_MAP,
                    aya::util::nr_cpus().map_err(|(_, e)| e)? as u32,
                )
                .load(ebpf_loader_bytes())?;
            attach(&mut ebpf, "dummy", &iface, mode)?;
            println!("dummy を {iface} に載せました（{mode:?}）。Ctrl-C で外します");
            wait_for_signal().await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;

    /// 学習用の仮ルール（ドキュメント用アドレス）での引数。
    fn study_args(extra: &[&str]) -> Settings {
        let mut argv = vec![
            "mapex",
            "run",
            "--lan-iface",
            "lan0",
            "--wan-iface",
            "wan0",
            "--rule-ipv6",
            "2001:db8::/40",
            "--rule-ipv4",
            "192.0.2.0/24",
            "--ea-bits",
            "16",
            "--psid-offset",
            "4",
            "--br-address",
            "2001:db8:ffff::1",
            "--prefix",
            "2001:db8:42:a700::/56",
        ];
        argv.extend_from_slice(extra);
        match Cli::try_parse_from(argv).unwrap().command {
            Command::Run { settings, .. } => Settings::from_args(&settings).unwrap(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn ce_address_format_default_is_draft03() {
        let default = study_args(&[]).params().unwrap();
        let draft03 = study_args(&["--ce-address-format", "draft03"])
            .params()
            .unwrap();
        let rfc7597 = study_args(&["--ce-address-format", "rfc7597"])
            .params()
            .unwrap();
        assert_eq!(default.ce_address, draft03.ce_address);
        assert_ne!(default.ce_address, rfc7597.ce_address);
    }

    #[test]
    fn dp_config_from_study_rule() {
        let args = study_args(&[
            "--local-prefix",
            "192.168.1.0/24",
            "--ce-address-format",
            "rfc7597",
        ]);
        let params = args.params().unwrap();
        let slots = args.xdp_slots().unwrap();
        // 240 ポートのうち末尾の 1 ブロック（16 ポート）を通常経路に残す
        assert_eq!(slots, 224);
        let c = dp_config(&params, slots, 7, &args).unwrap();
        assert_eq!(c.ipv4, [192, 0, 2, 66]);
        assert_eq!(c.ports.psid(), 167);
        assert_eq!(c.ports.count(), 240);
        assert_eq!(c.xdp_slots, 224);
        assert_eq!(c.wan_ifindex, 7);
        assert_eq!(
            Ipv6Addr::from(c.ce_addr).to_string(),
            "2001:db8:42:a700:0:c000:242:a7"
        );
        assert_eq!(Ipv6Addr::from(c.br_addr).to_string(), "2001:db8:ffff::1");
        assert_eq!(
            (c.mss, c.tunnel_mtu, c.flags),
            (1420, 1460, DP_FLAG_ENABLED)
        );
        assert!(c.local[0].contains([192, 168, 1, 10]));
        assert!(!c.local[0].contains([203, 0, 113, 10]));
        assert_eq!(c.local[1], LocalPrefix::UNUSED);
        // XDP が使う最後のポートと、通常経路に残す最初のポート
        assert_eq!(c.ports.port(223), Some(14 * 4096 + 167 * 16 + 15));
        assert_eq!(c.ports.port(224), Some(15 * 4096 + 167 * 16));
    }

    #[test]
    fn reserved_ports_validation() {
        let slots = |n: &str| {
            let s = study_args(&["--reserved-ports", n]);
            s.xdp_slots().unwrap()
        };
        assert_eq!(slots("0"), 240);
        assert_eq!(slots("32"), 208);
        for bad in ["8", "240", "256"] {
            let argv = [
                "mapex",
                "run",
                "--lan-iface",
                "lan0",
                "--wan-iface",
                "wan0",
                "--rule-ipv6",
                "2001:db8::/40",
                "--rule-ipv4",
                "192.0.2.0/24",
                "--ea-bits",
                "16",
                "--psid-offset",
                "4",
                "--br-address",
                "2001:db8:ffff::1",
                "--prefix",
                "2001:db8:42:a700::/56",
                "--reserved-ports",
                bad,
            ];
            let Command::Run { settings: args, .. } = Cli::try_parse_from(argv).unwrap().command
            else {
                panic!()
            };
            assert!(Settings::from_args(&args).is_err(), "{bad}");
        }
    }

    #[test]
    fn local_prefix_limits_and_default_route() {
        let args = study_args(&["--local-prefix", "0.0.0.0/0"]);
        let params = args.params().unwrap();
        let c = dp_config(&params, 224, 1, &args).unwrap();
        assert!(c.local[0].contains([203, 0, 113, 10]));
        // 上限（8 個）までは入る。超えると、設定を決める段階でエラーになる（config.rs）
        let mut args = study_args(&[]);
        args.local_prefixes = (1..=8)
            .map(|i| format!("192.168.{i}.0/24").parse().unwrap())
            .collect();
        let c = dp_config(&params, 224, 1, &args).unwrap();
        assert!(c.local[7].contains([192, 168, 8, 9]) && !c.local[7].contains([192, 168, 9, 9]));
        args.local_prefixes = (1..=9)
            .map(|i| format!("192.168.{i}.0/24").parse().unwrap())
            .collect();
        assert!(dp_config(&params, 224, 1, &args).is_err());
    }

    #[test]
    fn timeout_defaults() {
        let t = study_args(&[]).timeouts.to_timeouts();
        assert_eq!(
            t,
            mapex_common::nat::Timeouts::from_secs(300, 60, 7440, 240, 10)
        );
    }
}
