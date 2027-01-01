//! 状態の読み取り。BPF マップ（動いている `mapex run` のもの）、状態ファイル、/sys・/proc、
//! `ip`・`nft`・`systemctl`・`journalctl`・`chronyc` の出力から、API の応答（JSON）を作る。
//!
//! ここから実行するコマンドは、引数がすべて固定か、設定ファイルの検査済みの値（IF 名）だけ。
//! 画面からの入力をコマンドに渡すのは、診断（`diag.rs`）だけにする。
//! 読めなかった値は null にして、理由を添える（仮の値で埋めない）。

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context as _, bail};
use aya::maps::{Array, HashMap as BpfHashMap, Map, PerCpuArray};
use mapex_common::nat::{
    Conn, DP_FLAG_ENABLED, DpConfig, FlowKey, Fwd2, MODE_MULTI, MODE_ORPHAN, MODE_PINNED,
    MODE_SHARED, NatEntry, OWNER_FREE, Proto, RevKey, Stat, TIME_SHIFT, TcpState,
};
use mapex_core::{Ipv6Prefix, MapParams};
use serde_json::{Value, json};

use super::conf::Loaded;
use crate::config::{Datapath, Mode, Settings, TUNNEL_IFACE};
use crate::{backup, net, prefix};

pub const CMD_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const CMD_TIMEOUT: Duration = Duration::from_secs(5);
const CMD_MAX_OUTPUT: u64 = 4 * 1024 * 1024;

/// コマンドを実行して、標準出力を返す。シェルは経由しない。環境変数は PATH と LC_ALL だけにする。
pub fn cmd(program: &str, args: &[&str]) -> anyhow::Result<String> {
    cmd_with(program, args, CMD_TIMEOUT)
}

/// `cmd` と同じ。終わるのを待つ時間を指定する。
pub fn cmd_with(program: &str, args: &[&str], timeout: Duration) -> anyhow::Result<String> {
    use std::io::Read;
    let mut child = Command::new(program)
        .args(args)
        .env_clear()
        .env("PATH", CMD_PATH)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("{program} を実行できない"))?;
    // 出力は CMD_MAX_OUTPUT まで溜め、超えた分は読み捨てる
    fn reader(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.by_ref().take(CMD_MAX_OUTPUT).read_to_end(&mut buf);
                let _ = std::io::copy(&mut pipe, &mut std::io::sink());
            }
            buf
        })
    }
    let (stdout, stderr) = (reader(child.stdout.take()), reader(child.stderr.take()));
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child
            .try_wait()
            .with_context(|| format!("{program} の終了を待てない"))?
        {
            Some(status) => break status,
            None if std::time::Instant::now() >= deadline => {
                // 起動した子プロセスそのものを止める（pid の使い回しの影響を受けない）
                let _ = child.kill();
                let _ = child.wait();
                bail!("{program} が {} 秒で終わらなかった", timeout.as_secs());
            }
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    };
    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();
    if !status.success() {
        // エラーの内容は、標準エラー出力の 1 行目。無ければ、標準出力の 1 行目（chronyc など）
        let stderr = String::from_utf8_lossy(&stderr);
        let stdout = String::from_utf8_lossy(&stdout);
        let detail = stderr
            .lines()
            .chain(stdout.lines())
            .map(str::trim)
            .find(|l| !l.is_empty());
        match detail {
            Some(detail) => bail!("{program} が失敗した（{status}）: {detail}"),
            None => bail!("{program} が失敗した（{status}）"),
        }
    }
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

pub(super) fn cmd_json(program: &str, args: &[&str]) -> anyhow::Result<Value> {
    serde_json::from_str(&cmd(program, args)?)
        .with_context(|| format!("{program} の出力を JSON として読めない"))
}

pub(super) fn read_trim(path: impl AsRef<Path>) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
}

fn sys_net(iface: &str, file: &str) -> Option<String> {
    read_trim(format!("/sys/class/net/{iface}/{file}"))
}

fn sys_u64(iface: &str, file: &str) -> Option<u64> {
    sys_net(iface, file)?.parse().ok()
}

fn err_text(e: &anyhow::Error) -> String {
    format!("{e:#}")
}

/// IF に付いているアドレス（読めなければ空）。
pub fn iface_addrs(iface: &str) -> Vec<IpAddr> {
    let Ok(v) = cmd_json("ip", &["-j", "addr", "show", "dev", iface]) else {
        return Vec::new();
    };
    v.as_array()
        .into_iter()
        .flatten()
        .flat_map(|link| link["addr_info"].as_array().into_iter().flatten())
        .filter_map(|a| a["local"].as_str()?.parse().ok())
        .collect()
}

fn ifname(index: u32) -> Option<String> {
    let mut buf = [0 as libc::c_char; libc::IF_NAMESIZE];
    // SAFETY: buf は IF_NAMESIZE バイト。成功時は NUL で終わる文字列が入る
    let p = unsafe { libc::if_indextoname(index, buf.as_mut_ptr()) };
    if p.is_null() {
        return None;
    }
    // SAFETY: 上で確認したとおり、NUL で終わる
    Some(
        unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .into_owned(),
    )
}

// ---- BPF マップ ------------------------------------------------------------

/// 動いている `mapex run` の BPF マップの内容（1 回分）。
pub struct Bpf {
    /// XDP に設定が入っていて、転送している（プレフィックスが無い・予備の回線のあいだは false）
    pub forwarding: bool,
    /// カウンター（名前、CPU ごとの値）
    pub stats: Vec<(&'static str, Vec<u64>)>,
    pub tables: Vec<(Proto, Vec<NatEntry>)>,
    pub rev2: Vec<(RevKey, Conn)>,
    pub fwd2: HashMap<FlowKey, Fwd2>,
    /// 読んだ時点の、表の時刻
    pub now: u32,
}

/// BPF マップを読む。`mapex run` が動いていなければエラー。
pub fn read_bpf() -> anyhow::Result<Bpf> {
    let ids = crate::running_map_ids()?;
    let config: Array<_, DpConfig> =
        Map::Array(crate::find_map(&ids, crate::CONFIG_MAP)?).try_into()?;
    let config = config.get(&0, 0)?;
    let stats_map: PerCpuArray<_, u64> =
        Map::PerCpuArray(crate::find_map(&ids, crate::STATS_MAP)?).try_into()?;
    let mut stats = Vec::with_capacity(Stat::ALL.len());
    for &stat in Stat::ALL {
        let values = stats_map.get(&(stat as u32), 0)?;
        stats.push((stat.name(), values.iter().copied().collect()));
    }
    let mut tables = Vec::with_capacity(3);
    for proto in Proto::ALL {
        let table: Array<_, NatEntry> =
            Map::Array(crate::find_map(&ids, crate::nat_map(proto))?).try_into()?;
        let mut entries = Vec::with_capacity(table.len() as usize);
        for slot in 0..table.len() {
            entries.push(table.get(&slot, 0)?);
        }
        tables.push((proto, entries));
    }
    let rev2: BpfHashMap<_, RevKey, Conn> =
        Map::HashMap(crate::find_map(&ids, crate::NAT_REV2_MAP)?).try_into()?;
    let fwd2: BpfHashMap<_, FlowKey, Fwd2> =
        Map::HashMap(crate::find_map(&ids, crate::NAT_FWD2_MAP)?).try_into()?;
    Ok(Bpf {
        forwarding: config.flags & DP_FLAG_ENABLED != 0,
        stats,
        tables,
        rev2: crate::all(&rev2)?,
        fwd2: crate::all(&fwd2)?.into_iter().collect(),
        now: crate::now_units(),
    })
}

impl Bpf {
    pub fn stat(&self, name: &str) -> u64 {
        self.stats
            .iter()
            .find(|(n, _)| *n == name)
            .map_or(0, |(_, v)| v.iter().sum())
    }

    fn table(&self, proto: Proto) -> &[NatEntry] {
        self.tables
            .iter()
            .find(|(p, _)| *p == proto)
            .map_or(&[], |(_, t)| t.as_slice())
    }

    /// XDP の NAT 表が使う slot の数。
    pub fn slots(&self) -> u32 {
        self.table(Proto::Tcp).len() as u32
    }

    /// 使い回しの通信の数（slot ごと）。
    fn shared_by_slot(&self, proto: Proto) -> BTreeMap<u16, u32> {
        let mut m = BTreeMap::new();
        for (key, _) in &self.rev2 {
            if key.proto == proto as u8 {
                *m.entry(key.slot).or_default() += 1;
            }
        }
        m
    }

    /// 使用中のポート数・接続数など（`mapex stats` の nat_* と同じ数え方）。
    pub fn nat_summary(&self, proto: Proto) -> Value {
        let table = self.table(proto);
        let used = table.iter().filter(|e| e.in_use()).count();
        let owners = table.iter().filter(|e| e.owner != OWNER_FREE).count() as u32;
        let shared = self.shared_by_slot(proto);
        let shared_conns: u32 = shared.values().sum();
        json!({
            "used": used,
            "conns": owners + shared_conns,
            "shared_conns": shared_conns,
            "shared_ports": shared.len(),
        })
    }

    pub fn nat_summaries(&self) -> Value {
        json!({
            "slots": self.slots(),
            "tcp": self.nat_summary(Proto::Tcp),
            "udp": self.nat_summary(Proto::Udp),
            "icmp": self.nat_summary(Proto::Icmp),
        })
    }
}

fn idle_secs(now: u32, last_seen: u32) -> u64 {
    let units = now.wrapping_sub(last_seen) as i32;
    ((units.max(0) as u64) << TIME_SHIFT) / 1_000_000_000
}

fn tcp_state(proto: Proto, flags: u16) -> Option<&'static str> {
    (proto == Proto::Tcp).then(|| match NatEntry::tcp_state(flags) {
        TcpState::Established => "established",
        TcpState::Transitory => "transitory",
        TcpState::Closed => "closed",
    })
}

pub fn parse_proto(name: &str) -> Option<Proto> {
    Proto::ALL.into_iter().find(|p| p.name() == name)
}

// ---- MAP-E のパラメータ ----------------------------------------------------

/// 使うプレフィックスと、計算したパラメータ。プレフィックスが無ければ None。
struct MapState {
    prefix: Option<Ipv6Prefix>,
    params: Option<MapParams>,
    error: Option<String>,
}

fn map_state(s: &Settings) -> MapState {
    match s.effective_prefix() {
        Ok(Some(prefix)) => match s.params_for(&prefix) {
            Ok(params) => MapState {
                prefix: Some(prefix),
                params: Some(params),
                error: None,
            },
            Err(e) => MapState {
                prefix: Some(prefix),
                params: None,
                error: Some(err_text(&e)),
            },
        },
        Ok(None) => MapState {
            prefix: None,
            params: None,
            error: None,
        },
        Err(e) => MapState {
            prefix: None,
            params: None,
            error: Some(err_text(&e)),
        },
    }
}

fn params_json(s: &Settings, p: &MapParams) -> Value {
    let ports = &p.ports;
    let ranges: Vec<Value> = ports
        .ranges()
        .map(|r| json!([*r.start(), *r.end()]))
        .collect();
    let xdp_slots = s.xdp_slots().ok();
    json!({
        "ipv4": p.ipv4,
        "psid": ports.psid(),
        "psid_len": ports.psid_len(),
        "ce_address": p.ce_address,
        "br_address": p.br_address,
        "end_user_prefix": p.end_user_prefix.to_string(),
        "ports": ports.count(),
        "block_size": ports.block_size(),
        "block_count": ports.block_count(),
        "ranges": ranges,
        "xdp_slots": xdp_slots,
        "reserved_ports": xdp_slots.map(|x| ports.count() - x),
    })
}

// ---- API の応答 ------------------------------------------------------------

pub struct Ctx<'a> {
    pub loaded: &'a Loaded,
    pub net_state: &'a Path,
    /// 直近に読んだ BPF マップ（`mapex run` が動いていなければ、理由）
    pub bpf: &'a Result<Bpf, String>,
}

fn datapath_name(d: Datapath) -> &'static str {
    match d {
        Datapath::Xdp => "xdp",
        Datapath::Fallback => "fallback",
    }
}

fn line_json(s: &Settings, net_state: &Path) -> Value {
    match &s.backup {
        None => json!({ "backup_configured": false, "current": "main" }),
        Some(b) => {
            let lease = backup::read(&b.state).unwrap_or(None);
            json!({
                "backup_configured": true,
                "current": if net::backup_active(net_state) { "backup" } else { "main" },
                "backup_iface": b.iface,
                "monitor_target": b.target,
                "interval_secs": b.interval.as_secs(),
                "fail_count": b.fail_count,
                "recover_count": b.recover_count,
                "backup_gateway": lease.as_ref().map(|l| l.gateway),
                "backup_dns": lease.map(|l| l.dns),
            })
        }
    }
}

/// 接続状態：`mapex run` の動作、プレフィックス、計算した値、回線。
pub fn status(ctx: &Ctx) -> Value {
    let s = &ctx.loaded.settings;
    let map = map_state(s);
    let lease = if s.prefix.is_none() {
        prefix::read(&s.prefix_state).unwrap_or(None)
    } else {
        None
    };
    let now = prefix::now();
    let running = ctx.bpf.is_ok();
    let forwarding = ctx.bpf.as_ref().is_ok_and(|b| b.forwarding);
    let tunnel_up = Path::new(&format!("/sys/class/net/{TUNNEL_IFACE}")).exists();
    let on_backup = s.backup.is_some() && net::backup_active(ctx.net_state);
    // 画面の先頭に出す 1 つの状態
    let state = if on_backup {
        "backup"
    } else if map.params.is_none() {
        "no_prefix"
    } else if s.datapath == Datapath::Fallback {
        if tunnel_up { "fallback" } else { "down" }
    } else if forwarding {
        "xdp"
    } else if tunnel_up {
        // mapex run が止まっている：通常経路に残したポートだけで転送する
        "reserved_only"
    } else {
        "down"
    };
    json!({
        "state": state,
        "datapath": {
            "configured": datapath_name(s.datapath),
            "xdp_mode": match s.xdp_mode { Mode::Native => "native", Mode::Skb => "skb" },
            "run_active": running,
            "run_error": ctx.bpf.as_ref().err(),
            "forwarding": forwarding,
            "tunnel_iface": TUNNEL_IFACE,
            "tunnel_present": tunnel_up,
            "wan_spread_cpus": s.wan_spread_cpus,
        },
        "prefix": {
            "source": if s.prefix.is_some() { "fixed" } else { "dhcpv6_pd" },
            "value": map.prefix.map(|p| p.to_string()),
            "expires_in_secs": lease.as_ref().and_then(|l| l.expires).map(|e| e.saturating_sub(now)),
            "dns": lease.map(|l| l.dns).unwrap_or_default(),
            "error": map.error,
        },
        "map": map.params.as_ref().map(|p| params_json(s, p)),
        "tunnel": { "mtu": s.tunnel_mtu, "mss": s.mss },
        "line": line_json(s, ctx.net_state),
        "ifaces": { "wan": s.wan_iface, "lan": s.lan_iface, "mgmt": s.mgmt_ifaces },
        "nat": ctx.bpf.as_ref().ok().map(|b| b.nat_summaries()),
    })
}

/// NAT 表（プロトコルごと）。slot ごとに、状態と接続の一覧を返す。
pub fn nat(ctx: &Ctx, proto: Proto) -> Value {
    let s = &ctx.loaded.settings;
    let map = map_state(s);
    let ports = map.params.as_ref().map(|p| p.ports);
    let port_of = |slot: u32| ports.and_then(|p| p.port(slot));
    let total_ports = ports.map(|p| p.count());
    let bpf = match ctx.bpf {
        Ok(b) => b,
        Err(e) => {
            return json!({
                "proto": proto.name(), "available": false, "reason": e,
                "total_ports": total_ports, "slots": [], "reserved": [],
            });
        }
    };
    // 使い回しの通信を slot ごとに集める
    let mut shared: BTreeMap<u16, Vec<Value>> = BTreeMap::new();
    for (key, conn) in &bpf.rev2 {
        if key.proto != proto as u8 {
            continue;
        }
        let fwd = bpf.fwd2.get(&key.flow(conn));
        shared.entry(key.slot).or_default().push(json!({
            "ip": Ipv4Addr::from(conn.ip),
            "port": conn.port,
            "remote_ip": Ipv4Addr::from(key.remote_ip),
            "remote_port": key.remote_port,
            "idle_secs": fwd.map(|f| idle_secs(bpf.now, f.last_seen)),
            "tcp": tcp_state(proto, conn.flags | fwd.map_or(0, |f| f.flags)),
            "iface": ifname(conn.ifindex),
        }));
    }
    let table = bpf.table(proto);
    let slots: Vec<Value> = table
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let slot = i as u32;
            let state = if e.owner == OWNER_FREE {
                if e.mode == MODE_ORPHAN {
                    "orphan"
                } else {
                    "free"
                }
            } else {
                match e.mode {
                    MODE_MULTI => "multi",
                    MODE_SHARED => "shared",
                    MODE_PINNED => "pinned",
                    _ => "single",
                }
            };
            let owner = NatEntry::inner(e.owner).map(|(ip, port)| {
                json!({
                    "ip": Ipv4Addr::from(ip),
                    "port": port,
                    "remote_ip": Ipv4Addr::from(e.remote_ip),
                    "remote_port": e.remote_port,
                    // 固定の割り当て（ポート開放）は、期限が無い
                    "idle_secs": (e.mode != MODE_PINNED).then(|| idle_secs(bpf.now, e.last_seen)),
                    "tcp": if e.mode == MODE_PINNED { None } else { tcp_state(proto, e.flags) },
                    "iface": ifname(e.ifindex),
                })
            });
            json!({
                "slot": slot,
                "port": port_of(slot),
                "state": state,
                "owner": owner,
                "shared": shared.remove(&(slot as u16)).unwrap_or_default(),
            })
        })
        .collect();
    // 通常経路に残したポート（使用状況は XDP の表からは分からない）
    let reserved: Vec<Value> = total_ports
        .map(|total| {
            (table.len() as u32..total)
                .map(|slot| json!({ "slot": slot, "port": port_of(slot) }))
                .collect()
        })
        .unwrap_or_default();
    json!({
        "proto": proto.name(),
        "available": true,
        "forwarding": bpf.forwarding,
        "xdp_slots": table.len(),
        "total_ports": total_ports,
        "summary": bpf.nat_summary(proto),
        "slots": slots,
        "reserved": reserved,
    })
}

/// カウンターと、NAT 表の使用数。
pub fn stats(ctx: &Ctx) -> Value {
    match ctx.bpf {
        Err(e) => json!({ "available": false, "reason": e, "counters": [] }),
        Ok(bpf) => {
            let cpus = bpf.stats.first().map_or(0, |(_, v)| v.len());
            let counters: Vec<Value> = bpf
                .stats
                .iter()
                .map(|(name, v)| json!({ "name": name, "total": v.iter().sum::<u64>(), "per_cpu": v }))
                .collect();
            json!({
                "available": true,
                "cpus": cpus,
                "counters": counters,
                "nat": bpf.nat_summaries(),
            })
        }
    }
}

/// dnsmasq のリースのファイル（`期限 MAC アドレス ホスト名 クライアント ID`）を読む。
fn parse_leases(text: &str) -> Vec<(u64, String, String, Option<String>)> {
    text.lines()
        .filter_map(|line| {
            let mut f = line.split_whitespace();
            let expires = f.next()?.parse().ok()?;
            let mac = f.next()?.to_ascii_lowercase();
            let addr = f.next()?.to_string();
            // IPv4 のリースだけ（DHCPv6 の行は、MAC の位置が IAID になる）
            addr.parse::<Ipv4Addr>().ok()?;
            let name = f.next().filter(|n| *n != "*").map(str::to_string);
            Some((expires, mac, addr, name))
        })
        .collect()
}

#[derive(Default)]
struct Client {
    hostname: Option<String>,
    ipv4: Vec<String>,
    ipv6: Vec<String>,
    iface: Option<String>,
    assignment: &'static str,
    lease_expires_in: Option<u64>,
    reachable: bool,
}

/// 接続機器：DHCP のリース、固定の割り当て、近隣の表（ARP・ND）、NAT 表から作る。
pub fn clients(ctx: &Ctx) -> Value {
    let s = &ctx.loaded.settings;
    let sv = &s.lan_services;
    let mut by_mac: BTreeMap<String, Client> = BTreeMap::new();
    let mut notes: Vec<String> = Vec::new();
    if let Some(dhcp) = &sv.dhcp {
        for h in &dhcp.hosts {
            let c = by_mac.entry(h.mac.to_ascii_lowercase()).or_default();
            c.assignment = "static";
            c.hostname = h.name.clone();
            c.ipv4.push(h.address.to_string());
        }
        match std::fs::read_to_string(&sv.lease_file) {
            Ok(text) => {
                let now = prefix::now();
                for (expires, mac, addr, name) in parse_leases(&text) {
                    let c = by_mac.entry(mac).or_default();
                    if c.assignment.is_empty() {
                        c.assignment = "dhcp";
                    }
                    if c.hostname.is_none() {
                        c.hostname = name;
                    }
                    if !c.ipv4.contains(&addr) {
                        c.ipv4.push(addr);
                    }
                    // 期限 0 は、期限なしのリース
                    c.lease_expires_in = (expires > 0).then(|| expires.saturating_sub(now));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => notes.push(format!("リースのファイルを読めない: {e}")),
        }
    }
    // 近隣の表（家の LAN とセグメントの IF）
    let ifaces: Vec<&str> = std::iter::once(s.lan_iface.as_str())
        .chain(s.segments.segments.iter().map(|g| g.iface.as_str()))
        .collect();
    for iface in &ifaces {
        match cmd_json("ip", &["-j", "neigh", "show", "dev", iface]) {
            Ok(v) => {
                for n in v.as_array().into_iter().flatten() {
                    let (Some(dst), Some(mac)) = (n["dst"].as_str(), n["lladdr"].as_str()) else {
                        continue;
                    };
                    let states: Vec<&str> = n["state"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|x| x.as_str())
                        .collect();
                    if states.iter().any(|x| *x == "FAILED" || *x == "INCOMPLETE") {
                        continue;
                    }
                    let Ok(addr) = dst.parse::<IpAddr>() else {
                        continue;
                    };
                    let c = by_mac.entry(mac.to_ascii_lowercase()).or_default();
                    c.iface = Some(iface.to_string());
                    c.reachable |= states
                        .iter()
                        .any(|x| matches!(*x, "REACHABLE" | "DELAY" | "PROBE" | "PERMANENT"));
                    match addr {
                        IpAddr::V4(_) if !c.ipv4.contains(&dst.to_string()) => {
                            c.ipv4.push(dst.to_string())
                        }
                        // リンクローカルアドレスは一覧に出さない
                        IpAddr::V6(a)
                            if a.segments()[0] & 0xffc0 != 0xfe80
                                && !c.ipv6.contains(&dst.to_string()) =>
                        {
                            c.ipv6.push(dst.to_string())
                        }
                        _ => {}
                    }
                }
            }
            Err(e) => notes.push(format!(
                "{iface} の近隣テーブルを読めない: {}",
                err_text(&e)
            )),
        }
    }
    // 機器ごとの使用ポート数と接続数（内側の IPv4 アドレスで数える）
    let mut usage: HashMap<Ipv4Addr, (u32, u32)> = HashMap::new();
    if let Ok(bpf) = ctx.bpf {
        for (_, table) in &bpf.tables {
            for e in table {
                if let Some((ip, _)) = NatEntry::inner(e.owner) {
                    let u = usage.entry(Ipv4Addr::from(ip)).or_default();
                    u.0 += 1;
                    u.1 += 1;
                }
            }
        }
        for (_, conn) in &bpf.rev2 {
            usage.entry(Ipv4Addr::from(conn.ip)).or_default().1 += 1;
        }
    }
    let list: Vec<Value> = by_mac
        .into_iter()
        .map(|(mac, c)| {
            let (ports, conns) = c
                .ipv4
                .iter()
                .filter_map(|a| a.parse::<Ipv4Addr>().ok())
                .filter_map(|a| usage.get(&a))
                .fold((0, 0), |acc, u| (acc.0 + u.0, acc.1 + u.1));
            json!({
                "mac": mac,
                "hostname": c.hostname,
                "ipv4": c.ipv4,
                "ipv6": c.ipv6,
                "iface": c.iface,
                "assignment": if c.assignment.is_empty() { "none" } else { c.assignment },
                "lease_expires_in_secs": c.lease_expires_in,
                "reachable": c.reachable,
                "nat_ports": ports,
                "nat_conns": conns,
            })
        })
        .collect();
    json!({
        "clients": list,
        "dhcp_enabled": sv.dhcp.is_some(),
        "nat_available": ctx.bpf.is_ok(),
        "notes": notes,
    })
}

/// IF に載っている XDP プログラム（`ip -j -d link show` の xdp）。
fn xdp_of(link: &Value, prog_names: &HashMap<u32, String>) -> Value {
    let x = &link["xdp"];
    if x.is_null() {
        return json!({ "attached": false });
    }
    let mode = match x["mode"].as_u64() {
        Some(1) => "native",
        Some(2) => "skb",
        Some(3) => "offload",
        Some(4) => "multi",
        _ => "unknown",
    };
    let id = x["prog"]["id"].as_u64().or_else(|| {
        x["attached"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(|a| a["prog"]["id"].as_u64())
    });
    json!({
        "attached": true,
        "mode": mode,
        "prog_id": id,
        "prog_name": id.and_then(|i| prog_names.get(&(i as u32))),
    })
}

fn iface_json(name: &str, links: &Value, prog_names: &HashMap<u32, String>) -> Value {
    let link = links
        .as_array()
        .into_iter()
        .flatten()
        .find(|l| l["ifname"].as_str() == Some(name));
    let Some(link) = link else {
        return json!({ "ifname": name, "present": false });
    };
    let driver = std::fs::read_link(format!("/sys/class/net/{name}/device/driver"))
        .ok()
        .and_then(|p| p.file_name().map(|f| f.to_string_lossy().into_owned()));
    let bus = std::fs::read_link(format!("/sys/class/net/{name}/device"))
        .ok()
        .and_then(|p| p.file_name().map(|f| f.to_string_lossy().into_owned()));
    let addrs: Vec<Value> = link["addr_info"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| {
            Some(json!({
                "family": a["family"].as_str()?,
                "address": a["local"].as_str()?,
                "prefix_len": a["prefixlen"].as_u64()?,
                "scope": a["scope"].as_str(),
            }))
        })
        .collect();
    let st = |f: &str| sys_u64(name, &format!("statistics/{f}"));
    json!({
        "ifname": name,
        "present": true,
        "operstate": link["operstate"].as_str(),
        "carrier": sys_net(name, "carrier").map(|c| c == "1"),
        // リンクが無い IF では、speed は読めないか -1 になる
        "speed_mbps": sys_net(name, "speed").and_then(|v| v.parse::<i64>().ok()).filter(|v| *v > 0),
        "mtu": link["mtu"].as_u64(),
        "mac": link["address"].as_str(),
        "kind": link["linkinfo"]["info_kind"].as_str(),
        "driver": driver,
        "bus": bus,
        "addresses": addrs,
        "xdp": xdp_of(link, prog_names),
        "counters": {
            "rx_packets": st("rx_packets"), "tx_packets": st("tx_packets"),
            "rx_bytes": st("rx_bytes"), "tx_bytes": st("tx_bytes"),
            "rx_dropped": st("rx_dropped"), "tx_dropped": st("tx_dropped"),
            "rx_errors": st("rx_errors"), "tx_errors": st("tx_errors"),
        },
    })
}

/// インターフェース：役割、論理名、物理 IF、リンク、XDP、カウンター。
pub fn interfaces(ctx: &Ctx) -> Value {
    let s = &ctx.loaded.settings;
    let logical_of = |ifname: &str| {
        ctx.loaded
            .logical
            .iter()
            .find(|(_, p)| p == ifname)
            .map(|(l, _)| l.clone())
    };
    let (links, error) = match cmd_json("ip", &["-j", "-d", "addr", "show"]) {
        Ok(v) => (v, None),
        Err(e) => (Value::Null, Some(err_text(&e))),
    };
    let mut prog_names = HashMap::new();
    for info in aya::programs::loaded_programs().flatten() {
        if let Some(name) = info.name_as_str() {
            prog_names.insert(info.id(), name.to_string());
        }
    }
    let mut list: Vec<Value> = Vec::new();
    let mut push = |role: &str, detail: Value, name: &str| {
        let mut v = iface_json(name, &links, &prog_names);
        v["role"] = json!(role);
        v["logical"] = json!(logical_of(name));
        v["detail"] = detail;
        list.push(v);
    };
    push("wan", Value::Null, &s.wan_iface);
    push("lan", Value::Null, &s.lan_iface);
    for g in &s.segments.segments {
        push(
            "segment",
            json!({ "name": g.name, "internet": g.internet, "xdp": g.xdp, "input_open": g.input_open, "dns": g.dns, "ntp": g.ntp }),
            &g.iface,
        );
    }
    if let Some(b) = &s.backup {
        push("backup", Value::Null, &b.iface);
    }
    for m in &s.mgmt_ifaces {
        push("mgmt", Value::Null, m);
    }
    push("tunnel", Value::Null, TUNNEL_IFACE);
    json!({ "interfaces": list, "error": error })
}

/// セグメントの IF の候補：本体にある IF の一覧と、現在の設定での役割。
/// 役割のある IF（WAN・家の LAN・管理用・予備の回線・トンネル）は、セグメントに使えない。
pub fn iface_choices(ctx: &Ctx) -> Value {
    let s = &ctx.loaded.settings;
    let mut names: Vec<String> = std::fs::read_dir("/sys/class/net")
        .map(|dir| {
            dir.flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    let list: Vec<Value> = names
        .iter()
        .filter(|n| n.as_str() != "lo")
        .map(|name| {
            let role = if *name == s.wan_iface {
                Some("wan")
            } else if *name == s.lan_iface {
                Some("lan")
            } else if s.mgmt_ifaces.contains(name) {
                Some("mgmt")
            } else if s.backup.as_ref().is_some_and(|b| b.iface == *name) {
                Some("backup")
            } else if name == TUNNEL_IFACE {
                Some("tunnel")
            } else {
                None
            };
            let logical = ctx
                .loaded
                .logical
                .iter()
                .find(|(_, p)| p == name)
                .map(|(l, _)| l.clone());
            // 物理の NIC か（仮想の IF は device が無い）
            let physical = Path::new(&format!("/sys/class/net/{name}/device")).exists();
            json!({ "name": name, "logical": logical, "role": role, "physical": physical })
        })
        .collect();
    json!({ "ifaces": list })
}

/// MAP-E 設定：ルール、プレフィックス、計算結果。
pub fn map(ctx: &Ctx) -> Value {
    let s = &ctx.loaded.settings;
    let st = map_state(s);
    let lease = prefix::read(&s.prefix_state).unwrap_or(None);
    let now = prefix::now();
    let (total, block) = s
        .port_layout()
        .map_or((None, None), |(t, b)| (Some(t), Some(b)));
    json!({
        "rule": {
            "ipv6_prefix": s.rule.ipv6_prefix.to_string(),
            "ipv4_prefix": s.rule.ipv4_prefix.to_string(),
            "ea_bits": s.rule.ea_bits,
            "psid_offset": s.rule.psid_offset,
            "psid_len": s.rule.psid_len().ok(),
            "br_address": s.rule.br_address,
            "ce_address_format": s.rule.ce_address_format.as_str(),
            "end_user_prefix_len": s.rule.end_user_prefix_len().ok(),
        },
        "prefix": {
            "source": if s.prefix.is_some() { "fixed" } else { "dhcpv6_pd" },
            "state_file": s.prefix_state,
            "value": st.prefix.map(|p| p.to_string()),
            "error": st.error,
            "lease": if s.prefix.is_some() { None } else { lease.map(|l| json!({
                "prefix": l.prefix.to_string(),
                "valid": l.is_valid(now),
                "expires_in_secs": l.expires.map(|e| e.saturating_sub(now)),
                "dns": l.dns,
            })) },
        },
        "computed": st.params.as_ref().map(|p| params_json(s, p)),
        "ports": { "total": total, "block_size": block, "xdp_slots": s.xdp_slots().ok(), "reserved_setting": s.reserved_ports },
        "tunnel": { "mtu": s.tunnel_mtu, "mss": s.mss },
        "max_shared_conns": s.max_shared_conns,
        "timeouts": {
            "udp": s.timeouts.udp, "icmp": s.timeouts.icmp,
            "tcp_established": s.timeouts.tcp_established,
            "tcp_transitory": s.timeouts.tcp_transitory,
            "tcp_closed": s.timeouts.tcp_closed,
        },
    })
}

/// LAN：現在の設定（表示だけ）。
pub fn lan(ctx: &Ctx) -> Value {
    let s = &ctx.loaded.settings;
    let sv = &s.lan_services;
    let st = map_state(s);
    let lan6 = st
        .prefix
        .as_ref()
        .and_then(|p| s.lan_ipv6_prefix(p).ok().flatten());
    let received: Vec<IpAddr> = if s.backup.is_some() && net::backup_active(ctx.net_state) {
        s.backup
            .as_ref()
            .and_then(|b| backup::read(&b.state).unwrap_or(None))
            .map(|l| l.dns.into_iter().map(IpAddr::V4).collect())
            .unwrap_or_default()
    } else {
        prefix::read(&s.prefix_state)
            .unwrap_or(None)
            .filter(|l| l.is_valid(prefix::now()))
            .map(|l| l.dns.into_iter().map(IpAddr::V6).collect())
            .unwrap_or_default()
    };
    json!({
        "iface": s.lan_iface,
        "address": s.lan_address.map(|(a, l)| format!("{a}/{l}")),
        "dhcp": sv.dhcp.as_ref().map(|d| json!({
            "range_start": d.range.0, "range_end": d.range.1, "netmask": d.netmask,
            "lease_secs": d.lease_secs, "router": d.router, "dns_servers": d.dns_servers,
            "domain": d.domain,
            "hosts": d.hosts.iter().map(|h| json!({ "mac": h.mac, "address": h.address, "name": h.name })).collect::<Vec<_>>(),
        })),
        "dns": sv.dns.as_ref().map(|d| json!({
            "upstream_configured": d.upstream,
            "upstream_received": received,
            "use_for_router": d.router_resolver.is_some(),
            "rebind_ok": d.rebind_ok,
            "segment_ifaces": sv.dns_segment_ifaces,
        })),
        "ipv6": {
            "enabled": s.lan_ipv6_subnet.is_some(),
            "subnet_id": s.lan_ipv6_subnet,
            "prefix": lan6.map(|p| p.to_string()),
            "router_address": lan6.as_ref().map(mapex_core::lan_router_address),
            "ra": sv.ra,
        },
        "ntp": sv.ntp.as_ref().map(|n| json!({
            "servers": n.servers, "serve_lan": n.serve_lan, "serve_unsynced": n.serve_unsynced,
            "segments": sv.ntp_segments,
        })),
        "dnsmasq_needed": sv.needs_dnsmasq(),
        "segments": s.segments.segments.iter().map(|g| json!({
            "name": g.name, "iface": g.iface, "address": format!("{}/{}", g.address, g.prefix_len),
            "internet": g.internet, "xdp": g.xdp, "input_open": g.input_open, "dns": g.dns, "ntp": g.ntp,
        })).collect::<Vec<_>>(),
        "routes": s.segments.routes.iter().map(|r| json!({
            "to": r.to.to_string(), "via": r.via, "iface": r.iface,
        })).collect::<Vec<_>>(),
        "forward_rules": s.segments.rules.iter().map(|r| json!({
            "from_iface": r.from_iface, "to_iface": r.to_iface,
            "src": r.src.map(|p| p.to_string()), "dst": r.dst.map(|p| p.to_string()),
            "proto": r.proto.map(|p| format!("{p:?}").to_ascii_lowercase()),
            "dports": r.dports, "accept": r.accept,
        })).collect::<Vec<_>>(),
        "local_prefixes": s.local_prefixes.iter().map(|p| p.to_string()).collect::<Vec<_>>(),
    })
}

/// ファイアウォール：nftables のカウンターと、現在の規則。
pub fn firewall(ctx: &Ctx, console_listen: &[String], console_port: u16) -> Value {
    let s = &ctx.loaded.settings;
    let (counters, counters_error) = match cmd_json("nft", &["-j", "list", "counters"]) {
        Ok(v) => {
            let list: Vec<Value> = v["nftables"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    let c = &item["counter"];
                    let table = c["table"].as_str()?;
                    table.starts_with("mapex").then(|| {
                        json!({
                            "family": c["family"], "table": table, "name": c["name"],
                            "packets": c["packets"], "bytes": c["bytes"],
                        })
                    })
                })
                .collect();
            (list, None)
        }
        Err(e) => (Vec::new(), Some(err_text(&e))),
    };
    let ruleset = |family: &str, table: &str| match cmd("nft", &["list", "table", family, table]) {
        Ok(text) => json!({ "family": family, "table": table, "present": true, "text": text }),
        Err(_) => json!({ "family": family, "table": table, "present": false }),
    };
    let mut tables = vec![
        ruleset("inet", net::FW_TABLE),
        ruleset("ip", net::NAT_TABLE),
    ];
    if s.backup.is_some() {
        tables.push(ruleset("ip", net::BACKUP_NAT_TABLE));
    }
    json!({
        "counters": counters,
        "counters_error": counters_error,
        "tables": tables,
        "policy": {
            "wan_iface": s.wan_iface,
            "lan_iface": s.lan_iface,
            "mgmt_ifaces": s.mgmt_ifaces,
            "lan_ipv6": s.lan_ipv6_subnet.is_some(),
            "snmp": s.snmp.is_some(),
            "backup": s.backup.is_some(),
            "segments": s.segments.segments.iter().map(|g| json!({ "name": g.name, "input_open": g.input_open, "internet": g.internet })).collect::<Vec<_>>(),
            "forward_rules": s.segments.rules.len(),
            "datapath": datapath_name(s.datapath),
        },
        "console": { "listen": console_listen, "port": console_port },
    })
}

/// 通知：`[syslog]` と `[snmp]` の現在の設定（community は返さない）。
pub fn notify(ctx: &Ctx) -> Value {
    let s = &ctx.loaded.settings;
    json!({
        "syslog": s.syslog.as_ref().map(|l| json!({
            "server": l.server, "port": l.port, "protocol": "udp", "min_level": l.min_level,
        })),
        "snmp": s.snmp.as_ref().map(|n| json!({
            "version": "v2c",
            "listen": n.listen,
            "allow_from": n.allow_from.iter().map(|(a, l)| format!("{a}/{l}")).collect::<Vec<_>>(),
            "community_set": !n.community.is_empty(),
        })),
    })
}

pub(super) fn meminfo() -> (Option<u64>, Option<u64>) {
    let text = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let get = |key: &str| {
        text.lines()
            .find(|l| l.starts_with(key))
            .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
            .map(|kb| kb * 1024)
    };
    (get("MemTotal:"), get("MemAvailable:"))
}

pub(super) fn time_sync() -> Value {
    // chronyc -c tracking：CSV。3 番目が stratum、2 番目が同期先、最後が状態（Normal なら同期済み）
    match cmd("chronyc", &["-c", "tracking"]) {
        Ok(text) => {
            let f: Vec<&str> = text.trim().split(',').collect();
            if f.len() < 14 {
                return json!({ "available": false, "reason": "chronyc の出力を読めない" });
            }
            json!({
                "available": true,
                "synced": f[13] == "Normal" && f[2] != "0",
                "source": f[1],
                "stratum": f[2].parse::<u32>().ok(),
                "offset_secs": f[4].parse::<f64>().ok(),
                "leap_status": f[13],
            })
        }
        Err(e) => json!({ "available": false, "reason": err_text(&e) }),
    }
}

fn unit_names(s: &Settings) -> Vec<String> {
    let mut units = vec![
        "mapex-net.service".to_string(),
        "mapex-run.service".to_string(),
        format!("mapex-dhcpcd@{}.service", s.wan_iface),
        "mapex-dnsmasq.service".to_string(),
        "mapex-snmpd.service".to_string(),
        "mapex-console.service".to_string(),
        "chrony.service".to_string(),
    ];
    if let Some(b) = &s.backup {
        units.push(format!("mapex-dhcpcd-backup@{}.service", b.iface));
    }
    units
}

fn units(s: &Settings) -> Value {
    let names = unit_names(s);
    let mut args = vec![
        "show",
        "--no-pager",
        "-p",
        "Id,LoadState,ActiveState,SubState,UnitFileState,ActiveEnterTimestamp",
    ];
    args.extend(names.iter().map(String::as_str));
    match cmd("systemctl", &args) {
        Ok(text) => {
            let list: Vec<Value> = text
                .split("\n\n")
                .filter(|b| !b.trim().is_empty())
                .map(|block| {
                    let get = |key: &str| {
                        block
                            .lines()
                            .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
                            .filter(|v| !v.is_empty())
                    };
                    json!({
                        "id": get("Id"), "load": get("LoadState"), "active": get("ActiveState"),
                        "sub": get("SubState"), "enabled": get("UnitFileState"),
                        "since": get("ActiveEnterTimestamp"),
                    })
                })
                .collect();
            json!({ "available": true, "units": list })
        }
        Err(e) => json!({ "available": false, "reason": err_text(&e), "units": [] }),
    }
}

/// システム：本体の情報、時刻の同期、unit の状態。
pub fn system(ctx: &Ctx) -> Value {
    let s = &ctx.loaded.settings;
    let (mem_total, mem_available) = meminfo();
    let uptime = read_trim("/proc/uptime")
        .and_then(|t| t.split_whitespace().next()?.parse::<f64>().ok())
        .map(|v| v as u64);
    let load: Option<Vec<f64>> = read_trim("/proc/loadavg").map(|t| {
        t.split_whitespace()
            .take(3)
            .filter_map(|v| v.parse().ok())
            .collect()
    });
    let os = std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix("PRETTY_NAME="))
                .map(|v| v.trim_matches('"').to_string())
        });
    let config_mtime = ctx
        .loaded
        .mtime
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "hostname": read_trim("/proc/sys/kernel/hostname"),
        "kernel": read_trim("/proc/sys/kernel/osrelease"),
        "os": os,
        "cpus": std::thread::available_parallelism().map(|n| n.get()).ok(),
        "uptime_secs": uptime,
        "loadavg": load,
        "mem_total_bytes": mem_total,
        "mem_available_bytes": mem_available,
        "now_unix": prefix::now(),
        "time_sync": time_sync(),
        "config": {
            "path": ctx.loaded.config_path,
            "mtime_unix": config_mtime,
            "console_source": ctx.loaded.console.source,
        },
        "units": units(s),
    })
}

/// ログ：journald の、mapex に関係する unit の記録。新しい順。
pub fn logs(ctx: &Ctx, max_priority: u8, lines: u32) -> Value {
    let s = &ctx.loaded.settings;
    let n = lines.clamp(1, 500).to_string();
    let p = max_priority.min(7).to_string();
    let mut args: Vec<String> = ["--no-pager", "-o", "json", "-n", &n, "-p", &p]
        .iter()
        .map(|a| a.to_string())
        .collect();
    for unit in unit_names(s) {
        if unit != "chrony.service" {
            args.push("-u".to_string());
            args.push(unit);
        }
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match cmd("journalctl", &args) {
        Ok(text) => {
            let mut entries: Vec<Value> = text
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .map(|e| {
                    // MESSAGE は、UTF-8 でない場合にバイトの配列になる
                    let message = match &e["MESSAGE"] {
                        Value::String(m) => m.clone(),
                        Value::Array(bytes) => String::from_utf8_lossy(
                            &bytes
                                .iter()
                                .filter_map(|b| b.as_u64().map(|b| b as u8))
                                .collect::<Vec<u8>>(),
                        )
                        .into_owned(),
                        _ => String::new(),
                    };
                    json!({
                        "time_unix_ms": e["__REALTIME_TIMESTAMP"].as_str()
                            .and_then(|t| t.parse::<u64>().ok()).map(|us| us / 1000),
                        "unit": e["_SYSTEMD_UNIT"].as_str().or(e["UNIT"].as_str()),
                        "priority": e["PRIORITY"].as_str().and_then(|p| p.parse::<u8>().ok()),
                        "message": message,
                    })
                })
                .collect();
            entries.reverse();
            json!({ "available": true, "entries": entries })
        }
        Err(e) => json!({ "available": false, "reason": err_text(&e), "entries": [] }),
    }
}

/// WAN の IF のバイト数（受信、送信）。
pub fn wan_bytes(s: &Settings) -> Option<(u64, u64)> {
    Some((
        sys_u64(&s.wan_iface, "statistics/rx_bytes")?,
        sys_u64(&s.wan_iface, "statistics/tx_bytes")?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leases_are_parsed() {
        let text = "1767200000 00:00:5E:00:53:01 192.168.1.101 laptop 01:00:00:5e:00:53:01\n\
                    0 00:00:5e:00:53:02 192.168.1.50 * *\n\
                    duid 00:01:00:01\n\
                    1767200000 12345 2001:db8::5 host6 00:01\n";
        let l = parse_leases(text);
        assert_eq!(l.len(), 2);
        assert_eq!(
            l[0],
            (
                1767200000,
                "00:00:5e:00:53:01".to_string(),
                "192.168.1.101".to_string(),
                Some("laptop".to_string())
            )
        );
        assert_eq!(l[1].3, None);
    }

    #[test]
    fn idle_time_from_table_units() {
        // 1 単位は 2^30 ns（約 1.07 秒）
        assert_eq!(idle_secs(100, 100), 0);
        assert_eq!(idle_secs(200, 100), 107);
        // last_seen が now より少し先に進んでいる場合は 0
        assert_eq!(idle_secs(100, 101), 0);
    }

    #[test]
    fn protocol_names() {
        assert_eq!(parse_proto("tcp"), Some(Proto::Tcp));
        assert_eq!(parse_proto("icmp"), Some(Proto::Icmp));
        assert_eq!(parse_proto("gre"), None);
        assert_eq!(tcp_state(Proto::Udp, 0), None);
        assert_eq!(tcp_state(Proto::Tcp, 0), Some("transitory"));
    }
}
