#![no_std]
#![no_main]

use aya_ebpf::{
    bindings::xdp_action,
    helpers::{
        bpf_redirect, bpf_xdp_adjust_head,
        generated::{bpf_ktime_get_coarse_ns, bpf_loop},
    },
    macros::{map, raw_tracepoint, xdp},
    maps::{Array, CpuMap, HashMap, PerCpuArray, ProgramArray},
    programs::{RawTracePointContext, XdpContext},
};
use mapex_common::nat::{
    Conn, DpConfig, FLAG_ESTABLISHED, FLAG_FIN_IN, FLAG_FIN_OUT, FLAG_RST, FlowKey, Fwd2,
    MAX_PORT_FORWARDS, MODE_MULTI, MODE_ORPHAN, MODE_PINNED, MODE_SHARED, MODE_SINGLE, NatEntry,
    NatKey, OWNER_FREE, PinStat, Proto, RevKey, Stat, WanL2, time_units,
};
use mapex_common::nat::{MAX_RACE_RETRY, MAX_WAN_SPREAD_CPUS, wan_spread_index};
use mapex_common::packet::{Packet, PacketMut};
use mapex_common::xlat::{
    Dir, ETH_LEN, ETHERTYPE_IPV4, IPV6_LEN, LAN_IP_OFF, LAN_L4_OFF, LanFlow, LanVerdict, TCP_ACK,
    TCP_FIN, TCP_RST, TCP_SYN, WAN_IP_OFF, WAN_L4_OFF, WanFlow, WanVerdict, clamp_tcp_mss,
    classify_lan, classify_wan, rewrite_icmp_error, rewrite_l4, write_tunnel_header,
};

/// bpf_map_update_elem のフラグ：キーが無いときだけ追加する。
const BPF_NOEXIST: u64 = 1;

/// 空き slot を探す回数の上限。XDP が使う slot がこれより多い場合は、探し始めの位置から
/// この個数だけを調べる。
const MAX_PROBE: u32 = 256;

/// 何もしない XDP プログラム。すべて通常経路へ渡す。
///
/// XDP_REDIRECT の送り先の IF にも XDP プログラムが要る場合がある（veth では相手側の IF、
/// ixgbe では送り先の NIC）。転送用のプログラムを載せない IF にこれを載せる。
#[xdp]
pub fn dummy(_ctx: XdpContext) -> u32 {
    xdp_action::XDP_PASS
}

/// データプレーンの設定（要素は 1 つ）。制御プレーンが書き込む。
#[map]
static CONFIG: Array<DpConfig> = Array::with_max_entries(1, 0);

/// カウンター。添字は [`Stat`]。
#[map]
static STATS: PerCpuArray<u64> = PerCpuArray::with_max_entries(Stat::COUNT, 0);

/// WAN 側へ送るときの Ethernet ヘッダー。wan_ingress が学習し、lan_ingress が使う。
#[map]
static WAN_L2: Array<WanL2> = Array::with_max_entries(1, 0);

// NAT 表。大きさは制御プレーンがロード時に、XDP が使う slot の数に合わせて決める
// （ここに書いた値は既定値）。
/// 戻り方向（slot → 内側）。プロトコルごと。
#[map]
static NAT_TCP: Array<NatEntry> = Array::with_max_entries(1024, 0);
#[map]
static NAT_UDP: Array<NatEntry> = Array::with_max_entries(1024, 0);
#[map]
static NAT_ICMP: Array<NatEntry> = Array::with_max_entries(1024, 0);
/// 行き方向（内側 → slot）。
#[map]
static NAT_FWD: HashMap<NatKey, u32> = HashMap::with_max_entries(3072, 0);
/// slot の確保の排他。キーは `プロトコル << 16 | slot`。
#[map]
static NAT_CLAIM: HashMap<u32, u8> = HashMap::with_max_entries(3072, 0);

/// slot の使い回しの状態。キーは NAT_CLAIM と同じ、値は `MODE_*`。
/// SINGLE の slot を MULTI にするか SHARED にするかは、ここへの「無ければ追加」で 1 回だけ決まる。
#[map]
static NAT_MODE: HashMap<u32, u16> = HashMap::with_max_entries(3072, 0);
/// 使い回しの通信の行き方向（内側・相手 → slot）。
#[map]
static NAT_FWD2: HashMap<FlowKey, Fwd2> = HashMap::with_max_entries(4096, 0);
/// 使い回しの通信の戻り方向（相手・slot → 内側）。
#[map]
static NAT_REV2: HashMap<RevKey, Conn> = HashMap::with_max_entries(4096, 0);

/// 固定の割り当て（ポート開放）ごとのカウンター。添字は [`NatEntry::pin`]。
#[map]
static PIN_STATS: PerCpuArray<PinStat> = PerCpuArray::with_max_entries(MAX_PORT_FORWARDS as u32, 0);

/// lan_ingress から移る先のプログラム。添字は `TAIL_*`。制御プレーンがロード時に入れる。
///
/// slot を探すループは検証器が調べる命令数が多いので、プログラムを分けている
/// （1 つのプログラムに 2 つのループを入れると、命令数の上限 100 万を超えた）。
#[map]
static LAN_TAIL: ProgramArray = ProgramArray::with_max_entries(3, 0);
/// `LAN_TAIL` の添字：空き slot を確保する（`lan_alloc`）。
const TAIL_ALLOC: u32 = 0;
/// `LAN_TAIL` の添字：使用中の外側ポートを使い回す（`lan_share`）。
const TAIL_SHARE: u32 = 1;
/// `LAN_TAIL` の添字：割り当てが重なったときに、表を引くところからやり直す（`lan_retry`）。
const TAIL_RETRY: u32 = 2;

/// 割り当てのやり直しの状態（CPU ごと。1 個のパケットの処理のあいだだけ使う）。
///
/// XDP の処理は、移った先のプログラムを含めて 1 個の CPU で続けて動くので、CPU ごとの要素で
/// プログラムの間の受け渡しができる。`lan_ingress` が最初に別のプログラムへ移る前に初期化する。
#[repr(C)]
#[derive(Clone, Copy)]
struct Retry {
    /// このパケットでやり直した回数。
    tries: u32,
    /// 使い回しの slot を探し始める位置。`RETRY_NO_START` なら指定なし。
    start: u32,
}
const RETRY_NO_START: u32 = u32::MAX;
#[map]
static LAN_RETRY: PerCpuArray<Retry> = PerCpuArray::with_max_entries(1, 0);

/// 割り当てが別の CPU や片付けと重なった。パケットは破棄せず、表を引くところからやり直す
/// （`lan_retry` へ移る）。重なった相手が同じ通信を登録していれば、やり直しでその要素が見つかる。
/// 相手が別の通信なら、別の slot を探す。上限（`MAX_RACE_RETRY`）を超えたら破棄する。
#[inline(always)]
fn race_retry(ctx: &XdpContext, start: u32) -> u32 {
    let Some(r) = LAN_RETRY.get_ptr_mut(0) else {
        return drop(Stat::LanDropError);
    };
    // SAFETY: r は、この CPU の要素を指す
    unsafe {
        if (*r).tries >= MAX_RACE_RETRY {
            return drop(Stat::LanDropRace);
        }
        (*r).tries += 1;
        (*r).start = start;
    }
    count(Stat::LanRaceRetry);
    // SAFETY: ctx は XDP プログラムに渡されたもの。成功すると戻らない
    unsafe { LAN_TAIL.tail_call(ctx, TAIL_RETRY) };
    drop(Stat::LanDropError)
}

/// XDP のパケット。`data`〜`data_end` の範囲を確認してから参照を返す。
struct XdpPacket {
    data: usize,
    end: usize,
}

impl XdpPacket {
    #[inline(always)]
    fn new(ctx: &XdpContext) -> Self {
        Self {
            data: ctx.data(),
            end: ctx.data_end(),
        }
    }
}

impl Packet for XdpPacket {
    #[inline(always)]
    fn bytes<const N: usize>(&self, off: usize) -> Option<&[u8; N]> {
        let start = self.data + off;
        if start + N > self.end {
            return None;
        }
        // SAFETY: start から N バイトがパケットの範囲内にあることを直前で確認した
        Some(unsafe { &*(start as *const [u8; N]) })
    }
}

impl PacketMut for XdpPacket {
    #[inline(always)]
    fn bytes_mut<const N: usize>(&mut self, off: usize) -> Option<&mut [u8; N]> {
        let start = self.data + off;
        if start + N > self.end {
            return None;
        }
        // SAFETY: 同上。XDP のパケットは書き込める
        Some(unsafe { &mut *(start as *mut [u8; N]) })
    }
}

#[inline(always)]
fn count(stat: Stat) {
    if let Some(c) = STATS.get_ptr_mut(stat as u32) {
        // SAFETY: per-CPU のマップなので、同じ値を他の CPU と同時に書くことはない
        unsafe { *c += 1 };
    }
}

#[inline(always)]
fn pass(stat: Stat) -> u32 {
    count(stat);
    xdp_action::XDP_PASS
}

#[inline(always)]
fn drop(stat: Stat) -> u32 {
    count(stat);
    xdp_action::XDP_DROP
}

#[inline(always)]
fn table(proto: Proto) -> &'static Array<NatEntry> {
    match proto {
        Proto::Tcp => &NAT_TCP,
        Proto::Udp => &NAT_UDP,
        Proto::Icmp => &NAT_ICMP,
    }
}

#[inline(always)]
fn now() -> u32 {
    // 粗い時刻（CLOCK_MONOTONIC_COARSE。タイマーの割り込みごとに進む）を読む。表の時刻の単位は約 1 秒
    // なので、これで足りる。bpf_ktime_get_ns() はパケットごとに TSC を読むので使わない。
    // 制御プレーンが読む CLOCK_MONOTONIC と同じ基準で、遅れはタイマーの割り込み 1 回分まで。
    // カーネル 5.11 以降。
    // SAFETY: 引数の無いヘルパー
    time_units(unsafe { bpf_ktime_get_coarse_ns() })
}

#[inline(always)]
fn eth_eq(a: &[u8; 12], b: &[u8; 12]) -> bool {
    let w0 = |x: &[u8; 12]| u64::from_ne_bytes([x[0], x[1], x[2], x[3], x[4], x[5], x[6], x[7]]);
    let w1 = |x: &[u8; 12]| u32::from_ne_bytes([x[8], x[9], x[10], x[11]]);
    w0(a) == w0(b) && w1(a) == w1(b)
}

/// slot を確保できなかった理由。
enum AllocError {
    /// 配列に空きが無い。
    Full,
    /// 破棄する（カウンターの番号）。
    Drop(Stat),
    /// 同じ通信を別の CPU が先に登録した。表を引くところからやり直す。
    Retry,
}

/// 使い回しの割り当てができなかった理由。
enum ShareError {
    /// 破棄する（カウンターの番号）。
    Drop(Stat),
    /// 別の CPU や片付けと重なった。この位置から slot を探し直す。
    Retry(u32),
}

/// 空き slot を確保して、行き方向の表に登録する。
///
/// 1. 探し始めの位置から順に、戻り方向の表の `owner` が空きの slot を探す
/// 2. `NAT_CLAIM` に `(プロトコル, slot)` を「無ければ追加」で入れる。成功するのは 1 つの CPU だけ
/// 3. 戻り方向の要素を書く（`owner` は最後に 1 回の書き込みで入れる）
/// 4. 行き方向の表に「無ければ追加」で入れる。同じ通信を別の CPU が先に登録していたら、
///    確保した slot を返して、やり直す（やり直しで、先に登録された slot が見つかる）
///
/// 2 で別の通信と同じ slot が重なったときは、次の slot へ進む（破棄もやり直しも無い）。
#[inline(always)]
fn alloc(
    cfg: &DpConfig,
    key: &NatKey,
    fkey: &FlowKey,
    proto: Proto,
    eth: &[u8; 12],
    ifindex: u32,
) -> Result<u32, AllocError> {
    let n = cfg.xdp_slots;
    if n == 0 {
        return Err(AllocError::Full);
    }
    let table = table(proto);
    let start = key.probe_hash() % n;
    let mut i = 0;
    while i < MAX_PROBE && i < n {
        // 位置は毎回 start + i から計算する。位置を変数に持って 1 ずつ進め、末尾で 0 に戻す
        // 書き方は、検証器が調べる状態が回数の 2 乗で増えて命令数の上限を超えた
        let this = (start + i) % n;
        i += 1;
        let Some(e) = table.get_ptr_mut(this) else {
            return Err(AllocError::Drop(Stat::LanDropError));
        };
        // SAFETY: e はマップの要素を指す。owner は 64 ビットの 1 回の読み書きで扱う
        if unsafe { (*e).owner } != OWNER_FREE {
            continue;
        }
        let claim = ((proto as u32) << 16) | this;
        // 持ち主のいない使い回し中の slot は owner が空きだが、確保の排他が残っているのでここで外れる
        if NAT_CLAIM.insert(&claim, &1, BPF_NOEXIST).is_err() {
            continue;
        }
        // ここからは、この slot を書けるのはこの CPU だけ
        unsafe {
            (*e).eth = *eth;
            (*e).ifindex = ifindex;
            (*e).last_seen = now();
            (*e).flags = 0;
            (*e).mode = MODE_SINGLE;
            (*e).remote_ip = fkey.remote_ip;
            (*e).remote_port = fkey.remote_port;
            (*e).owner = key.owner();
        }
        if NAT_FWD.insert(key, &this, BPF_NOEXIST).is_err() {
            unsafe { (*e).owner = OWNER_FREE };
            let _ = NAT_CLAIM.remove(&claim);
            return Err(AllocError::Retry);
        }
        count(match proto {
            Proto::Tcp => Stat::LanNewTcp,
            Proto::Udp => Stat::LanNewUdp,
            Proto::Icmp => Stat::LanNewIcmp,
        });
        return Ok(this);
    }
    Err(AllocError::Full)
}

/// [`share_scan`] に渡す値。
#[repr(C)]
struct ShareScan {
    /// 相手とプロトコル（`slot` は調べるたびに書き換える）。
    rkey: RevKey,
    /// 調べ始める slot。
    start: u32,
    /// XDP が使う slot の数。
    n: u32,
    /// 見つけた slot。見つからなければ `n` のまま。
    found: u32,
}

/// 使い回せる slot を探すループの 1 回分（`bpf_loop` のコールバック）。表は読むだけ。
/// 0 を返すと次へ進み、1 を返すと終わる。
///
/// 通常のループで書くと、検証器が回数の分だけ後続の処理を調べ直して命令数の上限を超えた。
/// `bpf_loop`（カーネル 5.17 以降）では、この関数を 1 回調べるだけで済む。
#[inline(never)]
unsafe extern "C" fn share_scan(index: u32, ctx: *mut core::ffi::c_void) -> i64 {
    // SAFETY: ctx は alloc_shared が渡した ShareScan
    let scan = unsafe { &mut *ctx.cast::<ShareScan>() };
    if scan.n == 0 {
        return 1;
    }
    let this = (scan.start + index) % scan.n;
    let table = match scan.rkey.proto {
        6 => &NAT_TCP,
        17 => &NAT_UDP,
        _ => &NAT_ICMP,
    };
    let Some(e) = table.get(this) else {
        return 1;
    };
    if e.owner == OWNER_FREE {
        if e.mode != MODE_ORPHAN {
            return 0;
        }
    } else if (e.mode != MODE_SINGLE && e.mode != MODE_SHARED)
        || e.is_first_remote(scan.rkey.remote_ip, scan.rkey.remote_port)
    {
        // MULTI と固定の割り当て（PINNED）は使い回さない。持ち主が同じ相手と通信している
        // 外側ポートも使えない
        return 0;
    }
    scan.rkey.slot = this as u16;
    // SAFETY: 値は読まない
    if unsafe { NAT_REV2.get(&scan.rkey) }.is_some() {
        return 0;
    }
    scan.found = this;
    1
}

/// 使用中の外側ポートを、相手が違う通信として使い回す。
///
/// `start` から順に、次の条件を満たす最初の slot を選ぶ（ここまでは読むだけ）。
///
/// - 持ち主が最初の相手にだけ送っている（SINGLE）か、すでに使い回し中（SHARED・ORPHAN）
/// - 持ち主の最初の相手が、この通信の相手と違う
/// - 同じ相手との使い回しの通信が、その外側ポートをまだ使っていない
///
/// 選んだ slot に対して：
///
/// 1. `NAT_MODE` に SHARED を「無ければ追加」で入れ、値が SHARED であることを確認する。
///    持ち主が先に MULTI を入れていたら（2 つ目の相手へ送り始めていたら）使わない
/// 2. 要素の `mode` を SHARED にする（戻りのパケットが使い回しの表を引くようになる）
/// 3. 戻り方向の表に `(相手, slot)` を「無ければ追加」で入れる。同じ外側ポートを同じ相手との
///    2 つの通信に渡すことはない
/// 4. 入れた後で `NAT_MODE` が SHARED のままであることを確認する。片付けの途中（RETIRING）に
///    なっていたら取り消す
/// 5. 行き方向の表に入れる
///
/// 1・3・4・5 で別の CPU や片付けと重なったときは、やり直す（[`race_retry`]）。重なった相手が
/// 同じ通信なら、やり直しで使い回しの表にその通信が見つかる。別の通信なら、次の slot から探し直す。
#[inline(always)]
fn alloc_shared(
    cfg: &DpConfig,
    key: &NatKey,
    fkey: &FlowKey,
    proto: Proto,
    eth: &[u8; 12],
    ifindex: u32,
    start: u32,
) -> Result<u32, ShareError> {
    let full = ShareError::Drop(match proto {
        Proto::Tcp => Stat::LanDropFullTcp,
        Proto::Udp => Stat::LanDropFullUdp,
        Proto::Icmp => Stat::LanDropFullIcmp,
    });
    let n = cfg.xdp_slots;
    if n == 0 {
        return Err(full);
    }
    let table = table(proto);
    let mut scan = ShareScan {
        rkey: fkey.rev(0),
        start: start % n,
        n,
        found: n,
    };
    let loops = if n < MAX_PROBE { n } else { MAX_PROBE };
    // SAFETY: share_scan は bpf_loop のコールバックの形の関数で、scan はこの呼び出しのあいだ有効
    unsafe {
        bpf_loop(
            loops,
            share_scan as *mut core::ffi::c_void,
            (&raw mut scan).cast(),
            0,
        );
    }
    let found = scan.found;
    if found >= n {
        return Err(full);
    }

    let Some(e) = table.get_ptr_mut(found) else {
        return Err(ShareError::Drop(Stat::LanDropError));
    };
    let again = ShareError::Retry(found + 1);
    // SAFETY: e はマップの要素を指す
    let (owner, mode) = unsafe { ((*e).owner, (*e).mode) };
    let claim = ((proto as u32) << 16) | found;
    if owner != OWNER_FREE {
        let _ = NAT_MODE.insert(&claim, &MODE_SHARED, BPF_NOEXIST);
    }
    // SAFETY: 値は u16 で、読むだけ
    match unsafe { NAT_MODE.get(&claim) } {
        Some(&MODE_SHARED) => {}
        Some(&MODE_MULTI) => {
            // 持ち主が先に 2 つ目の相手へ送り始めた。次からこの slot を選ばないようにする
            unsafe { (*e).mode = MODE_MULTI };
            return Err(again);
        }
        _ => return Err(again),
    }
    if mode == MODE_SINGLE {
        unsafe { (*e).mode = MODE_SHARED };
    }
    let rkey = fkey.rev(found);
    let conn = Conn {
        ip: key.ip,
        port: key.port,
        flags: 0,
        eth: *eth,
        ifindex,
    };
    if NAT_REV2.insert(&rkey, &conn, BPF_NOEXIST).is_err() {
        return Err(again);
    }
    // 入れた後で確認する（片付けとの順序は crates/mapex/src/gc.rs を参照）
    let shared = matches!(unsafe { NAT_MODE.get(&claim) }, Some(&MODE_SHARED));
    if !shared || unsafe { (*e).owner } != owner {
        let _ = NAT_REV2.remove(&rkey);
        return Err(again);
    }
    let fwd = Fwd2 {
        slot: found,
        last_seen: now(),
        flags: 0,
        pad: 0,
    };
    if NAT_FWD2.insert(fkey, &fwd, BPF_NOEXIST).is_err() {
        // 同じ通信を別の CPU が先に登録した。やり直しで、その要素が見つかる
        let _ = NAT_REV2.remove(&rkey);
        return Err(again);
    }
    count(match proto {
        Proto::Tcp => Stat::LanNewSharedTcp,
        Proto::Udp => Stat::LanNewSharedUdp,
        Proto::Icmp => Stat::LanNewSharedIcmp,
    });
    Ok(found)
}

/// 使い回しの通信の、LAN 側で見た状態を記録する（変わったときだけ書く）。
#[inline(always)]
fn touch_shared(f: *mut Fwd2, tcp_flags: u8, syn: bool) {
    // SAFETY: f はマップの要素を指す
    unsafe {
        let t = now();
        if (*f).last_seen != t {
            (*f).last_seen = t;
        }
        let mut flags = (*f).flags;
        if syn {
            flags = 0;
        }
        if tcp_flags & TCP_FIN != 0 {
            flags |= FLAG_FIN_OUT;
        }
        if tcp_flags & TCP_RST != 0 {
            flags |= FLAG_RST;
        }
        if (*f).flags != flags {
            (*f).flags = flags;
        }
    }
}

/// LAN から届いた NAT の対象のパケットと、処理に使う値。
struct LanPacket {
    cfg: &'static DpConfig,
    flow: LanFlow,
    key: NatKey,
    fkey: FlowKey,
    /// TCP の SYN（ACK なし）。
    syn: bool,
    /// WAN 側へ送るときの Ethernet ヘッダー。
    wan_eth: [u8; 12],
    /// 戻り方向で使う Ethernet ヘッダー（宛先 = 端末、送信元 = ルーターの LAN 側）。
    lan_eth: [u8; 12],
    ifindex: u32,
}

/// LAN から届いたパケットを判定する。NAT の対象でなければ、返す XDP の結果を `Err` で返す。
/// `lan_ingress` と、そこから移る `lan_alloc`・`lan_share` が同じ判定を行う。
#[inline(always)]
fn lan_packet(ctx: &XdpContext) -> Result<LanPacket, u32> {
    let Some(cfg) = CONFIG.get(0) else {
        return Err(xdp_action::XDP_PASS);
    };
    let pkt = XdpPacket::new(ctx);
    let flow: LanFlow = match classify_lan(&pkt, cfg) {
        LanVerdict::Pass(stat) => return Err(pass(stat)),
        LanVerdict::Drop(stat) => return Err(drop(stat)),
        LanVerdict::Nat(flow) => flow,
    };
    // WAN 側の MAC アドレスを学習するまでは、通常経路に任せる
    let wan_eth = match WAN_L2.get(0) {
        Some(l2) if l2.valid != 0 => l2.eth,
        _ => return Err(pass(Stat::LanPassNoWanL2)),
    };
    let Some(h) = pkt.bytes::<12>(0) else {
        return Err(drop(Stat::LanDropError));
    };
    let lan_eth = [
        h[6], h[7], h[8], h[9], h[10], h[11], h[0], h[1], h[2], h[3], h[4], h[5],
    ];
    let key = NatKey::new(flow.src, flow.port, flow.proto);
    Ok(LanPacket {
        cfg,
        flow,
        key,
        fkey: FlowKey::new(&key, flow.dst, flow.dport),
        syn: flow.tcp_flags & (TCP_SYN | TCP_ACK) == TCP_SYN,
        wan_eth,
        lan_eth,
        // SAFETY: ctx は XDP プログラムに渡されたもの
        ifindex: unsafe { (*ctx.ctx).ingress_ifindex },
    })
}

/// 外側ポートが決まった後の処理：MSS・送信元の書き換え、IPv6 ヘッダーの追加、WAN へ REDIRECT。
/// `stat` は処理した数を数えるカウンター（配列の通信か、使い回しの通信か）。
#[inline(always)]
fn lan_send(ctx: &XdpContext, p: &LanPacket, slot: u32, stat: Stat) -> u32 {
    let (cfg, flow) = (p.cfg, &p.flow);
    let Some(ext_port) = cfg.ports.port(slot) else {
        return drop(Stat::LanDropError);
    };
    let mut pkt = XdpPacket::new(ctx);
    if flow.tcp_flags & TCP_SYN != 0 && cfg.mss != 0 && clamp_tcp_mss(&mut pkt, LAN_L4_OFF, cfg.mss)
    {
        count(Stat::LanMssClamped);
    }
    if !rewrite_l4(
        &mut pkt,
        LAN_IP_OFF,
        Dir::Src,
        flow.proto,
        cfg.ipv4,
        ext_port,
    ) {
        return drop(Stat::LanDropError);
    }

    // 先頭を IPv6 ヘッダーの分だけ前へ広げ、Ethernet + IPv6 ヘッダーを書く
    // SAFETY: ctx は XDP プログラムに渡されたもの
    if unsafe { bpf_xdp_adjust_head(ctx.ctx, -(IPV6_LEN as i32)) } != 0 {
        return drop(Stat::LanDropError);
    }
    let mut pkt = XdpPacket::new(ctx);
    let Some(h) = pkt.bytes_mut::<WAN_IP_OFF>(0) else {
        return drop(Stat::LanDropError);
    };
    write_tunnel_header(h, &p.wan_eth, cfg, flow.total_len);

    count(stat);
    // SAFETY: 引数は整数だけ
    unsafe { bpf_redirect(cfg.wan_ifindex, 0) as u32 }
}

/// LAN からの受信。IPv4 の TCP・UDP・ICMP echo を NAT して IPv6 ヘッダーを付け、WAN へ REDIRECT する。
///
/// 外側ポートの決め方：
///
/// 1. 行き方向の表（内側 → slot）にあり、相手が持ち主の最初の相手なら、その slot（配列の通信）
/// 2. 相手が違うとき：使い回しの表にあればその slot。無ければ、slot が使い回されていない限り
///    持ち主の slot をそのまま使う（EIM。この時点で、その slot は使い回しの対象から外れる）
/// 3. どちらにも無ければ、空き slot を確保する（`lan_alloc`。TCP は SYN のときだけ）
/// 4. 空きが無ければ、相手が違う通信が使っている外側ポートを使い回す（`lan_share`）
/// 5. それもできなければ破棄する
#[xdp]
pub fn lan_ingress(ctx: XdpContext) -> u32 {
    lan_body(&ctx, true)
}

/// `lan_alloc`・`lan_share` の続き：割り当てが別の CPU や片付けと重なったときに、表を引くところから
/// やり直す。処理は `lan_ingress` と同じ（やり直しの状態を初期化しない点だけが違う）。
#[xdp]
pub fn lan_retry(ctx: XdpContext) -> u32 {
    lan_body(&ctx, false)
}

#[inline(always)]
fn lan_body(ctx: &XdpContext, first: bool) -> u32 {
    let p = match lan_packet(ctx) {
        Ok(p) => p,
        Err(action) => return action,
    };
    let flow = &p.flow;

    // SAFETY: 値は u32 で、読むだけ
    let next = match unsafe { NAT_FWD.get(&p.key) } {
        Some(&slot) => {
            let Some(e) = table(flow.proto).get_ptr_mut(slot) else {
                return drop(Stat::LanDropError);
            };
            // SAFETY: e はマップの要素を指す
            if unsafe { (*e).owner } != p.key.owner() {
                return drop(Stat::LanDropError);
            }
            let first_remote = unsafe { (*e).is_first_remote(flow.dst, flow.dport) };
            // 固定の割り当て（ポート開放）の内側の (IP, ポート) からの通信は、相手を問わず同じ外側ポートを使う
            let pinned = unsafe { (*e).mode } == MODE_PINNED;
            if pinned {
                if let Some(s) = PIN_STATS.get_ptr_mut(unsafe { (*e).pin } as u32) {
                    // SAFETY: per-CPU のマップ
                    unsafe { (*s).out_packets += 1 };
                }
            }
            let mut array = first_remote || pinned;
            if !array {
                if let Some(f) = NAT_FWD2.get_ptr_mut(&p.fkey) {
                    // 配列に空きが無かったあいだに、使い回しで割り当てた通信
                    touch_shared(f, flow.tcp_flags, p.syn);
                    return lan_send(ctx, &p, unsafe { (*f).slot }, Stat::LanNatShared);
                }
                // 持ち主が 2 つ目の相手へ送る。使い回されていなければ、同じ外側ポートを使う（EIM）
                let claim = ((flow.proto as u32) << 16) | slot;
                let mode = unsafe { (*e).mode };
                array = mode == MODE_MULTI
                    || (mode == MODE_SINGLE
                        && (NAT_MODE.insert(&claim, &MODE_MULTI, BPF_NOEXIST).is_ok()
                            || matches!(unsafe { NAT_MODE.get(&claim) }, Some(&MODE_MULTI))));
                if array && mode != MODE_MULTI {
                    unsafe { (*e).mode = MODE_MULTI };
                }
            }
            if array {
                // 最終利用時刻・端末の MAC アドレス・TCP の状態を記録する（変わったときだけ書く）
                // SAFETY: e はマップの要素を指す
                unsafe {
                    let t = now();
                    if (*e).last_seen != t {
                        (*e).last_seen = t;
                    }
                    if !eth_eq(&(*e).eth, &p.lan_eth) {
                        (*e).eth = p.lan_eth;
                    }
                    if (*e).ifindex != p.ifindex {
                        (*e).ifindex = p.ifindex;
                    }
                    if flow.proto == Proto::Tcp {
                        let mut flags = (*e).flags;
                        if p.syn {
                            // 同じ内側ポートからの新しい接続
                            flags = 0;
                        }
                        // FIN・RST は、最初の相手へ送ったものだけを記録する。送っていない相手から届いた
                        // パケット（配列の通信では端末まで通す）に端末が RST を返すことがあり、それで
                        // 最初の相手との通信を「終了後」の扱いにしないため（wan_body の説明も参照）
                        if first_remote {
                            if flow.tcp_flags & TCP_FIN != 0 {
                                flags |= FLAG_FIN_OUT;
                            }
                            if flow.tcp_flags & TCP_RST != 0 {
                                flags |= FLAG_RST;
                            }
                        }
                        if (*e).flags != flags {
                            (*e).flags = flags;
                        }
                    }
                }
                return lan_send(ctx, &p, slot, Stat::LanNat);
            }
            // 使い回し中の slot の持ち主が、別の相手へ送る
            TAIL_SHARE
        }
        None => {
            if let Some(f) = NAT_FWD2.get_ptr_mut(&p.fkey) {
                touch_shared(f, flow.tcp_flags, p.syn);
                return lan_send(ctx, &p, unsafe { (*f).slot }, Stat::LanNatShared);
            }
            TAIL_ALLOC
        }
    };
    // 表に無い TCP は SYN のときだけ割り当てる。それ以外は通常経路で続いている接続の
    // 可能性があるので、通常経路に渡す
    if flow.proto == Proto::Tcp && !p.syn {
        return pass(Stat::LanPassTcpNoSyn);
    }
    if first {
        // やり直しの状態を初期化する（新しい通信の最初のパケットだけが通る経路）
        let Some(r) = LAN_RETRY.get_ptr_mut(0) else {
            return drop(Stat::LanDropError);
        };
        // SAFETY: r は、この CPU の要素を指す
        unsafe {
            (*r).tries = 0;
            (*r).start = RETRY_NO_START;
        }
    }
    // SAFETY: ctx は XDP プログラムに渡されたもの。成功すると戻らない
    unsafe { LAN_TAIL.tail_call(ctx, next) };
    drop(Stat::LanDropError)
}

/// `lan_ingress` の続き：空き slot を確保する。空きが無ければ `lan_share` へ移る。
#[xdp]
pub fn lan_alloc(ctx: XdpContext) -> u32 {
    let p = match lan_packet(&ctx) {
        Ok(p) => p,
        Err(action) => return action,
    };
    match alloc(p.cfg, &p.key, &p.fkey, p.flow.proto, &p.lan_eth, p.ifindex) {
        Ok(slot) => lan_send(&ctx, &p, slot, Stat::LanNat),
        Err(AllocError::Drop(stat)) => drop(stat),
        Err(AllocError::Retry) => race_retry(&ctx, RETRY_NO_START),
        Err(AllocError::Full) => {
            // SAFETY: ctx は XDP プログラムに渡されたもの。成功すると戻らない
            unsafe { LAN_TAIL.tail_call(&ctx, TAIL_SHARE) };
            drop(Stat::LanDropError)
        }
    }
}

/// `lan_ingress`・`lan_alloc` の続き：使用中の外側ポートを使い回す。
#[xdp]
pub fn lan_share(ctx: XdpContext) -> u32 {
    let p = match lan_packet(&ctx) {
        Ok(p) => p,
        Err(action) => return action,
    };
    // 自分が持ち主の slot があれば、そこから探す（その外側ポートがこの相手で空いていれば、
    // 相手が違っても同じ外側ポートになる）
    // SAFETY: 値は u32 で、読むだけ
    let mut start = match unsafe { NAT_FWD.get(&p.key) } {
        Some(&slot) => slot,
        None => p.fkey.probe_hash(),
    };
    // やり直しのときは、重なった slot の次から探す
    if let Some(r) = LAN_RETRY.get(0) {
        if r.start != RETRY_NO_START {
            start = r.start;
        }
    }
    match alloc_shared(
        p.cfg,
        &p.key,
        &p.fkey,
        p.flow.proto,
        &p.lan_eth,
        p.ifindex,
        start,
    ) {
        Ok(slot) => lan_send(&ctx, &p, slot, Stat::LanNatShared),
        Err(ShareError::Drop(stat)) => drop(stat),
        Err(ShareError::Retry(next)) => race_retry(&ctx, next),
    }
}

/// BR から届いたパケットの MAC アドレスを、WAN 側へ送るときの Ethernet ヘッダーとして覚える
/// （宛先 = 届いたパケットの送信元 = 上流のルーター、送信元 = 届いたパケットの宛先 = 自分）。
#[inline(always)]
fn learn_wan_l2(pkt: &XdpPacket) {
    let Some(h) = pkt.bytes::<12>(0) else {
        return;
    };
    let wan_eth = [
        h[6], h[7], h[8], h[9], h[10], h[11], h[0], h[1], h[2], h[3], h[4], h[5],
    ];
    if let Some(l2) = WAN_L2.get_ptr_mut(0) {
        // SAFETY: l2 はマップの要素を指す。変わったときだけ書く
        unsafe {
            if (*l2).valid == 0 || !eth_eq(&(*l2).eth, &wan_eth) {
                (*l2).eth = wan_eth;
                (*l2).valid = 1;
            }
        }
    }
}

/// WAN からの受信。BR → CE の IPv4-in-IPv6 を外し、NAT を戻して LAN へ REDIRECT する。
///
/// 宛先ポートから slot を計算して、戻り方向の配列を直接引く。
///
/// - 使い回されていない slot：持ち主へ送る（相手は問わない）。配列だけで処理する
/// - 固定の割り当て（ポート開放）の slot：同じ。外から始まる TCP の SYN も通す
/// - 使い回し中の slot：持ち主の最初の相手から届いたものは持ち主へ（配列だけ）。それ以外は
///   `(相手, slot)` で使い回しの表を引き、あればその通信へ送る。無ければ持ち主へ送る
///   （持ち主がいなければ破棄）
#[xdp]
pub fn wan_ingress(ctx: XdpContext) -> u32 {
    wan_body(&ctx)
}

/// WAN の受信の振り分け（指定したときだけ使う）：cpumap で渡された先の CPU で動く wan_ingress。処理は同じ。
#[xdp(map = "cpumap")]
pub fn wan_cpu(ctx: XdpContext) -> u32 {
    wan_body(&ctx)
}

/// 振り分け先の CPU（cpumap）。大きさは、ロード時に CPU の数に合わせる。
#[map]
static WAN_CPUS: CpuMap = CpuMap::with_max_entries(MAX_WAN_SPREAD_CPUS as u32, 0);

/// 振り分けの設定。要素 0 = 振り分け先の数 n、要素 1..=n = CPU の番号。
#[map]
static WAN_SPREAD: Array<u32> = Array::with_max_entries(MAX_WAN_SPREAD_CPUS as u32 + 1, 0);

/// WAN の受信の振り分け（指定したときだけ、wan_ingress の代わりに WAN の IF に載せる）。
///
/// BR から届くパケットは外側の IPv6 ヘッダーがすべて同じで、NIC の RSS では 1 つの受信キュー
/// （1 個の CPU）に集まる。このプログラムは受信キューの CPU で動き、IPv4-in-IPv6 のパケットを
/// 内側の宛先ポート（ICMP echo は ID）で別の CPU へ渡す。デカプセル化と NAT の戻しは、渡した先
/// （wan_cpu）で行う。それ以外のパケットは、そのまま通常経路へ渡す。
///
/// どの CPU で処理しても結果は同じ（NAT 表は共有）。同じ通信が同じ CPU になるのは、順序を保つため。
/// 断片の 2 つ目以降や ICMP エラーは、ポートでない値で CPU が決まるが、処理の結果は変わらない。
#[xdp]
pub fn wan_spread(ctx: XdpContext) -> u32 {
    let pkt = XdpPacket::new(&ctx);
    // Ethernet 14 + IPv6 40 + IPv4 20 + L4 の先頭 8 バイト
    let Some(h) = pkt.bytes::<82>(0) else {
        return xdp_action::XDP_PASS;
    };
    // IPv6 で Next Header = 4（IPv4-in-IPv6）以外は、そのまま通常経路へ（RA・ND・DHCPv6 など）
    if h[12] != 0x86 || h[13] != 0xdd || h[20] != 4 {
        return xdp_action::XDP_PASS;
    }
    // 内側の宛先ポート。ICMP は ID の位置を使う
    let key = if h[54 + 9] == 1 {
        u16::from_be_bytes([h[78], h[79]])
    } else {
        u16::from_be_bytes([h[76], h[77]])
    };
    let Some(&n) = WAN_SPREAD.get(0) else {
        return pass(Stat::WanSpreadPass);
    };
    if n == 0 || n > MAX_WAN_SPREAD_CPUS as u32 {
        return pass(Stat::WanSpreadPass);
    }
    let Some(&cpu) = WAN_SPREAD.get(1 + wan_spread_index(key, n)) else {
        return pass(Stat::WanSpreadPass);
    };
    match WAN_CPUS.redirect(cpu, 0) {
        Ok(action) => {
            count(Stat::WanSpread);
            action
        }
        Err(_) => pass(Stat::WanSpreadPass),
    }
}

/// 振り分け先の cpumap（`WAN_CPUS`）のマップ ID。制御プレーンが書く。0 は未設定。
#[map]
static WAN_CPUS_ID: Array<u32> = Array::with_max_entries(1, 0);

/// cpumap のキューへ入れるときにカーネルが呼ぶ tracepoint（`xdp_cpumap_enqueue`）に付ける。
/// キューが満杯で破棄された数（drops）を `wan_spread_drop_queue` に足す。振り分けを使うときだけ載せる。
///
/// tracepoint の引数は `(int map_id, unsigned int processed, unsigned int drops, int to_cpu)`。
/// 受信キューの CPU で、まとめて入れるたび（最大 8 個ごと、または受信処理の区切り）に呼ばれる。
#[raw_tracepoint(tracepoint = "xdp_cpumap_enqueue")]
pub fn cpumap_enqueue(ctx: RawTracePointContext) -> i32 {
    let map_id: u64 = ctx.arg(0);
    let drops: u64 = ctx.arg(2);
    let drops = drops as u32;
    if drops == 0 {
        return 0;
    }
    // ほかの cpumap（mapex 以外）の分は数えない
    match WAN_CPUS_ID.get(0) {
        Some(&id) if id != 0 && id == map_id as u32 => {}
        _ => return 0,
    }
    if let Some(c) = STATS.get_ptr_mut(Stat::WanSpreadDropQueue as u32) {
        // SAFETY: per-CPU のマップ。この添字に書くのは、このプログラムだけ
        unsafe { *c += drops as u64 };
    }
    0
}

#[inline(always)]
fn wan_body(ctx: &XdpContext) -> u32 {
    let Some(cfg) = CONFIG.get(0) else {
        return xdp_action::XDP_PASS;
    };
    let mut pkt = XdpPacket::new(ctx);
    let flow: WanFlow = match classify_wan(&pkt, cfg) {
        // 通常経路のポート宛ても BR から届いたパケットなので、MAC アドレスの学習には使う
        // （XDP を載せた直後は NAT 表が空で、最初の応答は通常経路のポート宛てになる）
        WanVerdict::Pass(Stat::WanPassKernelPort) => {
            learn_wan_l2(&pkt);
            return pass(Stat::WanPassKernelPort);
        }
        WanVerdict::Pass(stat) => return pass(stat),
        WanVerdict::Drop(stat) => return drop(stat),
        WanVerdict::Nat(flow) => flow,
    };
    learn_wan_l2(&pkt);

    let Some(e) = table(flow.proto).get_ptr_mut(flow.slot) else {
        return drop(Stat::WanDropNoEntry);
    };
    // SAFETY: e はマップの要素を指す。owner は 64 ビットの 1 回の読み取りで扱う
    let owner = unsafe { core::ptr::read_volatile(&raw const (*e).owner) };
    let mode = unsafe { (*e).mode };
    // 外から始まる TCP の SYN は、固定の割り当て（ポート開放）宛てだけ通す
    if flow.unsolicited_syn() && mode != MODE_PINNED {
        return drop(Stat::WanDropTcpSyn);
    }

    // TCP の状態に足すフラグ
    let mut seen = 0;
    if flow.proto == Proto::Tcp && !flow.icmp_error {
        if flow.tcp_flags & TCP_FIN != 0 {
            seen |= FLAG_FIN_IN;
        }
        if flow.tcp_flags & TCP_RST != 0 {
            seen |= FLAG_RST;
        } else if flow.tcp_flags & TCP_ACK != 0 {
            seen |= FLAG_ESTABLISHED;
        }
    }

    // 使い回しの通信か
    let mut conn: Option<*mut Conn> = None;
    if (mode == MODE_SHARED || mode == MODE_ORPHAN)
        && !(owner != OWNER_FREE
            && unsafe { (*e).is_first_remote(flow.remote_ip, flow.remote_port) })
    {
        let rkey = RevKey {
            remote_ip: flow.remote_ip,
            remote_port: flow.remote_port,
            slot: flow.slot as u16,
            proto: flow.proto as u8,
            pad: [0; 3],
        };
        conn = NAT_REV2.get_ptr_mut(&rkey);
    }

    let (inner_ip, inner_port, lan_eth, lan_ifindex) = if let Some(c) = conn {
        // SAFETY: c はマップの要素を指す
        unsafe {
            if seen != 0 && (*c).flags | seen != (*c).flags {
                (*c).flags |= seen;
            }
            ((*c).ip, (*c).port, (*c).eth, (*c).ifindex)
        }
    } else {
        let Some((inner_ip, inner_port)) = NatEntry::inner(owner) else {
            return drop(Stat::WanDropNoEntry);
        };
        let (lan_eth, lan_ifindex) = unsafe { ((*e).eth, (*e).ifindex) };
        // 送り先の MAC アドレスと IF を読むあいだに、片付けと再確保で持ち主が変わっていたら破棄する
        // （別の端末の MAC アドレスへ、前の持ち主宛てのパケットを送らないため）
        if unsafe { core::ptr::read_volatile(&raw const (*e).owner) } != owner {
            return drop(Stat::WanDropNoEntry);
        }
        if mode == MODE_PINNED {
            let Some(s) = PIN_STATS.get_ptr_mut(unsafe { (*e).pin } as u32) else {
                return drop(Stat::WanDropError);
            };
            // 端末の MAC アドレスが未解決（制御プレーンが解決するか、端末が外へ送るまで）
            let resolved = u32::from_ne_bytes([lan_eth[0], lan_eth[1], lan_eth[2], lan_eth[3]])
                != 0
                || u16::from_ne_bytes([lan_eth[4], lan_eth[5]]) != 0;
            // SAFETY: per-CPU のマップ
            unsafe {
                if !resolved {
                    (*s).drop_no_l2 += 1;
                    return drop(Stat::WanDropPinNoL2);
                }
                (*s).in_packets += 1;
            }
        }
        // TCP の状態（FIN・RST・成立）は、持ち主の最初の相手から届いたパケットだけで更新する。
        // 配列の通信は、送っていない相手からのパケットも端末へ通す（宛先に関係なく通す方式）。その相手の
        // RST や FIN で状態を変えると、外側ポートを知っているだけの第三者が、RST を 1 個送るだけで
        // 割り当てを「終了後」の扱いにでき、通信中でも短い時間で片付けられてしまう
        unsafe {
            if seen != 0
                && (*e).is_first_remote(flow.remote_ip, flow.remote_port)
                && (*e).flags | seen != (*e).flags
            {
                (*e).flags |= seen;
            }
        }
        (inner_ip, inner_port, lan_eth, lan_ifindex)
    };

    if flow.icmp_error {
        if !rewrite_icmp_error(&mut pkt, WAN_IP_OFF, flow.proto, inner_ip, inner_port) {
            return drop(Stat::WanDropError);
        }
        count(Stat::WanNatIcmpError);
    } else {
        if flow.tcp_flags & TCP_SYN != 0
            && cfg.mss != 0
            && clamp_tcp_mss(&mut pkt, WAN_L4_OFF, cfg.mss)
        {
            count(Stat::WanMssClamped);
        }
        if !rewrite_l4(
            &mut pkt,
            WAN_IP_OFF,
            Dir::Dst,
            flow.proto,
            inner_ip,
            inner_port,
        ) {
            return drop(Stat::WanDropError);
        }
    }

    // 先頭を IPv6 ヘッダーの分だけ後ろへ動かし、Ethernet ヘッダーを書く
    // SAFETY: ctx は XDP プログラムに渡されたもの
    if unsafe { bpf_xdp_adjust_head(ctx.ctx, IPV6_LEN as i32) } != 0 {
        return drop(Stat::WanDropError);
    }
    let mut pkt = XdpPacket::new(ctx);
    let Some(eth) = pkt.bytes_mut::<ETH_LEN>(0) else {
        return drop(Stat::WanDropError);
    };
    let mut i = 0;
    while i < 12 {
        eth[i] = lan_eth[i];
        i += 1;
    }
    [eth[12], eth[13]] = ETHERTYPE_IPV4.to_be_bytes();

    count(if conn.is_some() {
        Stat::WanNatShared
    } else {
        Stat::WanNat
    });
    // SAFETY: 引数は整数だけ
    unsafe { bpf_redirect(lan_ifindex, 0) as u32 }
}

#[cfg(not(test))]
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

// カーネルに伝えるライセンスの文字列。カーネルが GPL 互換と認める文字列のひとつで、GPL 限定のヘルパーも
// 使えるようにするため、この文字列のままにする（クレートのライセンスは Cargo.toml の MIT OR GPL-2.0-only）
#[unsafe(link_section = "license")]
#[unsafe(no_mangle)]
static LICENSE: [u8; 13] = *b"Dual MIT/GPL\0";
