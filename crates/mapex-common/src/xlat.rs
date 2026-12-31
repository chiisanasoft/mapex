//! LAN・WAN からの受信の判定と、ヘッダーの書き換え。`lan_ingress`・`wan_ingress` と共有する。
//!
//! 判定は固定の位置だけを読む。扱う形は次のものに限り、それ以外は XDP では処理せず、
//! 元のパケットのまま通常経路（ip6tnl + nftables）に渡す。
//!
//! ```text
//! LAN から：  0        14           34
//!             | Ethernet | IPv4（オプションなし） | TCP / UDP / ICMP ...
//! WAN から：  0        14            54          74
//!             | Ethernet | IPv6（外側） | IPv4（内側。オプションなし） | TCP / UDP / ICMP ...
//! ```
//!
//! 判定の関数はパケットを変更しない。PASS はすべて書き換えの前に決まるので、通常経路には
//! 元のパケットがそのまま渡る。

use crate::csum::CsumDelta;
use crate::nat::{DP_FLAG_ENABLED, DpConfig, Proto, Stat};
use crate::packet::{Packet, PacketMut, be16};

/// Ethernet ヘッダーの長さ。
pub const ETH_LEN: usize = 14;
/// IPv6 ヘッダーの長さ（トンネルで増える分）。
pub const IPV6_LEN: usize = 40;
/// LAN から届いたフレームの IPv4 ヘッダーの位置。
pub const LAN_IP_OFF: usize = ETH_LEN;
/// LAN から届いたフレームの L4 ヘッダーの位置。
pub const LAN_L4_OFF: usize = LAN_IP_OFF + 20;
/// WAN から届いたフレームの内側 IPv4 ヘッダーの位置。
pub const WAN_IP_OFF: usize = ETH_LEN + IPV6_LEN;
/// WAN から届いたフレームの内側 L4 ヘッダーの位置。
pub const WAN_L4_OFF: usize = WAN_IP_OFF + 20;

pub const ETHERTYPE_IPV4: u16 = 0x0800;
pub const ETHERTYPE_IPV6: u16 = 0x86DD;
/// IPv6 の Next Header：IPv4（IPv4-in-IPv6）。
pub const NEXT_HEADER_IPIP: u8 = 4;
/// カプセル化で付ける IPv6 ヘッダーの Hop Limit。
pub const TUNNEL_HOP_LIMIT: u8 = 64;

const PROTO_ICMP: u8 = 1;
const PROTO_TCP: u8 = 6;
const PROTO_UDP: u8 = 17;

pub const TCP_FIN: u8 = 0x01;
pub const TCP_SYN: u8 = 0x02;
pub const TCP_RST: u8 = 0x04;
pub const TCP_ACK: u8 = 0x10;

const ICMP_ECHO_REPLY: u8 = 0;
const ICMP_ECHO_REQUEST: u8 = 8;

/// LAN から届いた、NAT の対象のパケット。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LanFlow {
    pub proto: Proto,
    /// 内側の送信元 IPv4 アドレス。
    pub src: [u8; 4],
    /// 内側の送信元ポート（ICMP echo は ID）。
    pub port: u16,
    /// 相手（宛先）の IPv4 アドレス。
    pub dst: [u8; 4],
    /// 相手のポート（ICMP echo は 0）。
    pub dport: u16,
    /// TCP のフラグ（TCP 以外は 0）。
    pub tcp_flags: u8,
    /// IPv4 の Total Length（カプセル化後の IPv6 の Payload Length になる）。
    pub total_len: u16,
}

/// LAN からの受信の判定の結果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanVerdict {
    /// 元のパケットのまま通常経路へ渡す。
    Pass(Stat),
    /// 破棄する。
    Drop(Stat),
    /// NAT とカプセル化の対象。
    Nat(LanFlow),
}

/// WAN から届いた、NAT の戻しの対象のパケット。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WanFlow {
    /// NAT 表を選ぶプロトコル（ICMP エラーでは、含まれている元パケットのプロトコル）。
    pub proto: Proto,
    /// NAT 表の位置。`cfg.xdp_slots` 未満。
    pub slot: u32,
    /// 相手の IPv4 アドレス（送信元。ICMP エラーでは、含まれている元パケットの宛先）。
    pub remote_ip: [u8; 4],
    /// 相手のポート（ICMP echo は 0）。
    pub remote_port: u16,
    /// TCP のフラグ（TCP 以外と ICMP エラーは 0）。
    pub tcp_flags: u8,
    /// ICMP エラー（含まれている元パケットのヘッダーも書き換える）。
    pub icmp_error: bool,
}

impl WanFlow {
    /// 外から始まる TCP の SYN（ACK なし）。固定の割り当て（ポート開放）宛て以外は破棄する
    /// （`wan_drop_tcp_syn`）。ICMP エラーは `tcp_flags` が 0 なので当たらない。
    #[inline(always)]
    pub const fn unsolicited_syn(&self) -> bool {
        self.tcp_flags & (TCP_SYN | TCP_ACK) == TCP_SYN
    }
}

/// WAN からの受信の判定の結果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WanVerdict {
    Pass(Stat),
    Drop(Stat),
    /// デカプセル化と NAT の戻しの対象。
    Nat(WanFlow),
}

#[inline(always)]
fn eq16(a: &[u8; 16], b: &[u8; 16]) -> bool {
    // memcmp の呼び出しにならないように、u64 2 個の比較にする
    let hi = |x: &[u8; 16]| u64::from_ne_bytes([x[0], x[1], x[2], x[3], x[4], x[5], x[6], x[7]]);
    let lo =
        |x: &[u8; 16]| u64::from_ne_bytes([x[8], x[9], x[10], x[11], x[12], x[13], x[14], x[15]]);
    hi(a) == hi(b) && lo(a) == lo(b)
}

#[inline(always)]
fn eq4(a: [u8; 4], b: [u8; 4]) -> bool {
    u32::from_ne_bytes(a) == u32::from_ne_bytes(b)
}

/// LAN から受信したフレーム（Ethernet ヘッダーから）を判定する。パケットは変更しない。
#[inline(always)]
pub fn classify_lan<P: Packet + ?Sized>(p: &P, cfg: &DpConfig) -> LanVerdict {
    use LanVerdict::{Drop, Nat, Pass};
    use Stat::*;

    if cfg.flags & DP_FLAG_ENABLED == 0 {
        return Pass(LanPassDisabled);
    }
    let Some(h) = p.bytes::<LAN_L4_OFF>(0) else {
        return Pass(LanPassNotIpv4);
    };
    if be16([h[12], h[13]]) != ETHERTYPE_IPV4 || h[14] >> 4 != 4 {
        return Pass(LanPassNotIpv4);
    }
    // 宛先 MAC がブロードキャスト・マルチキャスト
    if h[0] & 1 != 0 {
        return Pass(LanPassLocal);
    }
    if h[14] & 0x0F != 5 {
        return Pass(LanPassOptions);
    }
    if be16([h[20], h[21]]) & 0x3FFF != 0 {
        return Pass(LanPassFragment);
    }
    let src = [h[26], h[27], h[28], h[29]];
    let dst = [h[30], h[31], h[32], h[33]];
    // ルーター自身・LAN 側のサブネット宛て、マルチキャスト、0.0.0.0/8、127.0.0.0/8、
    // 共有 IPv4 アドレス宛て（ヘアピン）は NAT しない
    if dst[0] >= 224 || dst[0] == 0 || dst[0] == 127 || eq4(dst, cfg.ipv4) || eq4(src, cfg.ipv4) {
        return Pass(LanPassLocal);
    }
    let mut i = 0;
    while i < cfg.local.len() {
        if cfg.local[i].contains(dst) {
            return Pass(LanPassLocal);
        }
        i += 1;
    }
    let total_len = be16([h[16], h[17]]);
    if total_len > cfg.tunnel_mtu {
        return Pass(LanPassTooBig);
    }
    if h[22] <= 1 {
        return Pass(LanPassTtl);
    }

    let (proto, port, dport, tcp_flags) = match h[23] {
        PROTO_TCP => {
            let Some(l4) = p.bytes::<20>(LAN_L4_OFF) else {
                return Pass(LanPassTruncated);
            };
            (
                Proto::Tcp,
                be16([l4[0], l4[1]]),
                be16([l4[2], l4[3]]),
                l4[13],
            )
        }
        PROTO_UDP => {
            let Some(l4) = p.bytes::<8>(LAN_L4_OFF) else {
                return Pass(LanPassTruncated);
            };
            (Proto::Udp, be16([l4[0], l4[1]]), be16([l4[2], l4[3]]), 0)
        }
        PROTO_ICMP => {
            let Some(l4) = p.bytes::<8>(LAN_L4_OFF) else {
                return Pass(LanPassTruncated);
            };
            if l4[0] != ICMP_ECHO_REQUEST {
                return Drop(LanDropIcmp);
            }
            (Proto::Icmp, be16([l4[4], l4[5]]), 0, 0)
        }
        _ => return Pass(LanPassProto),
    };
    Nat(LanFlow {
        proto,
        src,
        port,
        dst,
        dport,
        tcp_flags,
        total_len,
    })
}

/// WAN から受信したフレーム（Ethernet ヘッダーから）を判定する。パケットは変更しない。
#[inline(always)]
pub fn classify_wan<P: Packet + ?Sized>(p: &P, cfg: &DpConfig) -> WanVerdict {
    use Stat::*;
    use WanVerdict::{Drop, Nat, Pass};

    if cfg.flags & DP_FLAG_ENABLED == 0 {
        return Pass(WanPassDisabled);
    }
    // Ethernet + 外側 IPv6
    let Some(h) = p.bytes::<WAN_IP_OFF>(0) else {
        return Pass(WanPassNotIpv6);
    };
    if be16([h[12], h[13]]) != ETHERTYPE_IPV6 || h[ETH_LEN] >> 4 != 6 {
        return Pass(WanPassNotIpv6);
    }
    if h[ETH_LEN + 6] != NEXT_HEADER_IPIP {
        return Pass(WanPassIpv6Other);
    }
    let src = [
        h[22], h[23], h[24], h[25], h[26], h[27], h[28], h[29], h[30], h[31], h[32], h[33], h[34],
        h[35], h[36], h[37],
    ];
    let dst = [
        h[38], h[39], h[40], h[41], h[42], h[43], h[44], h[45], h[46], h[47], h[48], h[49], h[50],
        h[51], h[52], h[53],
    ];
    if !eq16(&src, &cfg.br_addr) || !eq16(&dst, &cfg.ce_addr) {
        return Pass(WanPassNotTunnel);
    }

    // 内側 IPv4
    let Some(ip) = p.bytes::<20>(WAN_IP_OFF) else {
        return Pass(WanPassTruncated);
    };
    if ip[0] >> 4 != 4 {
        return Drop(WanDropMalformed);
    }
    if ip[0] & 0x0F != 5 {
        return Pass(WanPassInnerOptions);
    }
    let frag = be16([ip[6], ip[7]]);
    // 先頭以外の断片にはポートが無いので、通常経路に任せる
    if frag & 0x1FFF != 0 {
        return Pass(WanPassInnerFragment);
    }
    let first_fragment = frag & 0x2000 != 0;
    if !eq4([ip[16], ip[17], ip[18], ip[19]], cfg.ipv4) {
        return Drop(WanDropInnerDst);
    }

    let mut tcp_flags = 0;
    let mut icmp_error = false;
    let mut echo_request = false;
    let mut remote_ip = [ip[12], ip[13], ip[14], ip[15]];
    let mut remote_port = 0;
    let (proto, port) = match ip[9] {
        PROTO_UDP => {
            let Some(l4) = p.bytes::<8>(WAN_L4_OFF) else {
                return Pass(WanPassTruncated);
            };
            remote_port = be16([l4[0], l4[1]]);
            (Proto::Udp, be16([l4[2], l4[3]]))
        }
        PROTO_TCP => {
            let Some(l4) = p.bytes::<20>(WAN_L4_OFF) else {
                return Pass(WanPassTruncated);
            };
            tcp_flags = l4[13];
            remote_port = be16([l4[0], l4[1]]);
            (Proto::Tcp, be16([l4[2], l4[3]]))
        }
        PROTO_ICMP => {
            let Some(icmp) = p.bytes::<8>(WAN_L4_OFF) else {
                return Pass(WanPassTruncated);
            };
            match icmp[0] {
                // echo reply・echo request：ID をポートとして扱う
                ICMP_ECHO_REPLY => (Proto::Icmp, be16([icmp[4], icmp[5]])),
                ICMP_ECHO_REQUEST => {
                    echo_request = true;
                    (Proto::Icmp, be16([icmp[4], icmp[5]]))
                }
                // エラー（Destination Unreachable・Time Exceeded・Parameter Problem）：
                // 含まれている元パケット（自分が送信したもの）の送信元アドレスと送信元ポートで判定する
                3 | 11 | 12 => {
                    let Some(o) = p.bytes::<28>(WAN_L4_OFF + 8) else {
                        return Pass(WanPassTruncated);
                    };
                    if o[0] >> 4 != 4 {
                        return Drop(WanDropIcmp);
                    }
                    if o[0] & 0x0F != 5 {
                        return Pass(WanPassInnerOptions);
                    }
                    if !eq4([o[12], o[13], o[14], o[15]], cfg.ipv4) {
                        return Drop(WanDropIcmp);
                    }
                    icmp_error = true;
                    // 相手は、元パケットの宛先
                    remote_ip = [o[16], o[17], o[18], o[19]];
                    match o[9] {
                        PROTO_TCP => {
                            remote_port = be16([o[22], o[23]]);
                            (Proto::Tcp, be16([o[20], o[21]]))
                        }
                        PROTO_UDP => {
                            remote_port = be16([o[22], o[23]]);
                            (Proto::Udp, be16([o[20], o[21]]))
                        }
                        // 元パケットが echo request のときだけ（ID は ICMP ヘッダーの 4 バイト目から）
                        PROTO_ICMP if o[20] == ICMP_ECHO_REQUEST => {
                            (Proto::Icmp, be16([o[24], o[25]]))
                        }
                        _ => return Drop(WanDropIcmp),
                    }
                }
                _ => return Drop(WanDropIcmp),
            }
        }
        _ => return Drop(WanDropProto),
    };

    let Some(slot) = cfg.ports.slot(port) else {
        return Drop(WanDropPort);
    };
    // 通常経路に残した範囲のポートは、元のパケットのまま ip6tnl と conntrack に任せる
    if slot >= cfg.xdp_slots {
        return Pass(if first_fragment {
            WanPassInnerFragment
        } else {
            WanPassKernelPort
        });
    }
    if first_fragment {
        return Drop(WanDropFragment);
    }
    // 外からの echo request は LAN へ通さない。外からの TCP の SYN（ACK なし）は、NAT 表を引いた後で
    // 判定する（固定の割り当て＝ポート開放宛てだけ通す。[`WanFlow::unsolicited_syn`]）
    if echo_request {
        return Drop(WanDropIcmp);
    }
    if ip[8] <= 1 {
        return Drop(WanDropTtl);
    }
    Nat(WanFlow {
        proto,
        slot,
        remote_ip,
        remote_port,
        tcp_flags: if icmp_error { 0 } else { tcp_flags },
        icmp_error,
    })
}

/// 書き換えるアドレスとポートの向き。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    /// 送信元（LAN → WAN）。
    Src,
    /// 宛先（WAN → LAN）。
    Dst,
}

/// IPv4 ヘッダー（`ip_off` から、オプションなし）のアドレスと、L4 のポート（ICMP echo は ID）を
/// 書き換え、TTL を 1 減らし、チェックサムを差分で更新する。
///
/// - IPv4 ヘッダーのチェックサム：アドレスと TTL の変更分
/// - TCP・UDP：疑似ヘッダー（アドレス）とポートの変更分。UDP のチェックサム 0（計算なし）は
///   0 のままにし、更新の結果が 0 になったら 0xFFFF にする
/// - ICMP echo：ID の変更分（疑似ヘッダーは無い）
///
/// ヘッダーがパケットに収まっていなければ `false`（判定の後に呼ぶので通常は起きない）。
#[inline(always)]
pub fn rewrite_l4<P: PacketMut + ?Sized>(
    p: &mut P,
    ip_off: usize,
    dir: Dir,
    proto: Proto,
    new_ip: [u8; 4],
    new_port: u16,
) -> bool {
    let Some(addr_delta) = rewrite_ip(p, ip_off, dir, new_ip) else {
        return false;
    };
    let l4 = ip_off + 20;
    let new = new_port.to_be_bytes();
    match proto {
        Proto::Tcp => {
            let Some(t) = p.bytes_mut::<20>(l4) else {
                return false;
            };
            let old = match dir {
                Dir::Src => [t[0], t[1]],
                Dir::Dst => [t[2], t[3]],
            };
            match dir {
                Dir::Src => [t[0], t[1]] = new,
                Dir::Dst => [t[2], t[3]] = new,
            }
            let c = addr_delta
                .replace(be16(old), new_port)
                .apply(be16([t[16], t[17]]));
            [t[16], t[17]] = c.to_be_bytes();
        }
        Proto::Udp => {
            let Some(u) = p.bytes_mut::<8>(l4) else {
                return false;
            };
            let old = match dir {
                Dir::Src => [u[0], u[1]],
                Dir::Dst => [u[2], u[3]],
            };
            match dir {
                Dir::Src => [u[0], u[1]] = new,
                Dir::Dst => [u[2], u[3]] = new,
            }
            let csum = be16([u[6], u[7]]);
            if csum != 0 {
                let c = addr_delta.replace(be16(old), new_port).apply(csum);
                [u[6], u[7]] = (if c == 0 { 0xFFFF } else { c }).to_be_bytes();
            }
        }
        Proto::Icmp => {
            let Some(i) = p.bytes_mut::<8>(l4) else {
                return false;
            };
            let old = [i[4], i[5]];
            [i[4], i[5]] = new;
            let c = CsumDelta::new()
                .replace(be16(old), new_port)
                .apply(be16([i[2], i[3]]));
            [i[2], i[3]] = c.to_be_bytes();
        }
    }
    true
}

/// IPv4 ヘッダーのアドレスを書き換え、TTL を 1 減らし、ヘッダーのチェックサムを更新する。
/// アドレスの変更分（L4 の疑似ヘッダーの更新に使う）を返す。
#[inline(always)]
fn rewrite_ip<P: PacketMut + ?Sized>(
    p: &mut P,
    ip_off: usize,
    dir: Dir,
    new_ip: [u8; 4],
) -> Option<CsumDelta> {
    let ip = p.bytes_mut::<20>(ip_off)?;
    let old_ip = match dir {
        Dir::Src => [ip[12], ip[13], ip[14], ip[15]],
        Dir::Dst => [ip[16], ip[17], ip[18], ip[19]],
    };
    match dir {
        Dir::Src => [ip[12], ip[13], ip[14], ip[15]] = new_ip,
        Dir::Dst => [ip[16], ip[17], ip[18], ip[19]] = new_ip,
    }
    let addr_delta = CsumDelta::new().replace4(old_ip, new_ip);
    // TTL はプロトコル番号と同じ 16 ビットの語に入っている
    let old_ttl = be16([ip[8], ip[9]]);
    ip[8] = ip[8].wrapping_sub(1);
    let c = addr_delta
        .replace(old_ttl, be16([ip[8], ip[9]]))
        .apply(be16([ip[10], ip[11]]));
    [ip[10], ip[11]] = c.to_be_bytes();
    Some(addr_delta)
}

/// WAN から届いた ICMP エラーを LAN の端末宛てに書き換える。
///
/// 外側の IPv4 ヘッダーの宛先に加えて、ICMP に含まれている元パケット（自分が送信したもの）の
/// 送信元アドレスと送信元ポート（echo request は ID）を内側の値に戻す。元パケットの IPv4 ヘッダーの
/// チェックサム、先頭 8 バイトに入っている UDP・ICMP のチェックサム、ICMP エラー自体の
/// チェックサムを差分で更新する（TCP のチェックサムは先頭 8 バイトに入らないので変更しない）。
#[inline(always)]
pub fn rewrite_icmp_error<P: PacketMut + ?Sized>(
    p: &mut P,
    ip_off: usize,
    orig_proto: Proto,
    new_ip: [u8; 4],
    new_port: u16,
) -> bool {
    if rewrite_ip(p, ip_off, Dir::Dst, new_ip).is_none() {
        return false;
    }
    let icmp_off = ip_off + 20;
    let Some(o) = p.bytes_mut::<28>(icmp_off + 8) else {
        return false;
    };
    let new = new_port.to_be_bytes();
    // ICMP エラーのチェックサムに効く変更分
    let mut icmp_delta = CsumDelta::new();

    let old_ip = [o[12], o[13], o[14], o[15]];
    [o[12], o[13], o[14], o[15]] = new_ip;
    let addr_delta = CsumDelta::new().replace4(old_ip, new_ip);
    icmp_delta = icmp_delta.replace4(old_ip, new_ip);

    let old_csum = be16([o[10], o[11]]);
    let new_csum = addr_delta.apply(old_csum);
    [o[10], o[11]] = new_csum.to_be_bytes();
    icmp_delta = icmp_delta.replace(old_csum, new_csum);

    match orig_proto {
        Proto::Tcp => {
            let old = be16([o[20], o[21]]);
            [o[20], o[21]] = new;
            icmp_delta = icmp_delta.replace(old, new_port);
        }
        Proto::Udp => {
            let old = be16([o[20], o[21]]);
            [o[20], o[21]] = new;
            icmp_delta = icmp_delta.replace(old, new_port);
            let old_csum = be16([o[26], o[27]]);
            if old_csum != 0 {
                let c = addr_delta.replace(old, new_port).apply(old_csum);
                let c = if c == 0 { 0xFFFF } else { c };
                [o[26], o[27]] = c.to_be_bytes();
                icmp_delta = icmp_delta.replace(old_csum, c);
            }
        }
        Proto::Icmp => {
            let old = be16([o[24], o[25]]);
            [o[24], o[25]] = new;
            icmp_delta = icmp_delta.replace(old, new_port);
            let old_csum = be16([o[22], o[23]]);
            let c = CsumDelta::new().replace(old, new_port).apply(old_csum);
            [o[22], o[23]] = c.to_be_bytes();
            icmp_delta = icmp_delta.replace(old_csum, c);
        }
    }

    let Some(icmp) = p.bytes_mut::<8>(icmp_off) else {
        return false;
    };
    let c = icmp_delta.apply(be16([icmp[2], icmp[3]]));
    [icmp[2], icmp[3]] = c.to_be_bytes();
    true
}

/// TCP ヘッダーの最大長（オプション 40 バイトを含む）。
const TCP_MAX_HEADER_LEN: usize = 60;

/// TCP ヘッダー（`tcp_off` から）の MSS オプションが `max` より大きければ `max` に書き換え、
/// チェックサムを差分で更新する。書き換えたら `true`。
///
/// SYN かどうかは呼び出し側で確認する。オプションが壊れている場合は何もしない。
///
/// オプション領域を 1 バイトずつ順に進み、オプションの本体は `skip` で読み飛ばす。
/// パケットを読む位置がループの回数だけで決まるので、eBPF の検証器が調べる状態が増えない
/// （オプションの長さを位置に足していく書き方は、カーネル 6.8 の検証器で命令数の上限を超えた）。
#[inline(always)]
pub fn clamp_tcp_mss<P: PacketMut + ?Sized>(p: &mut P, tcp_off: usize, max: u16) -> bool {
    let Some(b) = p.bytes::<1>(tcp_off + 12) else {
        return false;
    };
    let header_len = ((b[0] >> 4) as usize) * 4;
    let mut skip = 0u32;
    let mut i = 20usize;
    while i < TCP_MAX_HEADER_LEN {
        // 残りが 4 バイト未満なら MSS オプションは入らない
        if i + 4 > header_len {
            return false;
        }
        if skip > 0 {
            skip -= 1;
            i += 1;
            continue;
        }
        let Some(opt) = p.bytes::<4>(tcp_off + i) else {
            return false;
        };
        let (kind, len) = (opt[0], opt[1]);
        if kind == 0 {
            return false; // End of Option List
        }
        if kind == 1 {
            i += 1; // NOP
            continue;
        }
        if len < 2 {
            return false;
        }
        if kind == 2 && len == 4 {
            let old = be16([opt[2], opt[3]]);
            if old <= max {
                return false;
            }
            let Some(csum) = p.bytes::<2>(tcp_off + 16) else {
                return false;
            };
            let new_csum = CsumDelta::new().replace(old, max).apply(be16(*csum));
            let Some(opt) = p.bytes_mut::<4>(tcp_off + i) else {
                return false;
            };
            [opt[2], opt[3]] = max.to_be_bytes();
            let Some(csum) = p.bytes_mut::<2>(tcp_off + 16) else {
                return false;
            };
            *csum = new_csum.to_be_bytes();
            return true;
        }
        // このオプションの残り（len - 1 バイト）を読み飛ばす
        skip = len as u32 - 1;
        i += 1;
    }
    false
}

/// カプセル化で先頭に付ける「Ethernet + IPv6」ヘッダー（54 バイト）を書き込む。
///
/// `eth` は Ethernet ヘッダーの先頭 12 バイト（宛先・送信元の MAC アドレス）、`payload_len` は
/// 内側の IPv4 パケットの長さ。Traffic Class と Flow Label は 0 にする。
#[inline(always)]
pub fn write_tunnel_header(
    h: &mut [u8; WAN_IP_OFF],
    eth: &[u8; 12],
    cfg: &DpConfig,
    payload_len: u16,
) {
    let mut i = 0;
    while i < 12 {
        h[i] = eth[i];
        i += 1;
    }
    [h[12], h[13]] = ETHERTYPE_IPV6.to_be_bytes();
    [h[14], h[15], h[16], h[17]] = [0x60, 0, 0, 0];
    [h[18], h[19]] = payload_len.to_be_bytes();
    h[20] = NEXT_HEADER_IPIP;
    h[21] = TUNNEL_HOP_LIMIT;
    let mut i = 0;
    while i < 16 {
        h[22 + i] = cfg.ce_addr[i];
        h[38 + i] = cfg.br_addr[i];
        i += 1;
    }
}

#[cfg(test)]
mod tests;
