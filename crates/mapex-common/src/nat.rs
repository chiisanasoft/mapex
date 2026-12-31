//! NAT 表のエントリ、データプレーンの設定、カウンター。eBPF と制御プレーンで共有する。
//!
//! # NAT 表の構成
//!
//! - 戻り方向：プロトコルごとの配列（BPF の Array）。添字は slot（[`PortSet::slot`]）。
//!   要素は [`NatEntry`]。ハッシュ計算なしで直接引く
//! - 行き方向：[`NatKey`]（内側 IP・内側ポート・プロトコル）→ slot のハッシュ表
//! - 確保の排他：`(プロトコル, slot)` をキーにしたハッシュ表への「無ければ追加」
//!   （BPF_NOEXIST）。同じ slot に対して成功するのは 1 つだけなので、複数 CPU が同時に
//!   確保しても同じ slot が 2 つの通信に渡ることはない
//!
//! slot のうち先頭の `xdp_slots` 個を XDP が使い、残りは通常経路（ip6tnl + nftables）に残す。
//!
//! # 使い回し（配列が埋まったとき）
//!
//! 配列に空きが無くなると、使用中の外側ポートを「相手（宛先の IP・ポート）が違う通信」で
//! 使い回す。使い回しの通信は 2 段目の表（ハッシュ表）に持つ。
//!
//! - 行き：[`FlowKey`]（内側 IP・内側ポート・相手 IP・相手ポート・プロトコル）→ [`Fwd2`]
//! - 戻り：[`RevKey`]（相手 IP・相手ポート・slot・プロトコル）→ [`Conn`]。
//!   「無ければ追加」で入れるので、同じ外側ポートを同じ相手との 2 つの通信に渡すことはない
//!
//! 配列の要素は、持ち主が最初に送った相手（[`NatEntry::remote_ip`]・`remote_port`）と
//! 使い回しの状態（[`NatEntry::mode`]）を持つ。戻りのパケットは、`mode` が使い回し中でない
//! slot と、使い回し中でも持ち主の相手から届いたものは、配列だけで処理する。

use crate::PortSet;

/// NAT の対象のプロトコル。値は IPv4 のプロトコル番号。
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Proto {
    Icmp = 1,
    Tcp = 6,
    Udp = 17,
}

impl Proto {
    pub const ALL: [Proto; 3] = [Proto::Tcp, Proto::Udp, Proto::Icmp];

    /// IPv4 のプロトコル番号から。NAT の対象でなければ `None`。
    pub const fn from_u8(v: u8) -> Option<Proto> {
        match v {
            1 => Some(Proto::Icmp),
            6 => Some(Proto::Tcp),
            17 => Some(Proto::Udp),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Proto::Tcp => "tcp",
            Proto::Udp => "udp",
            Proto::Icmp => "icmp",
        }
    }
}

/// 行き方向の表のキー。8 バイト、パディングなし。
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NatKey {
    /// 内側の IPv4 アドレス（ネットワークバイトオーダーのバイト列）。
    pub ip: [u8; 4],
    /// 内側のポート（ICMP echo は ID）。ホストのバイトオーダーの数値。
    pub port: u16,
    /// [`Proto`] の値。
    pub proto: u8,
    pub pad: u8,
}

impl NatKey {
    #[inline(always)]
    pub const fn new(ip: [u8; 4], port: u16, proto: Proto) -> Self {
        Self {
            ip,
            port,
            proto: proto as u8,
            pad: 0,
        }
    }

    /// このキーの持ち主を表す [`NatEntry::owner`] の値。
    #[inline(always)]
    pub const fn owner(&self) -> u64 {
        OWNER_EIM | ((u32::from_be_bytes(self.ip) as u64) << 32) | ((self.port as u64) << 16)
    }

    /// 空き slot を探し始める位置を決めるための値。同じ内側の (IP, ポート) は毎回同じ位置から
    /// 探すので、片付けの後に同じ通信が戻ると、空いていれば同じ外側ポートになる。
    #[inline(always)]
    pub const fn probe_hash(&self) -> u32 {
        let ip = u32::from_be_bytes(self.ip);
        (ip ^ (ip >> 16))
            .wrapping_mul(31)
            .wrapping_add(self.port as u32)
    }
}

/// [`NatEntry::owner`] の下位 16 ビット：EIM（内側の (IP, ポート) に外側ポートを 1 つ）で確保済み。
pub const OWNER_EIM: u64 = 1;
/// [`NatEntry::owner`]：空き。
pub const OWNER_FREE: u64 = 0;

/// TCP：LAN 側から FIN を見た。
pub const FLAG_FIN_OUT: u16 = 1 << 0;
/// TCP：WAN 側から FIN を見た。
pub const FLAG_FIN_IN: u16 = 1 << 1;
/// TCP：どちらかの向きで RST を見た。
pub const FLAG_RST: u16 = 1 << 2;
/// TCP：WAN 側から ACK 付きのセグメントを見た（接続が成立した）。
pub const FLAG_ESTABLISHED: u16 = 1 << 3;

/// [`NatEntry::mode`]：持ち主は最初の相手にだけ送っている。相手が違う通信と使い回せる。
pub const MODE_SINGLE: u16 = 0;
/// 持ち主が 2 つ以上の相手に送っている（EIM として使っている）。使い回さない。
pub const MODE_MULTI: u16 = 1;
/// 使い回し中。持ち主の最初の相手以外との通信は 2 段目の表にある。
pub const MODE_SHARED: u16 = 2;
/// 使い回し中で、持ち主はいない（持ち主の通信だけが先に終わった）。`owner` は [`OWNER_FREE`]。
pub const MODE_ORPHAN: u16 = 3;
/// 固定の割り当て（ポート開放）。制御プレーンが入れる。使い回さず、片付けず、通常の割り当てにも使わない。
/// 外から始まる通信（TCP の SYN を含む）を、相手を問わずに持ち主へ通す。
pub const MODE_PINNED: u16 = 4;
/// `NAT_MODE` の表だけで使う値：片付けの途中。新しい使い回しを入れない。
pub const MODE_RETIRING: u16 = 5;

/// 戻り方向の表の要素。40 バイト、パディングなし。
///
/// `owner` は 1 回の 64 ビットの書き込みで確保・解放する。上位 32 ビットが内側の IPv4 アドレス、
/// 次の 16 ビットが内側のポート、下位 16 ビットが状態（[`OWNER_FREE`]・[`OWNER_EIM`]）。
/// 読む側は 1 回の読み出しで内側のアドレスとポートを得るので、解放・再確保と重なっても、
/// 別々の通信の値が混ざることはない。
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NatEntry {
    pub owner: u64,
    /// LAN 側へ送るときの Ethernet ヘッダーの先頭 12 バイト（宛先 = 端末、送信元 = ルーター）。
    pub eth: [u8; 12],
    /// LAN 側から最後にパケットを見た時刻（[`TIME_SHIFT`] を参照）。
    pub last_seen: u32,
    /// LAN 側の IF 番号（戻り方向の XDP_REDIRECT の送り先）。
    pub ifindex: u32,
    /// `FLAG_*`。TCP だけが使う。
    pub flags: u16,
    /// `MODE_*`。使い回しの状態の手がかり。SINGLE から MULTI・SHARED への切り替えは
    /// `NAT_MODE` の表への「無ければ追加」で 1 回だけ決まり、ここにはその結果を書く。
    pub mode: u16,
    /// 持ち主が最初に送った相手の IPv4 アドレス。確保のときに書き、解放まで変えない。
    pub remote_ip: [u8; 4],
    /// 持ち主が最初に送った相手のポート（ICMP echo は 0）。
    pub remote_port: u16,
    /// 固定の割り当て（`mode` が [`MODE_PINNED`]）のときだけ使う：開放ごとのカウンター（`PIN_STATS`）の添字。
    pub pin: u16,
}

/// ポート開放の件数の上限（`PIN_STATS` の要素数）。
pub const MAX_PORT_FORWARDS: usize = 32;

/// 開放ごとのカウンター（per-CPU 配列 `PIN_STATS` の要素）。24 バイト、パディングなし。
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PinStat {
    /// 外から届いて、端末へ転送した数。
    pub in_packets: u64,
    /// 開放した内側の (IP, ポート) から、外へ転送した数。
    pub out_packets: u64,
    /// 端末の MAC アドレスが未解決で破棄した数。
    pub drop_no_l2: u64,
}

impl NatEntry {
    pub const FREE: NatEntry = NatEntry {
        owner: OWNER_FREE,
        eth: [0; 12],
        last_seen: 0,
        ifindex: 0,
        flags: 0,
        mode: MODE_SINGLE,
        remote_ip: [0; 4],
        remote_port: 0,
        pin: 0,
    };

    /// 持ち主のいない使い回し中の slot。
    pub const ORPHAN: NatEntry = NatEntry {
        mode: MODE_ORPHAN,
        ..Self::FREE
    };

    /// 外側ポートを使っているか（持ち主がいる、または使い回しの通信だけが残っている）。
    #[inline(always)]
    pub const fn in_use(&self) -> bool {
        self.owner != OWNER_FREE || self.mode == MODE_ORPHAN
    }

    /// `remote` が持ち主の最初の相手か。
    #[inline(always)]
    pub const fn is_first_remote(&self, ip: [u8; 4], port: u16) -> bool {
        u32::from_ne_bytes(self.remote_ip) == u32::from_ne_bytes(ip) && self.remote_port == port
    }

    /// 固定の割り当ての要素。`eth` の宛先（先頭 6 バイト）が 0 のあいだは、端末の MAC アドレスが未解決。
    /// 相手（`remote_ip`・`remote_port`）は 0 のままにする（どの相手も「最初の相手」に一致させない）。
    pub const fn pinned(key: &NatKey, eth: [u8; 12], ifindex: u32, pin: u16) -> NatEntry {
        NatEntry {
            owner: key.owner(),
            eth,
            ifindex,
            mode: MODE_PINNED,
            pin,
            ..Self::FREE
        }
    }

    /// LAN 側へ送るときの宛先の MAC アドレスが入っているか。
    #[inline(always)]
    pub const fn l2_resolved(&self) -> bool {
        let e = &self.eth;
        u32::from_ne_bytes([e[0], e[1], e[2], e[3]]) != 0 || u16::from_ne_bytes([e[4], e[5]]) != 0
    }

    /// `owner` から内側の IPv4 アドレスとポートを取り出す。空きなら `None`。
    #[inline(always)]
    pub const fn inner(owner: u64) -> Option<([u8; 4], u16)> {
        if owner & 0xFFFF != OWNER_EIM {
            return None;
        }
        Some((((owner >> 32) as u32).to_be_bytes(), (owner >> 16) as u16))
    }

    /// TCP の状態から、適用するタイムアウトの種類を決める。
    pub const fn tcp_state(flags: u16) -> TcpState {
        if flags & FLAG_RST != 0
            || flags & (FLAG_FIN_OUT | FLAG_FIN_IN) == (FLAG_FIN_OUT | FLAG_FIN_IN)
        {
            TcpState::Closed
        } else if flags & FLAG_ESTABLISHED != 0 && flags & (FLAG_FIN_OUT | FLAG_FIN_IN) == 0 {
            TcpState::Established
        } else {
            TcpState::Transitory
        }
    }

    /// `now` の時点で、通信が無い時間がタイムアウトを超えているか。空きの要素と固定の割り当ては `false`。
    pub const fn expired(&self, proto: Proto, now: u32, t: &Timeouts) -> bool {
        if self.owner == OWNER_FREE || self.mode == MODE_PINNED {
            return false;
        }
        t.expired(proto, self.flags, self.last_seen, now)
    }
}

/// 2 段目の行き方向のキー。16 バイト、パディングなし。
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FlowKey {
    /// 内側の IPv4 アドレス。
    pub ip: [u8; 4],
    /// 相手の IPv4 アドレス。
    pub remote_ip: [u8; 4],
    /// 内側のポート（ICMP echo は ID）。
    pub port: u16,
    /// 相手のポート（ICMP echo は 0）。
    pub remote_port: u16,
    /// [`Proto`] の値。
    pub proto: u8,
    pub pad: [u8; 3],
}

impl FlowKey {
    #[inline(always)]
    pub const fn new(key: &NatKey, remote_ip: [u8; 4], remote_port: u16) -> Self {
        Self {
            ip: key.ip,
            remote_ip,
            port: key.port,
            remote_port,
            proto: key.proto,
            pad: [0; 3],
        }
    }

    /// 使い回す slot を探し始める位置を決めるための値。
    #[inline(always)]
    pub const fn probe_hash(&self) -> u32 {
        let a = u32::from_be_bytes(self.ip);
        let b = u32::from_be_bytes(self.remote_ip);
        (a ^ (a >> 16))
            .wrapping_mul(31)
            .wrapping_add(self.port as u32)
            .wrapping_mul(31)
            .wrapping_add(b ^ (b >> 16))
            .wrapping_mul(31)
            .wrapping_add(self.remote_port as u32)
    }

    /// この通信の戻り方向のキー。
    #[inline(always)]
    pub const fn rev(&self, slot: u32) -> RevKey {
        RevKey {
            remote_ip: self.remote_ip,
            remote_port: self.remote_port,
            slot: slot as u16,
            proto: self.proto,
            pad: [0; 3],
        }
    }
}

/// 2 段目の行き方向の値。12 バイト、パディングなし。
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fwd2 {
    pub slot: u32,
    /// LAN 側から最後にパケットを見た時刻。
    pub last_seen: u32,
    /// LAN 側で見た `FLAG_*`（FIN_OUT・RST）。
    pub flags: u16,
    pub pad: u16,
}

/// 2 段目の戻り方向のキー。12 バイト、パディングなし。
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RevKey {
    pub remote_ip: [u8; 4],
    pub remote_port: u16,
    pub slot: u16,
    pub proto: u8,
    pub pad: [u8; 3],
}

impl RevKey {
    /// 対応する行き方向のキー。
    pub const fn flow(&self, conn: &Conn) -> FlowKey {
        FlowKey {
            ip: conn.ip,
            remote_ip: self.remote_ip,
            port: conn.port,
            remote_port: self.remote_port,
            proto: self.proto,
            pad: [0; 3],
        }
    }
}

/// 2 段目の戻り方向の値（使い回しの通信 1 本）。24 バイト、パディングなし。
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Conn {
    /// 内側の IPv4 アドレス。
    pub ip: [u8; 4],
    /// 内側のポート（ICMP echo は ID）。
    pub port: u16,
    /// WAN 側で見た `FLAG_*`（FIN_IN・RST・ESTABLISHED）。
    pub flags: u16,
    /// LAN 側へ送るときの Ethernet ヘッダーの先頭 12 バイト。確保のときに書く。
    pub eth: [u8; 12],
    /// LAN 側の IF 番号。
    pub ifindex: u32,
}

/// TCP の接続の状態（タイムアウトの選択用）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TcpState {
    /// 接続が成立していて、FIN・RST を見ていない。
    Established,
    /// 成立前、または片方だけ FIN を見た。
    Transitory,
    /// RST を見た、または両方向の FIN を見た。
    Closed,
}

/// 時刻の単位。`bpf_ktime_get_ns()`（CLOCK_MONOTONIC）を右に 30 ビットずらした値
/// （1 単位 = 2^30 ns ≒ 1.07 秒）を u32 で持つ。
pub const TIME_SHIFT: u32 = 30;

/// ナノ秒の時刻を表の単位に変換する。
#[inline(always)]
pub const fn time_units(ns: u64) -> u32 {
    (ns >> TIME_SHIFT) as u32
}

/// 通信が無い状態で要素を残す時間（表の時刻の単位）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timeouts {
    pub udp: u32,
    pub icmp: u32,
    pub tcp_established: u32,
    pub tcp_transitory: u32,
    pub tcp_closed: u32,
}

impl Timeouts {
    /// 最後に LAN 側からパケットを見た時刻が `last_seen` の通信が、`now` の時点で期限切れか。
    /// 配列の通信と使い回しの通信で同じ規則を使う。
    pub const fn expired(&self, proto: Proto, flags: u16, last_seen: u32, now: u32) -> bool {
        let limit = match proto {
            Proto::Udp => self.udp,
            Proto::Icmp => self.icmp,
            Proto::Tcp => match NatEntry::tcp_state(flags) {
                TcpState::Established => self.tcp_established,
                TcpState::Transitory => self.tcp_transitory,
                TcpState::Closed => self.tcp_closed,
            },
        };
        // last_seen は XDP が別の CPU で更新するので、now より少し先に進んでいることがある
        now.wrapping_sub(last_seen) as i32 > limit as i32
    }

    /// 秒から変換する（切り上げ）。
    pub const fn from_secs(udp: u32, icmp: u32, est: u32, transitory: u32, closed: u32) -> Self {
        const fn units(secs: u32) -> u32 {
            (((secs as u64) * 1_000_000_000 + (1 << TIME_SHIFT) - 1) >> TIME_SHIFT) as u32
        }
        Self {
            udp: units(udp),
            icmp: units(icmp),
            tcp_established: units(est),
            tcp_transitory: units(transitory),
            tcp_closed: units(closed),
        }
    }
}

/// [`DpConfig::flags`]：設定が入っている。0 のあいだは両方のプログラムがすべて PASS する。
pub const DP_FLAG_ENABLED: u16 = 1;

/// WAN の受信の振り分け先の CPU の数の上限。
/// 割り当てが別の CPU や片付けと重なったときに、1 個のパケットでやり直す回数の上限。
pub const MAX_RACE_RETRY: u32 = 4;

/// 振り分け先の CPU ごとのキューの長さ（パケット数）の既定値と上限（上限はカーネルの cpumap の制限）。
pub const DEFAULT_WAN_SPREAD_QUEUE: u32 = 2048;
pub const MAX_WAN_SPREAD_QUEUE: u32 = 16384;

pub const MAX_WAN_SPREAD_CPUS: usize = 64;
/// 振り分け先の CPU を選ぶ。`key` は内側の宛先ポート（ICMP echo は ID）、`n` は振り分け先の数（1 以上）。
///
/// ポートを 4 ビットずつに分けて足した値を使う。ポートセットのポートは、PSID の部分が同じで、
/// それ以外のビットが変わる。PSID の位置がどこでも、変わる部分の違いが結果に出る。同じ通信は同じ CPU になる。
#[inline(always)]
pub const fn wan_spread_index(key: u16, n: u32) -> u32 {
    let k = key as u32;
    ((k >> 12) + ((k >> 8) & 0xf) + ((k >> 4) & 0xf) + (k & 0xf)) % n
}

/// NAT せずに通常経路へ渡す宛先（LAN のサブネットなど）。`(宛先 & mask) == addr` で一致。
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalPrefix {
    pub addr: [u8; 4],
    pub mask: [u8; 4],
}

impl LocalPrefix {
    /// どの宛先にも一致しない値（未使用の要素）。
    pub const UNUSED: LocalPrefix = LocalPrefix {
        addr: [255; 4],
        mask: [0; 4],
    };

    #[inline(always)]
    pub const fn contains(&self, ip: [u8; 4]) -> bool {
        u32::from_ne_bytes(ip) & u32::from_ne_bytes(self.mask) == u32::from_ne_bytes(self.addr)
    }
}

/// [`DpConfig::local`] の要素数。
pub const MAX_LOCAL_PREFIXES: usize = 8;

/// データプレーンの設定。制御プレーンが mapex-core の計算結果から作り、BPF マップに入れる。
///
/// 120 バイト、パディングなし。アドレスはネットワークバイトオーダーのバイト列。
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DpConfig {
    /// BR の IPv6 アドレス。
    pub br_addr: [u8; 16],
    /// 自分の CE アドレス。
    pub ce_addr: [u8; 16],
    /// 自分の（共有）IPv4 アドレス。
    pub ipv4: [u8; 4],
    /// 自分のポートセット。
    pub ports: PortSet,
    /// slot のうち XDP の NAT 表が使う個数（先頭から）。残りは通常経路が使う。
    pub xdp_slots: u32,
    /// WAN 側の IF 番号（行き方向の XDP_REDIRECT の送り先）。
    pub wan_ifindex: u32,
    /// TCP SYN の MSS の上限。0 なら書き換えない。
    pub mss: u16,
    /// トンネルの MTU（内側 IPv4 パケットの長さの上限）。
    pub tunnel_mtu: u16,
    /// `DP_FLAG_*`。
    pub flags: u16,
    pub pad: u16,
    /// NAT せずに通常経路へ渡す宛先。
    pub local: [LocalPrefix; MAX_LOCAL_PREFIXES],
}

/// WAN 側へ送るときの Ethernet ヘッダーの先頭 12 バイト（宛先 = 上流のルーター、送信元 = 自分）。
/// `wan_ingress` が、BR から届いたパケットの MAC アドレスから学習する。
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WanL2 {
    pub eth: [u8; 12],
    /// 1 なら学習済み。
    pub valid: u32,
}

#[cfg(feature = "user")]
mod pod {
    use super::*;
    // SAFETY: いずれも repr(C) で、整数と u8 の配列だけからなりパディングが無い（下のテストで大きさを確認）。
    unsafe impl aya::Pod for NatKey {}
    unsafe impl aya::Pod for NatEntry {}
    unsafe impl aya::Pod for FlowKey {}
    unsafe impl aya::Pod for Fwd2 {}
    unsafe impl aya::Pod for RevKey {}
    unsafe impl aya::Pod for Conn {}
    unsafe impl aya::Pod for DpConfig {}
    unsafe impl aya::Pod for WanL2 {}
    unsafe impl aya::Pod for PinStat {}
}

macro_rules! stats {
    ($($(#[$doc:meta])* $variant:ident => $name:literal,)+) => {
        /// カウンターの番号（per-CPU 配列の添字）。
        /// `lan_*` は lan_ingress、`wan_*` は wan_ingress。`*_pass_*` は通常経路へ渡した数、
        /// `*_drop_*` は破棄した数。
        #[repr(u32)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Stat {
            $($(#[$doc])* $variant,)+
        }

        impl Stat {
            /// 番号順の一覧。
            pub const ALL: &'static [Stat] = &[$(Stat::$variant,)+];
            /// カウンターの数。
            pub const COUNT: u32 = Self::ALL.len() as u32;

            /// CLI の表示に使う名前。
            pub const fn name(self) -> &'static str {
                match self {
                    $(Stat::$variant => $name,)+
                }
            }
        }
    };
}

stats! {
    /// NAT とカプセル化を行い、WAN へ REDIRECT した（配列の通信）。
    LanNat => "lan_nat",
    /// 同じく、使い回しの通信（2 段目の表を引いた）。`lan_nat` には含まない。
    LanNatShared => "lan_nat_shared",
    /// 新しく slot を確保した（`lan_nat` の内数）。
    LanNewTcp => "lan_new_tcp",
    LanNewUdp => "lan_new_udp",
    LanNewIcmp => "lan_new_icmp",
    /// 使用中の外側ポートを使い回して、新しい通信を割り当てた（`lan_nat_shared` の内数）。
    LanNewSharedTcp => "lan_new_shared_tcp",
    LanNewSharedUdp => "lan_new_shared_udp",
    LanNewSharedIcmp => "lan_new_shared_icmp",
    /// TCP SYN の MSS を書き換えた。
    LanMssClamped => "lan_mss_clamped",
    /// 設定が入っていない。
    LanPassDisabled => "lan_pass_disabled",
    /// IPv4 でない（ARP、IPv6 など）、または Ethernet + IPv4 ヘッダーに満たない。
    LanPassNotIpv4 => "lan_pass_not_ipv4",
    /// 宛先がルーター自身・LAN 側のサブネット・マルチキャストなど、NAT の対象でない。
    LanPassLocal => "lan_pass_local",
    /// IPv4 オプション付き。
    LanPassOptions => "lan_pass_options",
    /// 断片化されている。
    LanPassFragment => "lan_pass_fragment",
    /// トンネルの MTU を超える（通常経路が Fragmentation Needed を返すか、断片化する）。
    LanPassTooBig => "lan_pass_too_big",
    /// TTL が 1 以下（通常経路が Time Exceeded を返す）。
    LanPassTtl => "lan_pass_ttl",
    /// TCP・UDP・ICMP 以外。
    LanPassProto => "lan_pass_proto",
    /// L4 ヘッダーが途中で切れている。
    LanPassTruncated => "lan_pass_truncated",
    /// WAN 側の MAC アドレスをまだ学習していない。
    LanPassNoWanL2 => "lan_pass_no_wan_l2",
    /// 表に無い TCP で SYN でない（XDP を載せる前から通常経路で続いている接続など）。
    LanPassTcpNoSyn => "lan_pass_tcp_no_syn",
    /// echo request 以外の ICMP（ICMP エラーを含む）。
    LanDropIcmp => "lan_drop_icmp",
    /// 配列が埋まっていて、使い回せる外側ポートも無い（同じ相手との通信が全ポートを使っているなど）。
    LanDropFullTcp => "lan_drop_full_tcp",
    LanDropFullUdp => "lan_drop_full_udp",
    LanDropFullIcmp => "lan_drop_full_icmp",
    /// 割り当てが別の CPU や片付けと重なり、やり直しの上限（`MAX_RACE_RETRY` 回）を超えたので破棄した。
    /// 重なっただけでは破棄しない（`lan_race_retry` に数えて、やり直す）。
    LanDropRace => "lan_drop_race",
    /// 表の不整合、ヘッダーの移動の失敗など。
    LanDropError => "lan_drop_error",

    /// デカプセル化と NAT の戻しを行い、LAN へ REDIRECT した（配列だけで処理した）。
    WanNat => "wan_nat",
    /// 同じく、使い回しの通信（2 段目の表を引いた）。`wan_nat` には含まない。
    WanNatShared => "wan_nat_shared",
    /// `wan_nat`・`wan_nat_shared` のうち ICMP エラー（内側のヘッダーも書き換えた）。
    WanNatIcmpError => "wan_nat_icmp_error",
    /// TCP SYN の MSS を書き換えた。
    WanMssClamped => "wan_mss_clamped",
    WanPassDisabled => "wan_pass_disabled",
    /// IPv6 でない、または Ethernet + IPv6 ヘッダーに満たない。
    WanPassNotIpv6 => "wan_pass_not_ipv6",
    /// IPv6 だが Next Header が 4 でない（RA・ND・ICMPv6・DHCPv6、断片ヘッダー付きなど）。
    WanPassIpv6Other => "wan_pass_ipv6_other",
    /// Next Header = 4 だが、送信元が BR でない、または宛先が自分の CE アドレスでない。
    WanPassNotTunnel => "wan_pass_not_tunnel",
    /// 内側のヘッダーが途中で切れている。
    WanPassTruncated => "wan_pass_truncated",
    /// 内側の IPv4 にオプションがある。
    WanPassInnerOptions => "wan_pass_inner_options",
    /// 内側の IPv4 の断片（先頭以外、または通常経路のポート宛ての先頭）。
    WanPassInnerFragment => "wan_pass_inner_fragment",
    /// 宛先ポートが通常経路に残した範囲。
    WanPassKernelPort => "wan_pass_kernel_port",
    /// 内側が IPv4 でない。
    WanDropMalformed => "wan_drop_malformed",
    /// 内側の宛先が自分の IPv4 アドレスでない。
    WanDropInnerDst => "wan_drop_inner_dst",
    /// 宛先ポート（ICMP は ID）が自分のポートセットに入っていない。
    WanDropPort => "wan_drop_port",
    /// TCP・UDP・ICMP 以外。
    WanDropProto => "wan_drop_proto",
    /// 扱わない ICMP の種類、または ICMP エラーの元パケットが自分の送信したものでない。
    WanDropIcmp => "wan_drop_icmp",
    /// XDP のポート宛ての断片の先頭（残りの断片を XDP では組み立てられない）。
    WanDropFragment => "wan_drop_fragment",
    /// NAT 表に無い（割り当てていないポート宛て）。
    WanDropNoEntry => "wan_drop_no_entry",
    /// 外から届いた TCP の SYN（ACK なし）。
    WanDropTcpSyn => "wan_drop_tcp_syn",
    /// TTL が 1 以下。
    WanDropTtl => "wan_drop_ttl",
    /// ヘッダーの移動の失敗など。
    WanDropError => "wan_drop_error",

    /// WAN の受信の振り分け（cpumap）で、別の CPU へ渡した。数えるのは受信キューの CPU。
    /// 渡した先の CPU での処理は、ほかの `wan_*` に数える。
    WanSpread => "wan_spread",
    /// 振り分けの設定が無い・渡せなかったため、通常経路へ渡した。
    WanSpreadPass => "wan_spread_pass",

    /// 割り当てが別の CPU や片付けと重なったので、表を引くところからやり直した（パケットは破棄していない）。
    /// 1 個のパケットで複数回数えることがある。
    LanRaceRetry => "lan_race_retry",

    /// WAN の受信の振り分けで、渡す先の CPU のキュー（cpumap）が満杯で、カーネルが破棄した。
    /// カーネルの tracepoint（`xdp_cpumap_enqueue`）の drops を足した値。数えるのは受信キューの CPU。
    /// `wan_spread` に数えたパケットの一部で、渡した先の CPU では処理されていない。
    WanSpreadDropQueue => "wan_spread_drop_queue",

    /// 固定の割り当て（ポート開放）宛てで、端末の MAC アドレスが未解決なので破棄した。
    WanDropPinNoL2 => "wan_drop_pin_no_l2",
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wan_spread_index_spreads_port_set() {
        // 学習用のルール（PSID 167）の XDP のポート 224 個が、2〜6 個の CPU にほぼ均等に分かれる
        for n in 2..=6u32 {
            let mut hits = [0u32; 6];
            for a in 1..=14u16 {
                for j in 0..16u16 {
                    let port = a * 4096 + 167 * 16 + j;
                    let i = wan_spread_index(port, n);
                    assert!(i < n);
                    hits[i as usize] += 1;
                }
            }
            let used = &hits[..n as usize];
            let (min, max) = (used.iter().min().unwrap(), used.iter().max().unwrap());
            assert!(max - min <= 224 / n / 4, "n={n} hits={used:?}");
        }
        assert_eq!(wan_spread_index(0xffff, 1), 0);
    }

    #[test]
    fn layout() {
        assert_eq!(core::mem::size_of::<NatKey>(), 8);
        assert_eq!(core::mem::size_of::<NatEntry>(), 40);
        assert_eq!(core::mem::size_of::<FlowKey>(), 16);
        assert_eq!(core::mem::size_of::<Fwd2>(), 12);
        assert_eq!(core::mem::size_of::<RevKey>(), 12);
        assert_eq!(core::mem::size_of::<Conn>(), 24);
        assert_eq!(core::mem::align_of::<NatEntry>(), 8);
        assert_eq!(core::mem::size_of::<DpConfig>(), 120);
        assert_eq!(core::mem::size_of::<WanL2>(), 16);
        assert_eq!(core::mem::size_of::<PinStat>(), 24);
        assert_eq!(core::mem::size_of::<PortSet>(), 4);
        for (i, s) in Stat::ALL.iter().enumerate() {
            assert_eq!(*s as usize, i);
        }
        // 名前の重複が無いこと
        for (i, a) in Stat::ALL.iter().enumerate() {
            for b in &Stat::ALL[i + 1..] {
                assert_ne!(a.name(), b.name());
            }
        }
    }

    #[test]
    fn owner_round_trip() {
        for (ip, port) in [
            ([192, 168, 1, 10], 54321u16),
            ([0, 0, 0, 0], 0),
            ([255, 255, 255, 255], 65535),
            ([10, 0, 0, 1], 1),
        ] {
            let key = NatKey::new(ip, port, Proto::Udp);
            assert_ne!(key.owner(), OWNER_FREE);
            assert_eq!(NatEntry::inner(key.owner()), Some((ip, port)));
        }
        assert_eq!(NatEntry::inner(OWNER_FREE), None);
        // プロトコルは表ごとに分かれているので owner には入らない
        assert_eq!(
            NatKey::new([10, 0, 0, 1], 80, Proto::Tcp).owner(),
            NatKey::new([10, 0, 0, 1], 80, Proto::Udp).owner()
        );
    }

    #[test]
    fn tcp_state_from_flags() {
        use TcpState::*;
        assert_eq!(NatEntry::tcp_state(0), Transitory);
        assert_eq!(NatEntry::tcp_state(FLAG_ESTABLISHED), Established);
        assert_eq!(
            NatEntry::tcp_state(FLAG_ESTABLISHED | FLAG_FIN_OUT),
            Transitory
        );
        assert_eq!(
            NatEntry::tcp_state(FLAG_ESTABLISHED | FLAG_FIN_IN),
            Transitory
        );
        assert_eq!(
            NatEntry::tcp_state(FLAG_ESTABLISHED | FLAG_FIN_IN | FLAG_FIN_OUT),
            Closed
        );
        assert_eq!(NatEntry::tcp_state(FLAG_ESTABLISHED | FLAG_RST), Closed);
        assert_eq!(NatEntry::tcp_state(FLAG_RST), Closed);
    }

    #[test]
    fn expiry() {
        let t = Timeouts {
            udp: 10,
            icmp: 5,
            tcp_established: 100,
            tcp_transitory: 20,
            tcp_closed: 2,
        };
        let mut e = NatEntry::FREE;
        assert!(!e.expired(Proto::Udp, 1_000_000, &t));
        e.owner = NatKey::new([192, 168, 1, 10], 5000, Proto::Udp).owner();
        e.last_seen = 1000;
        assert!(!e.expired(Proto::Udp, 1000, &t));
        assert!(!e.expired(Proto::Udp, 1010, &t));
        assert!(e.expired(Proto::Udp, 1011, &t));
        assert!(e.expired(Proto::Icmp, 1006, &t));
        assert!(!e.expired(Proto::Icmp, 1005, &t));
        // last_seen が now より先でも期限切れにしない
        assert!(!e.expired(Proto::Udp, 999, &t));
        // TCP は状態で変わる
        assert!(e.expired(Proto::Tcp, 1021, &t));
        assert!(!e.expired(Proto::Tcp, 1020, &t));
        e.flags = FLAG_ESTABLISHED;
        assert!(!e.expired(Proto::Tcp, 1100, &t));
        assert!(e.expired(Proto::Tcp, 1101, &t));
        e.flags |= FLAG_RST;
        assert!(e.expired(Proto::Tcp, 1003, &t));
        assert!(!e.expired(Proto::Tcp, 1002, &t));
        // 時刻が u32 を一周しても差で判定する
        e.flags = 0;
        e.last_seen = u32::MAX - 3;
        assert!(!e.expired(Proto::Udp, 5, &t));
        assert!(e.expired(Proto::Udp, 8, &t));
    }

    #[test]
    fn flow_and_rev_keys() {
        let key = NatKey::new([192, 168, 1, 10], 40000, Proto::Udp);
        let flow = FlowKey::new(&key, [203, 0, 113, 10], 53);
        let rev = flow.rev(17);
        assert_eq!((rev.remote_ip, rev.remote_port), ([203, 0, 113, 10], 53));
        assert_eq!((rev.slot, rev.proto), (17, Proto::Udp as u8));
        let conn = Conn {
            ip: key.ip,
            port: key.port,
            flags: 0,
            eth: [0; 12],
            ifindex: 3,
        };
        // 戻り方向のキーと値から、行き方向のキーを復元できる（片付けで使う）
        assert_eq!(rev.flow(&conn), flow);
        // 相手が違えば、探し始める位置が変わる
        assert_ne!(
            flow.probe_hash(),
            FlowKey::new(&key, [203, 0, 113, 10], 54).probe_hash()
        );
    }

    #[test]
    fn entry_use_and_first_remote() {
        let mut e = NatEntry::FREE;
        assert!(!e.in_use());
        assert!(NatEntry::ORPHAN.in_use());
        assert!(!NatEntry::ORPHAN.expired(
            Proto::Udp,
            1_000_000,
            &Timeouts::from_secs(1, 1, 1, 1, 1)
        ));
        e.owner = NatKey::new([192, 168, 1, 10], 5000, Proto::Udp).owner();
        e.remote_ip = [203, 0, 113, 10];
        e.remote_port = 53;
        assert!(e.in_use());
        assert!(e.is_first_remote([203, 0, 113, 10], 53));
        assert!(!e.is_first_remote([203, 0, 113, 10], 54));
        assert!(!e.is_first_remote([203, 0, 113, 11], 53));
    }

    #[test]
    fn pinned_entry() {
        let key = NatKey::new([192, 168, 1, 10], 8080, Proto::Tcp);
        let mut e = NatEntry::pinned(&key, [0; 12], 3, 5);
        assert!(e.in_use() && !e.l2_resolved());
        assert_eq!(NatEntry::inner(e.owner), Some(([192, 168, 1, 10], 8080)));
        assert_eq!((e.mode, e.pin, e.ifindex), (MODE_PINNED, 5, 3));
        // どの相手も「最初の相手」ではない（TCP の状態を更新しない）
        assert!(!e.is_first_remote([203, 0, 113, 10], 443));
        // 片付けの対象にならない
        e.flags = FLAG_RST;
        let t = Timeouts::from_secs(1, 1, 1, 1, 1);
        assert!(!e.expired(Proto::Tcp, 1_000_000, &t));
        e.eth[5] = 1;
        assert!(e.l2_resolved());
        e.eth = [0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 1];
        assert!(!e.l2_resolved());
    }

    #[test]
    fn timeouts_round_up() {
        let t = Timeouts::from_secs(300, 60, 7440, 240, 10);
        // 1 単位 ≒ 1.07 秒。切り上げなので、指定した秒数より短くはならない
        assert_eq!(t.udp, 280);
        assert!(u64::from(t.udp) << TIME_SHIFT >= 300_000_000_000);
        assert!(u64::from(t.udp - 1) << TIME_SHIFT < 300_000_000_000);
        assert_eq!(Timeouts::from_secs(0, 0, 0, 0, 0).udp, 0);
        assert_eq!(Timeouts::from_secs(1, 1, 1, 1, 1).udp, 1);
        assert_eq!(time_units(1 << 30), 1);
        assert_eq!(time_units((1 << 30) - 1), 0);
    }

    #[test]
    fn local_prefix() {
        let p = LocalPrefix {
            addr: [192, 168, 1, 0],
            mask: [255, 255, 255, 0],
        };
        assert!(p.contains([192, 168, 1, 10]));
        assert!(p.contains([192, 168, 1, 255]));
        assert!(!p.contains([192, 168, 2, 1]));
        for ip in [[0, 0, 0, 0], [255, 255, 255, 255], [192, 168, 1, 1]] {
            assert!(!LocalPrefix::UNUSED.contains(ip));
        }
        let all = LocalPrefix {
            addr: [0; 4],
            mask: [0; 4],
        };
        assert!(all.contains([203, 0, 113, 10]));
    }
}
