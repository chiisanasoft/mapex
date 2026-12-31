//! ポート開放（静的 NAPT）。設定の `[[port_forwards]]`。
//!
//! 外側ポート（自分のポートセットのうち、XDP の NAT 表が使うポート）に届いた通信を、相手を問わずに
//! 内側の (IP, ポート) へ転送する。NAT 表の該当の slot を、固定の割り当て（[`MODE_PINNED`]）にする。
//!
//! - 戻り方向（WAN → LAN）：XDP が配列を引き、外から始まる通信（TCP の SYN を含む）も通す
//! - 行き方向（LAN → WAN）：内側の (IP, ポート) からの通信は、相手を問わず同じ外側ポートを使う
//!   （行き方向の表に、内側 → slot を入れる）
//! - 固定の割り当ては、片付け・使い回し・通常の割り当ての対象にならない
//! - 端末の MAC アドレスは、ここ（制御プレーン）が近隣の表から解決して要素に入れる。未解決のあいだ、
//!   外からのパケットは XDP が破棄して数える。端末が外へ送れば、XDP もその場で覚える
//!
//! # slot を固定の割り当てにする手順（[`Pins::sync`]）
//!
//! 1. 確保の排他（NAT_CLAIM）を「無ければ追加」で取る。取れて、要素が空きなら、そのまま 3 へ
//! 2. 使用中なら、`NAT_MODE` を「片付けの途中」にして（新しい使い回しが入らなくなる）、持ち主の
//!    行き方向の要素を消す。処理の途中のパケットが終わるのを待ってから、その slot の使い回しの通信を消す
//! 3. 要素を、持ち主なしの固定の割り当て（送り先だけ入れたもの）にしてから、持ち主を入れる。
//!    最後に、行き方向の表に内側 → slot を入れる
//!
//! 外すときは、行き方向を消して持ち主を外し、待ってから、要素を空きにして排他を外す。
//! 切れるのは、その slot を使っていた通信だけで、ほかの slot には触れない。

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use mapex_common::PortSet;
use mapex_common::nat::{
    MAX_PORT_FORWARDS, MODE_PINNED, MODE_RETIRING, NatEntry, NatKey, OWNER_FREE, Proto,
};
use serde::Deserialize;

use crate::gc::NatMaps;

/// 設定ファイルの `[[port_forwards]]`。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilePortForward {
    name: Option<String>,
    proto: String,
    external_port: u16,
    internal_ip: String,
    internal_port: u16,
    enabled: Option<bool>,
}

/// 検査済みのポート開放 1 件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortForward {
    pub name: Option<String>,
    pub proto: Proto,
    pub external_port: u16,
    pub internal_ip: Ipv4Addr,
    pub internal_port: u16,
    pub enabled: bool,
    /// 端末のいる LAN 側の IF（家の LAN、または XDP で転送するセグメント）
    pub iface: String,
}

impl PortForward {
    /// 名前を除いて同じか（名前だけの変更では、入れ直さない）。
    pub fn same_target(&self, other: &Self) -> bool {
        (
            self.proto,
            self.external_port,
            self.internal_ip,
            self.internal_port,
            self.enabled,
            &self.iface,
        ) == (
            other.proto,
            other.external_port,
            other.internal_ip,
            other.internal_port,
            other.enabled,
            &other.iface,
        )
    }

    pub fn key(&self) -> NatKey {
        NatKey::new(self.internal_ip.octets(), self.internal_port, self.proto)
    }

    /// 記録・表示用（値を含む。notice 以上の行には書かない）。
    pub fn describe(&self) -> String {
        format!(
            "{} {} → {}:{}",
            self.proto.name(),
            self.external_port,
            self.internal_ip,
            self.internal_port
        )
    }
}

/// 端末を置けるネットワーク（家の LAN と、XDP で転送するセグメント）。
#[derive(Debug, Clone)]
pub struct LanNet {
    /// ルーターのアドレス
    pub address: Ipv4Addr,
    pub prefix_len: u8,
    pub iface: String,
}

impl LanNet {
    fn mask(&self) -> u32 {
        if self.prefix_len == 0 {
            0
        } else {
            u32::MAX << (32 - u32::from(self.prefix_len))
        }
    }

    /// `ip` が、このネットワークの端末のアドレスとして使えるか。
    fn host(&self, ip: Ipv4Addr) -> Result<(), &'static str> {
        let (ip, me, mask) = (u32::from(ip), u32::from(self.address), self.mask());
        if ip == me {
            return Err("ルーター自身のアドレス");
        }
        if self.prefix_len < 31 && (ip & !mask == 0 || ip & !mask == !mask) {
            return Err("ネットワークアドレスまたはブロードキャストアドレス");
        }
        Ok(())
    }

    fn contains(&self, ip: Ipv4Addr) -> bool {
        (u32::from(ip) ^ u32::from(self.address)) & self.mask() == 0
    }
}

/// 外側ポートを使えない理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortError {
    /// 割り当てられるポートの範囲の外（下限より小さい）
    BelowMin(u16),
    /// 通常経路に残したポート
    Reserved,
    /// 自分のポートセットに無い（PSID が違う）
    NotMine,
}

impl std::fmt::Display for PortError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PortError::BelowMin(min) => write!(
                f,
                "MAP-E で割り当てられるポートの範囲の外（{min} 未満は割り当てられない）"
            ),
            PortError::Reserved => write!(
                f,
                "通常経路に残したポート（ポートセットの末尾。[datapath] reserved_ports の分）なので使えない"
            ),
            PortError::NotMine => write!(f, "自分のポートセットに無い"),
        }
    }
}

/// 外側ポートの NAT 表の位置。`ports` の PSID が自分のものなら、自分のポートセットかどうかも判定する。
/// `psid_known` が false のときは、PSID に関係なく決まる分（範囲と、通常経路に残した分）だけを判定する。
pub fn slot_of(
    ports: &PortSet,
    xdp_slots: u32,
    port: u16,
    psid_known: bool,
) -> Result<u32, PortError> {
    if port < ports.min_port() {
        return Err(PortError::BelowMin(ports.min_port()));
    }
    // 位置は、ポートのうち PSID 以外のビットで決まる
    let same_psid = (port & !ports.port_mask()) | ports.port_match();
    let slot = ports.slot(same_psid).ok_or(PortError::NotMine)?;
    if slot >= xdp_slots {
        return Err(PortError::Reserved);
    }
    if psid_known && !ports.contains(port) {
        return Err(PortError::NotMine);
    }
    Ok(slot)
}

/// `[[port_forwards]]` を検査する。
///
/// `layout` は、ルールから決まるポートセットの形（PSID は 0）と、XDP が使う slot の数。通常経路だけで
/// 転送する設定（fallback）では None（外側ポートは検査しない。開放は効かない）。
pub fn resolve(
    files: Vec<FilePortForward>,
    nets: &[LanNet],
    layout: Option<(PortSet, u32)>,
) -> anyhow::Result<Vec<PortForward>> {
    const AT: &str = "[[port_forwards]]";
    if files.len() > MAX_PORT_FORWARDS {
        bail!(
            "{AT} は {MAX_PORT_FORWARDS} 件まで（{} 件ある）",
            files.len()
        );
    }
    let mut out: Vec<PortForward> = Vec::new();
    for (i, f) in files.into_iter().enumerate() {
        let at = format!("{AT} の {} 番目", i + 1);
        if let Some(name) = &f.name
            && (name.chars().count() > 64 || name.chars().any(char::is_control))
        {
            bail!("{at} name は 64 文字まで（制御文字は使えない）");
        }
        let proto = match f.proto.as_str() {
            "tcp" => Proto::Tcp,
            "udp" => Proto::Udp,
            other => bail!("{at} proto = \"{other}\" は使えない（tcp | udp）"),
        };
        if f.external_port == 0 {
            bail!("{at} external_port = 0 は使えない");
        }
        if f.internal_port == 0 {
            bail!("{at} internal_port = 0 は使えない");
        }
        let internal_ip: Ipv4Addr = f.internal_ip.parse().map_err(|_| {
            anyhow::anyhow!(
                "{at} internal_ip = \"{}\" は IPv4 アドレスでない",
                f.internal_ip
            )
        })?;
        let Some(net) = nets.iter().find(|n| n.contains(internal_ip)) else {
            bail!(
                "{at} internal_ip = \"{internal_ip}\" が、家の LAN（[lan] address）と XDP で転送するセグメントのネットワークの外にある"
            );
        };
        if let Err(why) = net.host(internal_ip) {
            bail!("{at} internal_ip = \"{internal_ip}\" は使えない（{why}）");
        }
        if let Some((ports, xdp_slots)) = &layout
            && let Err(e) = slot_of(ports, *xdp_slots, f.external_port, false)
        {
            bail!("{at} external_port = {} は使えない：{e}", f.external_port);
        }
        let enabled = f.enabled.unwrap_or(true);
        if out
            .iter()
            .any(|o| o.proto == proto && o.external_port == f.external_port)
        {
            bail!(
                "{at} external_port = {} が、同じ proto のほかの行と重複している",
                f.external_port
            );
        }
        if enabled
            && out.iter().any(|o| {
                o.enabled
                    && o.proto == proto
                    && o.internal_ip == internal_ip
                    && o.internal_port == f.internal_port
            })
        {
            bail!(
                "{at} internal_port = {}：同じ proto・internal_ip・internal_port の行がほかにある（1 つの内側のポートに開放できる外側ポートは 1 つ）",
                f.internal_port
            );
        }
        out.push(PortForward {
            name: f.name,
            proto,
            external_port: f.external_port,
            internal_ip,
            internal_port: f.internal_port,
            enabled,
            iface: net.iface.clone(),
        });
    }
    Ok(out)
}

/// LAN 側の IF と近隣の表への操作。実物（[`HostNeigh`]）と、テスト用で実装する。
pub trait Neigh {
    /// IF の番号と MAC アドレス。
    fn iface(&mut self, name: &str) -> anyhow::Result<(u32, [u8; 6])>;
    /// IF の近隣の表（IPv4 アドレス → MAC アドレス。MAC アドレスが分かっているものだけ）。
    fn table(&mut self, iface: &str) -> anyhow::Result<NeighTable>;
    /// `ip` のアドレス解決（ARP）を起こす。
    fn probe(&mut self, iface: &str, ip: Ipv4Addr);
}

/// 近隣の表の 1 件：MAC アドレスと、確認済みの値かどうか（REACHABLE・DELAY・PROBE・PERMANENT・NOARP）。
/// 確認済みでない値（STALE）は、端末が入れ替わる前の古い値のことがある。
pub type NeighTable = HashMap<Ipv4Addr, ([u8; 6], bool)>;

/// `ip -4 neigh show dev <IF>` の出力から、MAC アドレスが分かっている項目を取り出す。
pub fn parse_neigh(text: &str) -> NeighTable {
    let mut out = HashMap::new();
    for line in text.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        if words.iter().any(|w| *w == "FAILED" || *w == "INCOMPLETE") {
            continue;
        }
        let Some(ip) = words.first().and_then(|w| w.parse().ok()) else {
            continue;
        };
        let mac = words
            .iter()
            .position(|w| *w == "lladdr")
            .and_then(|i| words.get(i + 1))
            .and_then(|w| crate::garp::parse_mac(w));
        if let Some(mac) = mac
            && mac != [0; 6]
        {
            let fresh = words
                .iter()
                .any(|w| matches!(*w, "REACHABLE" | "DELAY" | "PROBE" | "PERMANENT" | "NOARP"));
            out.insert(ip, (mac, fresh));
        }
    }
    out
}

/// この機械の IF と近隣の表。
pub struct HostNeigh;

impl Neigh for HostNeigh {
    fn iface(&mut self, name: &str) -> anyhow::Result<(u32, [u8; 6])> {
        let mac = std::fs::read_to_string(format!("/sys/class/net/{name}/address"))
            .with_context(|| format!("IF {name} の MAC アドレスを読めない"))?;
        let mac = crate::garp::parse_mac(&mac)
            .with_context(|| format!("IF {name} の MAC アドレスの形式"))?;
        Ok((crate::ifindex(name)?, mac))
    }

    fn table(&mut self, iface: &str) -> anyhow::Result<NeighTable> {
        let out = std::process::Command::new("ip")
            .args(["-4", "neigh", "show", "dev", iface])
            .stdin(std::process::Stdio::null())
            .output()
            .context("ip neigh show を実行できない")?;
        if !out.status.success() {
            bail!(
                "ip neigh show dev {iface} が失敗した: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(parse_neigh(&String::from_utf8_lossy(&out.stdout)))
    }

    /// 端末へ、長さ 0 の UDP（宛先ポート 9）を 1 個送る。近隣の表に無ければ、カーネルが ARP を送る。
    /// 外部コマンドは使わない。送れなくても何もしない（次の確認でもう一度試す）。
    fn probe(&mut self, iface: &str, ip: Ipv4Addr) {
        use std::os::fd::AsRawFd as _;
        let Ok(sock) = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else {
            return;
        };
        let _ = sock.set_nonblocking(true);
        // SAFETY: iface は有効なバイト列で、長さを渡している
        unsafe {
            libc::setsockopt(
                sock.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_BINDTODEVICE,
                iface.as_ptr().cast(),
                iface.len() as libc::socklen_t,
            );
        }
        let _ = sock.send_to(&[], (ip, 9));
    }
}

/// 入れてある固定の割り当て 1 件。
#[derive(Debug, Clone)]
struct Pin {
    fwd: PortForward,
    slot: u32,
    /// 開放ごとのカウンター（`PIN_STATS`）の添字
    index: u16,
    ifindex: u32,
    router_mac: [u8; 6],
    /// 次に MAC アドレスを確認する時刻
    next_check: Instant,
    /// 未解決のあいだの、次の確認までの間隔（確認のたびに 2 倍にする）
    backoff: Duration,
}

/// MAC アドレスの確認の間隔：未解決のあいだは 1 秒から 2 倍ずつ延ばし、30 秒まで。解決した後は 30 秒。
const CHECK_UNRESOLVED: Duration = Duration::from_secs(1);
const CHECK_RESOLVED: Duration = Duration::from_secs(30);

/// [`Pins::sync`] の結果。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    /// 入れた開放（記録用の文）
    pub added: Vec<String>,
    /// 外した開放
    pub removed: Vec<String>,
    /// 入れるときに、その slot を使っていた通信を切った数（slot の数）
    pub evicted: u32,
    /// 外側ポートが、いまのポートセット（XDP が使う分）に無いので入れていない開放。
    /// 前回の呼び出しから変わったときだけ Some
    pub skipped: Option<Vec<String>>,
    /// 入れられなかった開放（IF の情報を読めない、表の操作の失敗）。次の呼び出しでやり直す
    pub failed: Vec<String>,
    /// 失敗の内容（最初の 1 件）
    pub error: Option<String>,
    /// 開放する内側の (IP, ポート) が通常の割り当てで使っていた slot。行き方向は消してあり、`NAT_MODE` は
    /// 「片付けの途中」。呼び出した側が、片付け（[`crate::gc::Gc::adopt`]）に渡す
    pub retired: Vec<(Proto, u32)>,
}

impl SyncReport {
    pub fn changed(&self) -> bool {
        !self.added.is_empty() || !self.removed.is_empty()
    }

    fn fail(&mut self, e: impl std::fmt::Display) {
        if self.error.is_none() {
            self.error = Some(format!("{e:#}"));
        }
    }
}

/// 動いている XDP に入れてある、固定の割り当ての一覧。
#[derive(Debug, Default)]
pub struct Pins {
    pins: Vec<Pin>,
    skipped: Vec<String>,
    /// 操作の途中で失敗して、後始末（空きに戻す）が済んでいない slot。次の [`Pins::sync`] でやり直す
    dirty: Vec<(Proto, u32)>,
}

fn eth_of(device: Option<[u8; 6]>, router: [u8; 6]) -> [u8; 12] {
    let mut eth = [0u8; 12];
    if let Some(mac) = device {
        eth[..6].copy_from_slice(&mac);
    }
    eth[6..].copy_from_slice(&router);
    eth
}

/// 追加の候補（表に触れる前に、IF の情報と添字を確保したもの）。
struct Cand {
    fwd: PortForward,
    slot: u32,
    index: u16,
    ifindex: u32,
    router_mac: [u8; 6],
}

impl Cand {
    fn at(&self) -> (Proto, u32) {
        (self.fwd.proto, self.slot)
    }
}

fn push_unique(list: &mut Vec<(Proto, u32)>, at: (Proto, u32)) {
    if !list.contains(&at) {
        list.push(at);
    }
}

impl Pins {
    /// NAT 表をすべて消した後に呼ぶ（入れてあったものは、表と一緒に消えている）。
    pub fn reset(&mut self) {
        self.pins.clear();
        self.dirty.clear();
    }

    /// 設定（`wanted`）と、入れてある固定の割り当てを合わせる。変わっていなければ、表には触れない。
    ///
    /// `ports` は現在のポートセット、`wait` は、処理の途中のパケットが終わるのを待つ関数
    /// （XDP プログラム 1 回の実行時間より十分に長く待つ）。
    ///
    /// 表の操作に失敗しても、エラーでは終わらない：失敗した開放は `failed` に入れ、途中まで触れた slot は
    /// 覚えておいて、次の呼び出しで空きに戻してからやり直す。
    pub fn sync<M: NatMaps, N: Neigh>(
        &mut self,
        maps: &mut M,
        neigh: &mut N,
        wanted: &[PortForward],
        ports: &PortSet,
        mut wait: impl FnMut(),
    ) -> SyncReport {
        let mut report = SyncReport::default();
        let mut want: Vec<(&PortForward, u32)> = Vec::new();
        let mut skipped = Vec::new();
        for f in wanted.iter().filter(|f| f.enabled) {
            match slot_of(ports, maps.slots(), f.external_port, true) {
                Ok(slot) => want.push((f, slot)),
                Err(_) => skipped.push(f.describe()),
            }
        }
        if skipped != self.skipped {
            self.skipped = skipped.clone();
            report.skipped = Some(skipped);
        }

        // 残すもの（名前だけが変わったものは、入れ直さない）と、外すもの
        let mut removed: Vec<Pin> = Vec::new();
        for mut p in std::mem::take(&mut self.pins) {
            match want
                .iter()
                .find(|(f, slot)| *slot == p.slot && f.same_target(&p.fwd))
            {
                Some((f, _)) => {
                    p.fwd.name.clone_from(&f.name);
                    self.pins.push(p);
                }
                None => removed.push(p),
            }
        }
        // 追加の候補。IF の情報と添字は、表に触れる前に確保する（確保できない開放のために、
        // 通信を切ったり待ったりしない）
        let mut cands: Vec<Cand> = Vec::new();
        for (f, slot) in &want {
            if self
                .pins
                .iter()
                .any(|p| p.slot == *slot && f.same_target(&p.fwd))
            {
                continue;
            }
            let index = (0..MAX_PORT_FORWARDS as u16).find(|i| {
                !self.pins.iter().any(|p| p.index == *i) && !cands.iter().any(|c| c.index == *i)
            });
            let Some(index) = index else {
                report.failed.push(f.describe());
                report.fail("ポート開放の数が上限を超えている");
                continue;
            };
            match neigh.iface(&f.iface) {
                Ok((ifindex, router_mac)) => cands.push(Cand {
                    fwd: (*f).clone(),
                    slot: *slot,
                    index,
                    ifindex,
                    router_mac,
                }),
                Err(e) => {
                    report.failed.push(f.describe());
                    report.fail(e);
                }
            }
        }
        // 空きに戻す slot：前回までの後始末の残りと、外す開放
        let mut free: Vec<(Proto, u32)> = std::mem::take(&mut self.dirty);
        for p in &removed {
            push_unique(&mut free, (p.fwd.proto, p.slot));
            report.removed.push(p.fwd.describe());
        }
        if free.is_empty() && cands.is_empty() {
            return report;
        }

        // ---- 前半：新しいパケットが、対象の slot を使わないようにする ----
        let mut freeing: Vec<(Proto, u32)> = Vec::new();
        for &(proto, slot) in &free {
            match begin_release(maps, proto, slot) {
                Ok(()) => freeing.push((proto, slot)),
                Err(e) => {
                    push_unique(&mut self.dirty, (proto, slot));
                    report.fail(e);
                }
            }
        }
        let mut adding: Vec<(Cand, bool)> = Vec::new();
        for c in cands {
            // 後始末が済んでいない slot には入れない（次の呼び出しでやり直す）
            if self.dirty.contains(&c.at()) {
                report.failed.push(c.fwd.describe());
                continue;
            }
            match begin_add(maps, &c.fwd, c.slot, &mut report.retired) {
                Ok(evict) => adding.push((c, evict)),
                Err(e) => {
                    push_unique(&mut self.dirty, c.at());
                    report.failed.push(c.fwd.describe());
                    report.fail(e);
                }
            }
        }
        wait();

        // ---- 後半 ----
        let mut evicting = freeing.clone();
        for (c, evict) in &adding {
            if *evict {
                push_unique(&mut evicting, c.at());
            }
        }
        if let Err(e) = settle(maps, &evicting, &mut wait) {
            // どこまで済んだか分からないので、触れた slot はすべて後始末の対象にする
            for at in evicting {
                push_unique(&mut self.dirty, at);
            }
            for (c, _) in adding {
                push_unique(&mut self.dirty, c.at());
                report.failed.push(c.fwd.describe());
            }
            report.fail(e);
            return report;
        }
        for &(proto, slot) in &freeing {
            // 同じ slot に入れ直す場合は、空きにしない（排他を持ったまま、次の開放を入れる）
            if adding.iter().any(|(c, _)| c.at() == (proto, slot)) {
                continue;
            }
            if let Err(e) = release(maps, proto, slot) {
                push_unique(&mut self.dirty, (proto, slot));
                report.fail(e);
            }
        }
        report.evicted = adding
            .iter()
            .filter(|(c, evict)| *evict && !freeing.contains(&c.at()))
            .count() as u32;
        let mut tables: HashMap<String, NeighTable> = HashMap::new();
        for (c, _) in adding {
            if !tables.contains_key(&c.fwd.iface) {
                tables.insert(
                    c.fwd.iface.clone(),
                    neigh.table(&c.fwd.iface).unwrap_or_default(),
                );
            }
            // 未解決の要素に入れる値は、確認済みでなくてもよい（違っていれば、端末のパケットか次の確認で直る）
            let device = tables[&c.fwd.iface]
                .get(&c.fwd.internal_ip)
                .map(|(mac, _)| *mac);
            if device.is_none() {
                neigh.probe(&c.fwd.iface, c.fwd.internal_ip);
            }
            if let Err(e) = install(maps, &c, device) {
                push_unique(&mut self.dirty, c.at());
                report.failed.push(c.fwd.describe());
                report.fail(e);
                continue;
            }
            report.added.push(c.fwd.describe());
            self.pins.push(Pin {
                next_check: Instant::now()
                    + if device.is_some() {
                        CHECK_RESOLVED
                    } else {
                        CHECK_UNRESOLVED
                    },
                backoff: CHECK_UNRESOLVED,
                fwd: c.fwd,
                slot: c.slot,
                index: c.index,
                ifindex: c.ifindex,
                router_mac: c.router_mac,
            });
        }
        report
    }

    /// 端末の MAC アドレスを確認する。近隣の表の値が要素と違えば、要素を書き直す。近隣の表に無いときは、
    /// 未解決ならアドレス解決を起こし、解決済みなら要素をそのままにする（XDP で転送しているあいだ、
    /// カーネルは端末と通信しないので、近隣の表から消えることがある）。戻り値は、書き直した数。
    ///
    /// 要素が解決済みで、近隣の表の値が確認済みでない（STALE）ときは、書き直さずにアドレス解決を起こす
    /// （XDP が端末のパケットから覚えた値のほうが新しいことがあるため。確認済みになれば、次の確認で書き直す）。
    pub fn refresh<M: NatMaps, N: Neigh>(
        &mut self,
        maps: &mut M,
        neigh: &mut N,
        now: Instant,
    ) -> anyhow::Result<u32> {
        let mut tables: HashMap<String, NeighTable> = HashMap::new();
        let mut updated = 0;
        for p in &mut self.pins {
            if now < p.next_check {
                continue;
            }
            if !tables.contains_key(&p.fwd.iface) {
                let table = neigh.table(&p.fwd.iface).unwrap_or_default();
                tables.insert(p.fwd.iface.clone(), table);
            }
            let mut entry = maps.entry(p.fwd.proto, p.slot)?;
            if entry.mode != MODE_PINNED || entry.owner != p.fwd.key().owner() {
                // 表が外から消された。ここでは何もしない
                p.next_check = now + CHECK_RESOLVED;
                continue;
            }
            match tables[&p.fwd.iface].get(&p.fwd.internal_ip) {
                Some(&(mac, fresh)) => {
                    let eth = eth_of(Some(mac), p.router_mac);
                    if entry.l2_resolved() && entry.eth[..6] != mac && !fresh {
                        neigh.probe(&p.fwd.iface, p.fwd.internal_ip);
                    } else if entry.eth != eth || entry.ifindex != p.ifindex {
                        entry.eth = eth;
                        entry.ifindex = p.ifindex;
                        maps.set_entry(p.fwd.proto, p.slot, entry)?;
                        updated += 1;
                    }
                }
                None if !entry.l2_resolved() => neigh.probe(&p.fwd.iface, p.fwd.internal_ip),
                None => {}
            }
            if entry.l2_resolved() {
                p.next_check = now + CHECK_RESOLVED;
                p.backoff = CHECK_UNRESOLVED;
            } else {
                p.next_check = now + p.backoff;
                p.backoff = (p.backoff * 2).min(CHECK_RESOLVED);
            }
        }
        Ok(updated)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.pins.len()
    }

    #[cfg(test)]
    fn dirty(&self) -> &[(Proto, u32)] {
        &self.dirty
    }
}

/// slot を空きに戻す手順の前半：新しい割り当て・使い回しに使われないようにして、行き方向を消す。
/// 固定の割り当ての要素は、持ち主を外す（戻りのパケットは、表に無いものとして破棄される）。
fn begin_release<M: NatMaps>(maps: &mut M, proto: Proto, slot: u32) -> anyhow::Result<()> {
    maps.mode_set(proto, slot, MODE_RETIRING)?;
    retire_owner(maps, proto, slot)?;
    let mut e = maps.entry(proto, slot)?;
    if e.mode == MODE_PINNED && e.owner != OWNER_FREE {
        e.owner = OWNER_FREE;
        maps.set_entry(proto, slot, e)?;
    }
    Ok(())
}

/// 開放を入れる手順の前半。戻り値は、その slot を使っていた通信を追い出す必要があるかどうか。
fn begin_add<M: NatMaps>(
    maps: &mut M,
    f: &PortForward,
    slot: u32,
    retired: &mut Vec<(Proto, u32)>,
) -> anyhow::Result<bool> {
    // 同じ内側の (IP, ポート) が、通常の割り当てで別の slot を使っていれば、行き方向を外して、
    // その slot を片付けに渡す（期限まで外側ポートを占有させない）
    let key = f.key();
    if let Some(old) = maps.fwd_get(&key)?
        && old != slot
    {
        maps.fwd_remove(&key)?;
        // 持ち主がこの (IP, ポート) の、通常の割り当ての slot だけを片付けに渡す
        let e = maps.entry(f.proto, old)?;
        if e.owner == key.owner() && e.mode != MODE_PINNED {
            maps.mode_set(f.proto, old, MODE_RETIRING)?;
            push_unique(retired, (f.proto, old));
        }
    }
    let claimed = maps.claim_try(f.proto, slot)?;
    if claimed && !maps.entry(f.proto, slot)?.in_use() {
        return Ok(false);
    }
    maps.mode_set(f.proto, slot, MODE_RETIRING)?;
    retire_owner(maps, f.proto, slot)?;
    Ok(true)
}

/// 待った後の後始末：対象の slot の、遅れて現れた持ち主の行き方向と、使い回しの通信を消す。
fn settle<M: NatMaps>(
    maps: &mut M,
    slots: &[(Proto, u32)],
    wait: &mut impl FnMut(),
) -> anyhow::Result<()> {
    if slots.is_empty() {
        return Ok(());
    }
    // 排他を取れなかった slot は、確保の途中だった可能性がある。待った後に持ち主が現れていたら、
    // その行き方向も消して、もう一度待つ
    for _ in 0..3 {
        let mut late = false;
        for &(proto, slot) in slots {
            late |= retire_owner(maps, proto, slot)?;
        }
        if !late {
            break;
        }
        wait();
    }
    for (fkey, fwd) in maps.fwd2_all()? {
        if let Some(proto) = Proto::from_u8(fkey.proto)
            && slots.contains(&(proto, fwd.slot))
        {
            maps.fwd2_remove(&fkey)?;
        }
    }
    for (rkey, _) in maps.rev2_all()? {
        if let Some(proto) = Proto::from_u8(rkey.proto)
            && slots.contains(&(proto, u32::from(rkey.slot)))
        {
            maps.rev2_remove(&rkey)?;
        }
    }
    Ok(())
}

/// slot を空きにする（[`begin_release`] と [`settle`] の後）。
fn release<M: NatMaps>(maps: &mut M, proto: Proto, slot: u32) -> anyhow::Result<()> {
    maps.set_entry(proto, slot, NatEntry::FREE)?;
    maps.mode_remove(proto, slot)?;
    maps.claim_remove(proto, slot)
}

/// 固定の割り当てを入れる（[`begin_add`] と [`settle`] の後）。
fn install<M: NatMaps>(maps: &mut M, c: &Cand, device: Option<[u8; 6]>) -> anyhow::Result<()> {
    let key = c.fwd.key();
    let entry = NatEntry::pinned(&key, eth_of(device, c.router_mac), c.ifindex, c.index);
    maps.pin_reset(c.index)?;
    // 送り先を先に入れ、持ち主は後から入れる（読む側が、前の持ち主の送り先と混ぜないように）
    maps.set_entry(
        c.fwd.proto,
        c.slot,
        NatEntry {
            owner: OWNER_FREE,
            ..entry
        },
    )?;
    maps.mode_set(c.fwd.proto, c.slot, MODE_PINNED)?;
    maps.claim_try(c.fwd.proto, c.slot)?;
    maps.set_entry(c.fwd.proto, c.slot, entry)?;
    maps.fwd_set(&key, c.slot)
}

/// slot の持ち主の行き方向の要素を消す。戻り値は、消したかどうか。
fn retire_owner<M: NatMaps>(maps: &mut M, proto: Proto, slot: u32) -> anyhow::Result<bool> {
    let entry = maps.entry(proto, slot)?;
    if let Some((ip, port)) = NatEntry::inner(entry.owner) {
        let key = NatKey::new(ip, port, proto);
        if maps.fwd_get(&key)? == Some(slot) {
            maps.fwd_remove(&key)?;
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use mapex_common::nat::{MODE_SHARED, Timeouts};

    use super::*;
    use crate::gc::Gc;
    use crate::gc::tests::Mem;

    /// 学習用のルールのポートセット（PSID 167）。XDP が使うのは 224。
    fn ports() -> PortSet {
        PortSet::new(4, 8, 167).unwrap()
    }
    const SLOTS: u32 = 224;
    /// slot 2 のポート
    const EXT: u16 = 4096 + 167 * 16 + 2;

    fn nets() -> Vec<LanNet> {
        vec![
            LanNet {
                address: Ipv4Addr::new(192, 168, 1, 1),
                prefix_len: 24,
                iface: "lan0".into(),
            },
            LanNet {
                address: Ipv4Addr::new(198, 51, 100, 1),
                prefix_len: 30,
                iface: "seg0".into(),
            },
        ]
    }

    fn file(proto: &str, ext: u16, ip: &str, port: u16) -> FilePortForward {
        FilePortForward {
            name: None,
            proto: proto.into(),
            external_port: ext,
            internal_ip: ip.into(),
            internal_port: port,
            enabled: None,
        }
    }

    fn layout() -> Option<(PortSet, u32)> {
        Some((PortSet::new(4, 8, 0).unwrap(), SLOTS))
    }

    fn err(files: Vec<FilePortForward>) -> String {
        format!("{:#}", resolve(files, &nets(), layout()).unwrap_err())
    }

    #[test]
    fn slot_of_checks_range_reserved_and_psid() {
        let p = ports();
        assert_eq!(slot_of(&p, SLOTS, EXT, true), Ok(2));
        assert_eq!(slot_of(&p, SLOTS, 80, true), Err(PortError::BelowMin(4096)));
        // 末尾のブロック（A = 15）は通常経路に残した分
        let last = 15 * 4096 + 167 * 16;
        assert_eq!(slot_of(&p, SLOTS, last, true), Err(PortError::Reserved));
        assert_eq!(slot_of(&p, SLOTS, last - 4096 + 15, true), Ok(223));
        // PSID が違うポート：PSID が分かっているときだけ外れる
        let other = 4096 + 168 * 16 + 2;
        assert_eq!(slot_of(&p, SLOTS, other, true), Err(PortError::NotMine));
        let unknown = PortSet::new(4, 8, 0).unwrap();
        assert_eq!(slot_of(&unknown, SLOTS, other, false), Ok(2));
        assert_eq!(slot_of(&unknown, SLOTS, EXT, false), Ok(2));
        assert_eq!(
            slot_of(&unknown, SLOTS, last, false),
            Err(PortError::Reserved)
        );
    }

    #[test]
    fn resolve_accepts_and_fills_defaults() {
        let mut f = file("tcp", EXT, "192.168.1.10", 8080);
        f.name = Some("web".into());
        let mut g = file("udp", EXT, "198.51.100.2", 53);
        g.enabled = Some(false);
        let v = resolve(vec![f, g], &nets(), layout()).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(
            (v[0].proto, v[0].enabled, v[0].iface.as_str()),
            (Proto::Tcp, true, "lan0")
        );
        assert_eq!(
            (v[1].proto, v[1].enabled, v[1].iface.as_str()),
            (Proto::Udp, false, "seg0")
        );
        assert_eq!(v[0].key(), NatKey::new([192, 168, 1, 10], 8080, Proto::Tcp));
        // 通常経路だけで転送する設定では、外側ポートを検査しない
        assert!(resolve(vec![file("tcp", 80, "192.168.1.10", 80)], &nets(), None).is_ok());
        assert!(resolve(Vec::new(), &nets(), layout()).unwrap().is_empty());
    }

    #[test]
    fn resolve_errors_name_the_key() {
        let ok = || file("tcp", EXT, "192.168.1.10", 8080);
        assert!(
            err(vec![file("icmp", EXT, "192.168.1.10", 1)])
                .contains("[[port_forwards]] の 1 番目 proto")
        );
        assert!(err(vec![file("tcp", 0, "192.168.1.10", 1)]).contains("external_port = 0"));
        assert!(err(vec![file("tcp", EXT, "192.168.1.10", 0)]).contains("internal_port = 0"));
        assert!(err(vec![file("tcp", 80, "192.168.1.10", 80)]).contains("範囲の外"));
        assert!(
            err(vec![file("tcp", 15 * 4096 + 5, "192.168.1.10", 80)]).contains("通常経路に残した")
        );
        for ip in ["192.168.2.10", "203.0.113.10", "x"] {
            assert!(
                err(vec![file("tcp", EXT, ip, 80)]).contains("internal_ip"),
                "{ip}"
            );
        }
        for ip in ["192.168.1.1", "192.168.1.0", "192.168.1.255"] {
            assert!(
                err(vec![file("tcp", EXT, ip, 80)]).contains("使えない"),
                "{ip}"
            );
        }
        // 同じ (proto, external_port)。無効の行も数える
        let mut off = file("tcp", EXT, "192.168.1.11", 80);
        off.enabled = Some(false);
        assert!(err(vec![ok(), off]).contains("重複"));
        // proto が違えば、同じ外側ポートを使える
        assert!(
            resolve(
                vec![ok(), file("udp", EXT, "192.168.1.10", 8080)],
                &nets(),
                layout()
            )
            .is_ok()
        );
        // 同じ内側の (IP, ポート) に 2 つの外側ポート
        assert!(err(vec![ok(), file("tcp", EXT + 1, "192.168.1.10", 8080)]).contains("1 つ"));
        let mut off = file("tcp", EXT + 1, "192.168.1.10", 8080);
        off.enabled = Some(false);
        assert!(resolve(vec![ok(), off], &nets(), layout()).is_ok());
        // 件数
        let many: Vec<_> = (0..33)
            .map(|i| {
                file(
                    "udp",
                    4096 + (i % 16) + 4096 * (i / 16),
                    "192.168.1.10",
                    1000 + i,
                )
            })
            .collect();
        assert!(err(many).contains("32 件まで"));
        let mut long = ok();
        long.name = Some("x".repeat(65));
        assert!(err(vec![long]).contains("name"));
    }

    #[test]
    fn neigh_output_is_parsed() {
        let t = parse_neigh(
            "192.168.1.10 lladdr 02:00:00:00:00:0a REACHABLE\n\
             192.168.1.11 lladdr 02:00:00:00:00:0b STALE\n\
             192.168.1.12  FAILED\n\
             192.168.1.13  INCOMPLETE\n\
             192.168.1.14 lladdr 02:00:00:00:00:0e FAILED\n\
             fe80::1 lladdr 02:00:00:00:00:01 router STALE\n",
        );
        assert_eq!(t.len(), 2);
        // REACHABLE は確認済み、STALE は確認済みでない
        assert_eq!(
            t[&Ipv4Addr::new(192, 168, 1, 10)],
            ([2, 0, 0, 0, 0, 10], true)
        );
        assert_eq!(
            t[&Ipv4Addr::new(192, 168, 1, 11)],
            ([2, 0, 0, 0, 0, 11], false)
        );
    }

    const ROUTER_MAC: [u8; 6] = [2, 0, 0, 0, 0, 1];
    const DEV_MAC: [u8; 6] = [2, 0, 0, 0, 0, 10];

    #[derive(Default)]
    struct FakeNeigh {
        table: HashMap<Ipv4Addr, [u8; 6]>,
        probes: Vec<Ipv4Addr>,
        no_iface: bool,
        /// 近隣の表の値を、確認済みでない（STALE）ものとして返す
        stale: bool,
    }

    impl Neigh for FakeNeigh {
        fn iface(&mut self, name: &str) -> anyhow::Result<(u32, [u8; 6])> {
            if self.no_iface {
                bail!("IF {name} が無い");
            }
            Ok((7, ROUTER_MAC))
        }
        fn table(&mut self, _iface: &str) -> anyhow::Result<NeighTable> {
            Ok(self
                .table
                .iter()
                .map(|(ip, mac)| (*ip, (*mac, !self.stale)))
                .collect())
        }
        fn probe(&mut self, _iface: &str, ip: Ipv4Addr) {
            self.probes.push(ip);
        }
    }

    fn fwd(proto: &str, ext: u16, ip: &str, port: u16) -> PortForward {
        resolve(vec![file(proto, ext, ip, port)], &nets(), layout())
            .unwrap()
            .remove(0)
    }

    const DEV: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 10);

    fn known() -> FakeNeigh {
        FakeNeigh {
            table: HashMap::from([(DEV, DEV_MAC)]),
            ..FakeNeigh::default()
        }
    }

    #[test]
    fn pin_on_a_free_slot_and_remove() {
        let mut m = Mem::new(SLOTS);
        let mut n = known();
        let mut pins = Pins::default();
        let f = fwd("tcp", EXT, "192.168.1.10", 8080);
        let mut waits = 0;
        let r = pins.sync(&mut m, &mut n, std::slice::from_ref(&f), &ports(), || {
            waits += 1
        });
        assert_eq!((r.added.len(), r.removed.len(), r.evicted), (1, 0, 0));
        assert_eq!(r.skipped, None);
        let e = m.entry(Proto::Tcp, 2).unwrap();
        assert_eq!(e.mode, MODE_PINNED);
        assert_eq!(NatEntry::inner(e.owner), Some(([192, 168, 1, 10], 8080)));
        assert_eq!(e.eth, [2, 0, 0, 0, 0, 10, 2, 0, 0, 0, 0, 1]);
        assert_eq!((e.ifindex, e.pin), (7, 0));
        assert_eq!(m.fwd.get(&f.key()), Some(&2));
        assert!(m.claim.contains(&(6, 2)));
        assert_eq!(m.mode.get(&(6, 2)), Some(&MODE_PINNED));
        assert_eq!(m.pin_resets, vec![0]);
        assert!(n.probes.is_empty());

        // 変わっていなければ、何もしない（待たない）
        let before = waits;
        let r = pins.sync(&mut m, &mut n, std::slice::from_ref(&f), &ports(), || {
            waits += 1
        });
        assert_eq!(r, SyncReport::default());
        assert_eq!(waits, before);

        // 片付けは、固定の割り当てに触れない
        let mut gc = Gc::default();
        let t = Timeouts::from_secs(1, 1, 1, 1, 1);
        for now in [1_000_000, 1_000_001, 1_000_002] {
            gc.tick(&mut m, now, &t).unwrap();
        }
        assert_eq!(m.entry(Proto::Tcp, 2).unwrap(), e);
        assert_eq!(m.fwd.get(&f.key()), Some(&2));

        // 外す
        let r = pins.sync(&mut m, &mut n, &[], &ports(), || {});
        assert_eq!((r.added.len(), r.removed.len()), (0, 1));
        assert_eq!(m.entry(Proto::Tcp, 2).unwrap(), NatEntry::FREE);
        assert!(m.fwd.is_empty() && m.claim.is_empty() && m.mode.is_empty());
        assert_eq!(pins.len(), 0);
    }

    #[test]
    fn pin_evicts_only_the_flows_on_that_slot() {
        let mut m = Mem::new(SLOTS);
        // slot 2：持ち主と、使い回しの通信 1 本。slot 3：別の通信（残す）
        let owner = m.insert(Proto::Udp, 2, 5000, 100, 0);
        let (fkey, rkey) = m.share(Proto::Udp, 2, 6000, 54, 100);
        let other = m.insert(Proto::Udp, 3, 5001, 100, 0);
        let (fkey3, rkey3) = m.share(Proto::Udp, 3, 6001, 55, 100);
        let mut n = known();
        let mut pins = Pins::default();
        let f = fwd("udp", EXT, "192.168.1.10", 5353);
        let r = pins.sync(&mut m, &mut n, std::slice::from_ref(&f), &ports(), || {});
        assert_eq!((r.added.len(), r.evicted), (1, 1));
        assert!(!m.fwd.contains_key(&owner));
        assert!(!m.fwd2.contains_key(&fkey) && !m.rev2.contains_key(&rkey));
        let e = m.entry(Proto::Udp, 2).unwrap();
        assert_eq!(
            (e.mode, NatEntry::inner(e.owner)),
            (MODE_PINNED, Some(([192, 168, 1, 10], 5353)))
        );
        assert_eq!(m.mode.get(&(17, 2)), Some(&MODE_PINNED));
        // ほかの slot はそのまま
        assert_eq!(m.fwd.get(&other), Some(&3));
        assert!(m.fwd2.contains_key(&fkey3) && m.rev2.contains_key(&rkey3));
        assert_eq!(m.mode.get(&(17, 3)), Some(&MODE_SHARED));
        // TCP の同じ slot には触れない
        assert_eq!(m.entry(Proto::Tcp, 2).unwrap(), NatEntry::FREE);
    }

    #[test]
    fn pin_while_gc_is_retiring_the_slot() {
        // 片付けが 1 の手順まで進めた slot を固定の割り当てにしても、片付けの 2 の手順で空きにならない
        let mut m = Mem::new(SLOTS);
        m.insert(Proto::Udp, 2, 5000, 100, 0);
        let t = Timeouts::from_secs(10, 10, 10, 10, 10);
        let mut gc = Gc::default();
        assert_eq!(gc.tick(&mut m, 1000, &t).unwrap().expired, 1);
        let mut pins = Pins::default();
        let f = fwd("udp", EXT, "192.168.1.10", 5353);
        pins.sync(
            &mut m,
            &mut known(),
            std::slice::from_ref(&f),
            &ports(),
            || {},
        );
        let e = m.entry(Proto::Udp, 2).unwrap();
        let r = gc.tick(&mut m, 1001, &t).unwrap();
        assert_eq!(r.freed, 0);
        assert_eq!(m.entry(Proto::Udp, 2).unwrap(), e);
        assert!(m.claim.contains(&(17, 2)));
        assert_eq!(m.mode.get(&(17, 2)), Some(&MODE_PINNED));
    }

    #[test]
    fn existing_mapping_of_the_inner_port_moves_to_the_pin() {
        // 開放する内側の (IP, ポート) が、通常の割り当てで別の外側ポートを使っていた
        let mut m = Mem::new(SLOTS);
        let key = m.insert(Proto::Udp, 9, 5353, 100, 0);
        let mut pins = Pins::default();
        let f = fwd("udp", EXT, "192.168.1.10", 5353);
        assert_eq!(f.key(), key);
        let r = pins.sync(
            &mut m,
            &mut known(),
            std::slice::from_ref(&f),
            &ports(),
            || {},
        );
        assert_eq!(m.fwd.get(&key), Some(&2));
        // 前の slot は、片付けに渡す。期限を待たずに、次の巡回で空きになる（行き方向は消さない）
        assert_eq!(r.retired, vec![(Proto::Udp, 9)]);
        assert_eq!(m.mode.get(&(17, 9)), Some(&MODE_RETIRING));
        let t = Timeouts::from_secs(10_000, 10_000, 10_000, 10_000, 10_000);
        let mut gc = Gc::default();
        gc.adopt(&r.retired);
        assert_eq!(gc.tick(&mut m, 101, &t).unwrap().freed, 1);
        assert_eq!(m.entry(Proto::Udp, 9).unwrap(), NatEntry::FREE);
        assert!(!m.claim.contains(&(17, 9)) && !m.mode.contains_key(&(17, 9)));
        assert_eq!(m.fwd.get(&key), Some(&2));
    }

    #[test]
    fn change_of_target_and_port_set() {
        let mut m = Mem::new(SLOTS);
        let mut n = known();
        let mut pins = Pins::default();
        let a = fwd("tcp", EXT, "192.168.1.10", 8080);
        pins.sync(&mut m, &mut n, std::slice::from_ref(&a), &ports(), || {});
        // 同じ外側ポートの宛先を変える：同じ slot に入れ直す
        let b = fwd("tcp", EXT, "192.168.1.10", 9090);
        let r = pins.sync(&mut m, &mut n, std::slice::from_ref(&b), &ports(), || {});
        assert_eq!((r.added.len(), r.removed.len(), r.evicted), (1, 1, 0));
        assert!(!m.fwd.contains_key(&a.key()));
        assert_eq!(m.fwd.get(&b.key()), Some(&2));
        let e = m.entry(Proto::Tcp, 2).unwrap();
        assert_eq!(NatEntry::inner(e.owner), Some(([192, 168, 1, 10], 9090)));
        assert!(m.claim.contains(&(6, 2)));
        assert_eq!(pins.len(), 1);

        // PSID が変わった（プレフィックスの変更）：NAT 表は消されている。外れた開放は入れない
        let mut m = Mem::new(SLOTS);
        pins.reset();
        let other = PortSet::new(4, 8, 168).unwrap();
        let r = pins.sync(&mut m, &mut n, std::slice::from_ref(&b), &other, || {});
        assert!(r.added.is_empty());
        assert_eq!(r.skipped.as_ref().map(Vec::len), Some(1));
        assert!(m.fwd.is_empty() && m.claim.is_empty());
        // 同じ状態が続くあいだは、もう一度は知らせない
        let r = pins.sync(&mut m, &mut n, std::slice::from_ref(&b), &other, || {});
        assert_eq!(r.skipped, None);
        // 元のポートセットに戻れば入り、外れた開放が無くなったことを知らせる
        let r = pins.sync(&mut m, &mut n, std::slice::from_ref(&b), &ports(), || {});
        assert_eq!((r.added.len(), r.skipped), (1, Some(Vec::new())));
    }

    #[test]
    fn disabled_rows_are_not_installed() {
        let mut m = Mem::new(SLOTS);
        let mut pins = Pins::default();
        let mut f = fwd("tcp", EXT, "192.168.1.10", 8080);
        f.enabled = false;
        let r = pins.sync(&mut m, &mut known(), &[f], &ports(), || {});
        assert_eq!(r, SyncReport::default());
        assert!(m.fwd.is_empty());
    }

    #[test]
    fn unresolved_mac_is_probed_and_filled_later() {
        let mut m = Mem::new(SLOTS);
        let mut n = FakeNeigh::default();
        let mut pins = Pins::default();
        let f = fwd("tcp", EXT, "192.168.1.10", 8080);
        pins.sync(&mut m, &mut n, std::slice::from_ref(&f), &ports(), || {});
        let e = m.entry(Proto::Tcp, 2).unwrap();
        assert!(!e.l2_resolved());
        assert_eq!(&e.eth[6..], &ROUTER_MAC);
        assert_eq!(n.probes, vec![DEV]);

        let t0 = Instant::now();
        // 間隔の前は確認しない
        assert_eq!(pins.refresh(&mut m, &mut n, t0).unwrap(), 0);
        assert_eq!(n.probes.len(), 1);
        // 未解決のまま：もう一度アドレス解決を起こす
        let t1 = t0 + Duration::from_secs(2);
        assert_eq!(pins.refresh(&mut m, &mut n, t1).unwrap(), 0);
        assert_eq!(n.probes.len(), 2);
        // 近隣の表に現れた
        n.table.insert(DEV, DEV_MAC);
        let t2 = t1 + Duration::from_secs(2);
        assert_eq!(pins.refresh(&mut m, &mut n, t2).unwrap(), 1);
        let e = m.entry(Proto::Tcp, 2).unwrap();
        assert_eq!(&e.eth[..6], &DEV_MAC);
        assert_eq!(e.mode, MODE_PINNED);
        // 解決した後は、間隔が長くなる。近隣の表から消えても、要素はそのまま
        n.table.clear();
        let t3 = t2 + Duration::from_secs(2);
        assert_eq!(pins.refresh(&mut m, &mut n, t3).unwrap(), 0);
        let t4 = t2 + Duration::from_secs(40);
        assert_eq!(pins.refresh(&mut m, &mut n, t4).unwrap(), 0);
        assert_eq!(&m.entry(Proto::Tcp, 2).unwrap().eth[..6], &DEV_MAC);
        assert_eq!(n.probes.len(), 2);
        // MAC アドレスが変わった（端末の交換）
        n.table.insert(DEV, [2, 0, 0, 0, 0, 99]);
        let t5 = t4 + Duration::from_secs(40);
        assert_eq!(pins.refresh(&mut m, &mut n, t5).unwrap(), 1);
        assert_eq!(m.entry(Proto::Tcp, 2).unwrap().eth[5], 99);
    }

    #[test]
    fn xdp_learned_mac_is_kept() {
        // 端末が外へ送って、XDP が要素に MAC アドレスを入れた。近隣の表に無くても、未解決には戻さない
        let mut m = Mem::new(SLOTS);
        let mut n = FakeNeigh::default();
        let mut pins = Pins::default();
        let f = fwd("tcp", EXT, "192.168.1.10", 8080);
        pins.sync(&mut m, &mut n, std::slice::from_ref(&f), &ports(), || {});
        let mut e = m.entry(Proto::Tcp, 2).unwrap();
        e.eth[..6].copy_from_slice(&DEV_MAC);
        m.set_entry(Proto::Tcp, 2, e).unwrap();
        let t = Instant::now() + Duration::from_secs(2);
        assert_eq!(pins.refresh(&mut m, &mut n, t).unwrap(), 0);
        assert_eq!(m.entry(Proto::Tcp, 2).unwrap(), e);
        assert_eq!(n.probes.len(), 1);
    }

    #[test]
    fn missing_iface_releases_the_slot() {
        let mut m = Mem::new(SLOTS);
        let mut n = FakeNeigh {
            no_iface: true,
            ..FakeNeigh::default()
        };
        let mut pins = Pins::default();
        let f = fwd("tcp", EXT, "192.168.1.10", 8080);
        let r = pins.sync(&mut m, &mut n, std::slice::from_ref(&f), &ports(), || {});
        assert_eq!((r.added.len(), r.failed.len()), (0, 1));
        assert!(r.error.is_some());
        assert_eq!(m.entry(Proto::Tcp, 2).unwrap(), NatEntry::FREE);
        assert!(m.claim.is_empty() && m.mode.is_empty() && m.fwd.is_empty());
        assert_eq!(pins.len(), 0);
    }

    #[test]
    fn missing_iface_does_not_touch_flows() {
        // IF の情報を読めない開放のために、その slot の通信と、端末の同じポートの割り当てを切らない。待ちもしない
        let mut m = Mem::new(SLOTS);
        let owner = m.insert(Proto::Udp, 2, 5000, 100, 0);
        let (fkey, rkey) = m.share(Proto::Udp, 2, 6000, 54, 100);
        let same_port = m.insert(Proto::Udp, 9, 5353, 100, 0);
        let mut n = FakeNeigh {
            no_iface: true,
            ..FakeNeigh::default()
        };
        let mut pins = Pins::default();
        let f = fwd("udp", EXT, "192.168.1.10", 5353);
        let mut waits = 0;
        for _ in 0..3 {
            let r = pins.sync(&mut m, &mut n, std::slice::from_ref(&f), &ports(), || {
                waits += 1
            });
            assert_eq!((r.added.len(), r.failed.len(), r.evicted), (0, 1, 0));
            assert!(r.retired.is_empty());
        }
        assert_eq!(waits, 0);
        assert_eq!(m.fwd.get(&owner), Some(&2));
        assert_eq!(m.fwd.get(&same_port), Some(&9));
        assert!(m.fwd2.contains_key(&fkey) && m.rev2.contains_key(&rkey));
        assert_eq!(m.mode.get(&(17, 2)), Some(&MODE_SHARED));
        assert!(pins.dirty().is_empty());
        // IF が読めるようになれば入る
        n.no_iface = false;
        let r = pins.sync(&mut m, &mut n, std::slice::from_ref(&f), &ports(), || {});
        assert_eq!((r.added.len(), r.failed.len(), r.evicted), (1, 0, 1));
    }

    #[test]
    fn map_errors_are_reported_and_cleaned_up_later() {
        // 表の操作が途中で失敗しても、エラーで終わらない。触れた slot は、次の呼び出しで空きに戻してからやり直す
        for (op, nth) in [
            ("mode_set", 1),
            ("claim_try", 1),
            ("set_entry", 1),
            ("set_entry", 2),
            ("fwd_set", 1),
            ("fwd2_all", 1),
            ("pin_reset", 1),
        ] {
            let mut m = Mem::new(SLOTS);
            // slot 2 は使用中（持ち主と、使い回しの通信）。追い出しの途中で失敗する場合も作る
            m.insert(Proto::Udp, 2, 5000, 100, 0);
            m.share(Proto::Udp, 2, 6000, 54, 100);
            let other = m.insert(Proto::Udp, 3, 5001, 100, 0);
            let mut n = known();
            let mut pins = Pins::default();
            let f = fwd("udp", EXT, "192.168.1.10", 5353);
            m.fail.set(Some((op, nth)));
            let r = pins.sync(&mut m, &mut n, std::slice::from_ref(&f), &ports(), || {});
            assert_eq!((r.added.len(), r.failed.len()), (0, 1), "{op} {nth}");
            assert!(
                r.error.as_deref().is_some_and(|e| e.contains(op)),
                "{op} {nth}: {:?}",
                r.error
            );
            assert_eq!(pins.len(), 0, "{op} {nth}");
            assert_eq!(pins.dirty(), [(Proto::Udp, 2)], "{op} {nth}");
            // 失敗が続くあいだも、エラーで終わらず、ほかの slot には触れない
            m.fail.set(Some(("mode_set", 1)));
            let r = pins.sync(&mut m, &mut n, std::slice::from_ref(&f), &ports(), || {});
            assert_eq!((r.added.len(), r.failed.len()), (0, 1), "{op} {nth}");
            assert_eq!(pins.dirty(), [(Proto::Udp, 2)], "{op} {nth}");
            assert_eq!(m.fwd.get(&other), Some(&3), "{op} {nth}");
            // 失敗しなくなれば、入る
            m.fail.set(None);
            let r = pins.sync(&mut m, &mut n, std::slice::from_ref(&f), &ports(), || {});
            assert_eq!((r.added.len(), r.failed.len()), (1, 0), "{op} {nth}");
            assert!(r.error.is_none() && pins.dirty().is_empty(), "{op} {nth}");
            let e = m.entry(Proto::Udp, 2).unwrap();
            assert_eq!(
                (e.mode, NatEntry::inner(e.owner)),
                (MODE_PINNED, Some(([192, 168, 1, 10], 5353))),
                "{op} {nth}"
            );
            assert_eq!(m.mode.get(&(17, 2)), Some(&MODE_PINNED), "{op} {nth}");
            assert_eq!(m.fwd.get(&f.key()), Some(&2), "{op} {nth}");
            assert!(m.fwd2.is_empty() && m.rev2.is_empty(), "{op} {nth}");
            assert_eq!(m.fwd.get(&other), Some(&3), "{op} {nth}");
        }
    }

    #[test]
    fn failed_pin_is_released_when_the_forward_is_dropped() {
        // 入れる途中で失敗した開放を、設定から外した：触れた slot は空きに戻る（印と排他を残さない）
        let mut m = Mem::new(SLOTS);
        let mut n = known();
        let mut pins = Pins::default();
        let f = fwd("tcp", EXT, "192.168.1.10", 8080);
        m.fail.set(Some(("fwd_set", 1)));
        let r = pins.sync(&mut m, &mut n, std::slice::from_ref(&f), &ports(), || {});
        assert_eq!(r.failed.len(), 1);
        assert_eq!(m.entry(Proto::Tcp, 2).unwrap().mode, MODE_PINNED);
        m.fail.set(None);
        let r = pins.sync(&mut m, &mut n, &[], &ports(), || {});
        assert!(r.failed.is_empty() && r.error.is_none());
        assert_eq!(m.entry(Proto::Tcp, 2).unwrap(), NatEntry::FREE);
        assert!(m.claim.is_empty() && m.mode.is_empty() && m.fwd.is_empty());
        assert!(pins.dirty().is_empty());
    }

    #[test]
    fn failed_removal_is_retried() {
        let mut m = Mem::new(SLOTS);
        let mut n = known();
        let mut pins = Pins::default();
        let f = fwd("tcp", EXT, "192.168.1.10", 8080);
        pins.sync(&mut m, &mut n, std::slice::from_ref(&f), &ports(), || {});
        // 空きに戻す最後の手順（排他を外す）で失敗
        m.fail.set(Some(("claim_remove", 1)));
        let r = pins.sync(&mut m, &mut n, &[], &ports(), || {});
        assert_eq!(r.removed.len(), 1);
        assert!(r.error.is_some());
        assert_eq!(pins.dirty(), [(Proto::Tcp, 2)]);
        assert!(m.claim.contains(&(6, 2)));
        m.fail.set(None);
        let r = pins.sync(&mut m, &mut n, &[], &ports(), || {});
        assert!(r.removed.is_empty() && r.error.is_none());
        assert!(m.claim.is_empty() && m.mode.is_empty() && pins.dirty().is_empty());
        assert_eq!(m.entry(Proto::Tcp, 2).unwrap(), NatEntry::FREE);
    }

    #[test]
    fn rename_does_not_reinstall() {
        let mut m = Mem::new(SLOTS);
        let mut n = known();
        let mut pins = Pins::default();
        let mut f = fwd("tcp", EXT, "192.168.1.10", 8080);
        pins.sync(&mut m, &mut n, std::slice::from_ref(&f), &ports(), || {});
        f.name = Some("web".into());
        let mut waits = 0;
        let r = pins.sync(&mut m, &mut n, std::slice::from_ref(&f), &ports(), || {
            waits += 1
        });
        assert_eq!(r, SyncReport::default());
        assert_eq!((waits, m.pin_resets.len()), (0, 1));
        assert_eq!(pins.len(), 1);
    }

    #[test]
    fn unresolved_checks_back_off() {
        let mut m = Mem::new(SLOTS);
        let mut n = FakeNeigh::default();
        let mut pins = Pins::default();
        let f = fwd("tcp", EXT, "192.168.1.10", 8080);
        pins.sync(&mut m, &mut n, std::slice::from_ref(&f), &ports(), || {});
        // 1 秒ごとに 120 秒：確認の間隔は 1・2・4・8・16・30・30… 秒
        let t0 = Instant::now();
        for s in 1..=120 {
            pins.refresh(&mut m, &mut n, t0 + Duration::from_secs(s))
                .unwrap();
        }
        // 入れたときの 1 回と、1・2・4・8・16・32・62・92 秒の後（時刻の端数で 1 回の差は出る）
        assert!((8..=10).contains(&n.probes.len()), "{}", n.probes.len());
    }

    #[test]
    fn stale_neighbor_does_not_overwrite_a_resolved_mac() {
        let mut m = Mem::new(SLOTS);
        let mut n = known();
        let mut pins = Pins::default();
        let f = fwd("tcp", EXT, "192.168.1.10", 8080);
        pins.sync(&mut m, &mut n, std::slice::from_ref(&f), &ports(), || {});
        // 端末が入れ替わり、XDP が端末のパケットから新しい MAC アドレスを覚えた。近隣の表は古い値のまま（STALE）
        let mut e = m.entry(Proto::Tcp, 2).unwrap();
        e.eth[5] = 99;
        m.set_entry(Proto::Tcp, 2, e).unwrap();
        n.stale = true;
        let t = Instant::now() + Duration::from_secs(40);
        assert_eq!(pins.refresh(&mut m, &mut n, t).unwrap(), 0);
        assert_eq!(m.entry(Proto::Tcp, 2).unwrap().eth[5], 99);
        // 書き直さずに、アドレス解決を起こす
        assert_eq!(n.probes, vec![DEV]);
        // 確認済みの値になれば、書き直す
        n.stale = false;
        let t = t + Duration::from_secs(40);
        assert_eq!(pins.refresh(&mut m, &mut n, t).unwrap(), 1);
        assert_eq!(&m.entry(Proto::Tcp, 2).unwrap().eth[..6], &DEV_MAC);
    }

    #[test]
    fn pin_indexes_are_reused() {
        let mut m = Mem::new(SLOTS);
        let mut n = known();
        let mut pins = Pins::default();
        let a = fwd("tcp", EXT, "192.168.1.10", 8080);
        let b = fwd("udp", EXT + 1, "192.168.1.10", 53);
        pins.sync(&mut m, &mut n, &[a.clone(), b.clone()], &ports(), || {});
        assert_eq!(m.entry(Proto::Tcp, 2).unwrap().pin, 0);
        assert_eq!(m.entry(Proto::Udp, 3).unwrap().pin, 1);
        // a を外して c を入れる：空いた添字を使い、カウンターを 0 に戻す
        let c = fwd("tcp", EXT + 2, "192.168.1.10", 22);
        pins.sync(&mut m, &mut n, &[b, c], &ports(), || {});
        assert_eq!(m.entry(Proto::Tcp, 4).unwrap().pin, 0);
        assert_eq!(m.entry(Proto::Udp, 3).unwrap().pin, 1);
        assert_eq!(m.pin_resets, vec![0, 1, 0]);
    }
}
