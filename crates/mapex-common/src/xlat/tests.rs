extern crate std;
use std::vec;
use std::vec::Vec;

use super::*;
use crate::PortSet;
use crate::csum::testutil::{fill_checksums, ipv4_header_ok, l4_ok};
use crate::nat::{LocalPrefix, MAX_LOCAL_PREFIXES};

const BR: [u8; 16] = [
    0x20, 0x01, 0x0d, 0xb8, 0xff, 0xff, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
];
// 2001:db8:42:a700:0:c000:242:a7（学習用の仮ルール、rfc7597）
const CE: [u8; 16] = [
    0x20, 0x01, 0x0d, 0xb8, 0x00, 0x42, 0xa7, 0x00, 0, 0, 0xc0, 0x00, 0x02, 0x42, 0x00, 0xa7,
];
const MY_V4: [u8; 4] = [192, 0, 2, 66];
const PEER_V4: [u8; 4] = [203, 0, 113, 10];
const HOST_V4: [u8; 4] = [192, 168, 1, 10];
/// 自分のポート（PSID 167、A=1、j=0）。slot 0。
const MY_PORT: u16 = 6768;
/// 通常経路に残した範囲のポート（A=15。slot 224）。
const KERNEL_PORT: u16 = 15 * 4096 + 167 * 16;
/// 別の契約者のポート（PSID 168）。
const OTHER_PORT: u16 = 6784;

fn cfg() -> DpConfig {
    let mut local = [LocalPrefix::UNUSED; MAX_LOCAL_PREFIXES];
    local[0] = LocalPrefix {
        addr: [192, 168, 1, 0],
        mask: [255, 255, 255, 0],
    };
    DpConfig {
        br_addr: BR,
        ce_addr: CE,
        ipv4: MY_V4,
        ports: PortSet::new(4, 8, 167).unwrap(),
        xdp_slots: 224,
        wan_ifindex: 7,
        mss: 1420,
        tunnel_mtu: 1460,
        flags: DP_FLAG_ENABLED,
        pad: 0,
        local,
    }
}

/// チェックサムの正しい IPv4 パケットを作る。
fn ipv4(src: [u8; 4], dst: [u8; 4], proto: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = vec![0x45, 0, 0, 0, 0x12, 0x34, 0x40, 0, 64, proto, 0, 0];
    let total = (20 + payload.len()) as u16;
    v[2..4].copy_from_slice(&total.to_be_bytes());
    v.extend_from_slice(&src);
    v.extend_from_slice(&dst);
    v.extend_from_slice(payload);
    fill_checksums(&mut v);
    v
}

fn udp(sport: u16, dport: u16) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&sport.to_be_bytes());
    v.extend_from_slice(&dport.to_be_bytes());
    v.extend_from_slice(&[0, 13, 0, 0, b'm', b'a', b'p', b'e', b'x']);
    v
}

fn tcp(sport: u16, dport: u16, flags: u8, options: &[u8]) -> Vec<u8> {
    assert_eq!(options.len() % 4, 0);
    let mut v = Vec::new();
    v.extend_from_slice(&sport.to_be_bytes());
    v.extend_from_slice(&dport.to_be_bytes());
    v.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 0]);
    v.push((((20 + options.len()) / 4) as u8) << 4);
    v.push(flags);
    v.extend_from_slice(&[0xff, 0xff, 0, 0, 0, 0]);
    v.extend_from_slice(options);
    v.extend_from_slice(b"data");
    v
}

fn icmp(kind: u8, id: u16, rest: &[u8]) -> Vec<u8> {
    let mut v = vec![kind, 0, 0, 0];
    v.extend_from_slice(&id.to_be_bytes());
    v.extend_from_slice(&[0, 1]);
    v.extend_from_slice(rest);
    v
}

const ETH_LAN: [u8; 12] = [2, 0, 0, 0, 0, 1, 2, 0, 0, 0, 0, 0x10];

/// LAN から届くフレーム（Ethernet + IPv4）。
fn lan_frame(ip: &[u8]) -> Vec<u8> {
    let mut v = ETH_LAN.to_vec();
    v.extend_from_slice(&[0x08, 0x00]);
    v.extend_from_slice(ip);
    v
}

/// WAN から届くフレーム（Ethernet + IPv6 + 内側）。
fn wan_frame_from(src: [u8; 16], dst: [u8; 16], next: u8, inner: &[u8]) -> Vec<u8> {
    let mut v = vec![2, 0, 0, 0, 0, 2, 2, 0, 0, 0, 0, 0x20, 0x86, 0xDD];
    v.extend_from_slice(&[0x60, 0, 0, 0]);
    v.extend_from_slice(&(inner.len() as u16).to_be_bytes());
    v.extend_from_slice(&[next, 63]);
    v.extend_from_slice(&src);
    v.extend_from_slice(&dst);
    v.extend_from_slice(inner);
    v
}

fn wan_frame(inner: &[u8]) -> Vec<u8> {
    wan_frame_from(BR, CE, 4, inner)
}

fn lan(f: &[u8]) -> LanVerdict {
    classify_lan(f, &cfg())
}

/// 判定の結果から相手（remote）を除く。相手は `wan_remote_*` のテストで別に確認する。
fn no_remote(v: WanVerdict) -> WanVerdict {
    match v {
        WanVerdict::Nat(flow) => WanVerdict::Nat(WanFlow {
            remote_ip: [0; 4],
            remote_port: 0,
            ..flow
        }),
        other => other,
    }
}

fn wan(f: &[u8]) -> WanVerdict {
    no_remote(classify_wan(f, &cfg()))
}

/// 相手を含めた判定の結果。
fn wan_flow(f: &[u8]) -> WanFlow {
    match classify_wan(f, &cfg()) {
        WanVerdict::Nat(flow) => flow,
        other => panic!("{other:?}"),
    }
}

fn wan_nat(proto: Proto, slot: u32, tcp_flags: u8) -> WanVerdict {
    WanVerdict::Nat(WanFlow {
        proto,
        slot,
        remote_ip: [0; 4],
        remote_port: 0,
        tcp_flags,
        icmp_error: false,
    })
}

// ---- classify_lan ------------------------------------------------------

#[test]
fn lan_tcp_udp_icmp_are_nat_targets() {
    let f = lan_frame(&ipv4(HOST_V4, PEER_V4, 17, &udp(40000, 53)));
    assert_eq!(
        lan(&f),
        LanVerdict::Nat(LanFlow {
            proto: Proto::Udp,
            src: HOST_V4,
            port: 40000,
            dst: PEER_V4,
            dport: 53,
            tcp_flags: 0,
            total_len: 33
        })
    );
    let f = lan_frame(&ipv4(HOST_V4, PEER_V4, 6, &tcp(40001, 443, TCP_SYN, &[])));
    assert_eq!(
        lan(&f),
        LanVerdict::Nat(LanFlow {
            proto: Proto::Tcp,
            src: HOST_V4,
            port: 40001,
            dst: PEER_V4,
            dport: 443,
            tcp_flags: TCP_SYN,
            total_len: 44
        })
    );
    let f = lan_frame(&ipv4(HOST_V4, PEER_V4, 1, &icmp(8, 777, b"ping")));
    assert_eq!(
        lan(&f),
        LanVerdict::Nat(LanFlow {
            proto: Proto::Icmp,
            src: HOST_V4,
            port: 777,
            dst: PEER_V4,
            dport: 0,
            tcp_flags: 0,
            total_len: 32
        })
    );
}

#[test]
fn lan_disabled_and_non_ipv4_pass() {
    let ip = ipv4(HOST_V4, PEER_V4, 17, &udp(40000, 53));
    let mut c = cfg();
    c.flags = 0;
    assert_eq!(
        classify_lan(&lan_frame(&ip)[..], &c),
        LanVerdict::Pass(Stat::LanPassDisabled)
    );
    // ARP、IPv6、VLAN タグ付き
    for ethertype in [[0x08, 0x06], [0x86, 0xDD], [0x81, 0x00]] {
        let mut f = lan_frame(&ip);
        f[12..14].copy_from_slice(&ethertype);
        assert_eq!(lan(&f), LanVerdict::Pass(Stat::LanPassNotIpv4));
    }
    assert_eq!(
        lan(&lan_frame(&ip)[..33]),
        LanVerdict::Pass(Stat::LanPassNotIpv4)
    );
    assert_eq!(lan(&[]), LanVerdict::Pass(Stat::LanPassNotIpv4));
    let mut f = lan_frame(&ip);
    f[14] = 0x65;
    assert_eq!(lan(&f), LanVerdict::Pass(Stat::LanPassNotIpv4));
}

#[test]
fn lan_local_destinations_pass() {
    // ルーター自身・LAN 内、マルチキャスト、ブロードキャスト、ヘアピン
    for dst in [
        [192, 168, 1, 1],
        [192, 168, 1, 255],
        [224, 0, 0, 251],
        [255, 255, 255, 255],
        [0, 0, 0, 0],
        [127, 0, 0, 1],
        MY_V4,
    ] {
        let f = lan_frame(&ipv4(HOST_V4, dst, 17, &udp(40000, 53)));
        assert_eq!(lan(&f), LanVerdict::Pass(Stat::LanPassLocal), "{dst:?}");
    }
    // 宛先 MAC がブロードキャスト
    let mut f = lan_frame(&ipv4(HOST_V4, PEER_V4, 17, &udp(40000, 53)));
    f[0] = 0xff;
    assert_eq!(lan(&f), LanVerdict::Pass(Stat::LanPassLocal));
    // 送信元が共有 IPv4 アドレス
    let f = lan_frame(&ipv4(MY_V4, PEER_V4, 17, &udp(40000, 53)));
    assert_eq!(lan(&f), LanVerdict::Pass(Stat::LanPassLocal));
    // 設定した 2 つ目の範囲
    let mut c = cfg();
    c.local[1] = LocalPrefix {
        addr: [198, 51, 100, 0],
        mask: [255, 255, 255, 0],
    };
    let f = lan_frame(&ipv4(HOST_V4, [198, 51, 100, 7], 17, &udp(40000, 53)));
    assert_eq!(
        classify_lan(&f[..], &c),
        LanVerdict::Pass(Stat::LanPassLocal)
    );
    assert!(matches!(lan(&f), LanVerdict::Nat(_)));
}

#[test]
fn lan_special_packets_go_to_normal_path() {
    let ip = ipv4(HOST_V4, PEER_V4, 17, &udp(40000, 53));
    let mut f = lan_frame(&ip);
    f[14] = 0x46;
    assert_eq!(lan(&f), LanVerdict::Pass(Stat::LanPassOptions));
    for (flags, pass) in [
        ([0x20, 0x00], true),
        ([0x00, 0xb9], true),
        ([0x40, 0x00], false),
        ([0, 0], false),
    ] {
        let mut f = lan_frame(&ip);
        f[20..22].copy_from_slice(&flags);
        assert_eq!(
            lan(&f) == LanVerdict::Pass(Stat::LanPassFragment),
            pass,
            "{flags:?}"
        );
    }
    // トンネルの MTU（1460）ちょうどは対象、1 バイト超えると通常経路
    for (total, pass) in [(1460u16, false), (1461, true), (1500, true)] {
        let mut f = lan_frame(&ip);
        f[16..18].copy_from_slice(&total.to_be_bytes());
        assert_eq!(
            lan(&f) == LanVerdict::Pass(Stat::LanPassTooBig),
            pass,
            "{total}"
        );
    }
    for (ttl, pass) in [(0u8, true), (1, true), (2, false)] {
        let mut f = lan_frame(&ip);
        f[22] = ttl;
        assert_eq!(lan(&f) == LanVerdict::Pass(Stat::LanPassTtl), pass, "{ttl}");
    }
    // GRE、ESP
    for proto in [47, 50] {
        let f = lan_frame(&ipv4(HOST_V4, PEER_V4, proto, &udp(1, 2)));
        assert_eq!(lan(&f), LanVerdict::Pass(Stat::LanPassProto));
    }
    // 途中で切れている
    let f = lan_frame(&ip);
    assert_eq!(
        lan(&f[..LAN_L4_OFF + 7]),
        LanVerdict::Pass(Stat::LanPassTruncated)
    );
    let f = lan_frame(&ipv4(HOST_V4, PEER_V4, 6, &tcp(1, 2, 0, &[])));
    assert_eq!(
        lan(&f[..LAN_L4_OFF + 19]),
        LanVerdict::Pass(Stat::LanPassTruncated)
    );
    // echo request 以外の ICMP
    for kind in [0, 3, 11, 13] {
        let f = lan_frame(&ipv4(HOST_V4, PEER_V4, 1, &icmp(kind, 1, &[])));
        assert_eq!(lan(&f), LanVerdict::Drop(Stat::LanDropIcmp));
    }
}

// ---- classify_wan ------------------------------------------------------

#[test]
fn wan_disabled_config_passes_everything() {
    let f = wan_frame(&ipv4(PEER_V4, MY_V4, 17, &udp(53, MY_PORT)));
    let mut c = cfg();
    c.flags = 0;
    assert_eq!(
        classify_wan(&f[..], &c),
        WanVerdict::Pass(Stat::WanPassDisabled)
    );
}

#[test]
fn wan_own_port_gives_slot() {
    assert_eq!(
        wan(&wan_frame(&ipv4(PEER_V4, MY_V4, 17, &udp(53, MY_PORT)))),
        wan_nat(Proto::Udp, 0, 0)
    );
    assert_eq!(
        wan(&wan_frame(&ipv4(
            PEER_V4,
            MY_V4,
            17,
            &udp(53, MY_PORT + 4096 + 3)
        ))),
        wan_nat(Proto::Udp, 19, 0)
    );
    // XDP が使う最後の slot（223）
    let last = 14 * 4096 + 167 * 16 + 15;
    assert_eq!(
        wan(&wan_frame(&ipv4(PEER_V4, MY_V4, 17, &udp(53, last)))),
        wan_nat(Proto::Udp, 223, 0)
    );
    let f = wan_frame(&ipv4(PEER_V4, MY_V4, 6, &tcp(443, MY_PORT, TCP_ACK, &[])));
    assert_eq!(wan(&f), wan_nat(Proto::Tcp, 0, TCP_ACK));
    let f = wan_frame(&ipv4(
        PEER_V4,
        MY_V4,
        6,
        &tcp(443, MY_PORT, TCP_SYN | TCP_ACK, &[]),
    ));
    assert_eq!(wan(&f), wan_nat(Proto::Tcp, 0, TCP_SYN | TCP_ACK));
    assert_eq!(
        wan(&wan_frame(&ipv4(
            PEER_V4,
            MY_V4,
            1,
            &icmp(0, MY_PORT + 1, &[])
        ))),
        wan_nat(Proto::Icmp, 1, 0)
    );
}

#[test]
fn wan_kernel_range_passes_untouched() {
    for port in [KERNEL_PORT, KERNEL_PORT + 15] {
        assert_eq!(
            wan(&wan_frame(&ipv4(PEER_V4, MY_V4, 17, &udp(53, port)))),
            WanVerdict::Pass(Stat::WanPassKernelPort)
        );
        // SYN も echo request も、通常経路の範囲なら判断を任せる
        let f = wan_frame(&ipv4(PEER_V4, MY_V4, 6, &tcp(443, port, TCP_SYN, &[])));
        assert_eq!(wan(&f), WanVerdict::Pass(Stat::WanPassKernelPort));
        for kind in [0, 8] {
            let f = wan_frame(&ipv4(PEER_V4, MY_V4, 1, &icmp(kind, port, &[])));
            assert_eq!(wan(&f), WanVerdict::Pass(Stat::WanPassKernelPort));
        }
    }
    // xdp_slots を全体にすれば、同じポートも XDP の対象
    let mut c = cfg();
    c.xdp_slots = 240;
    let f = wan_frame(&ipv4(PEER_V4, MY_V4, 17, &udp(53, KERNEL_PORT)));
    assert_eq!(
        no_remote(classify_wan(&f[..], &c)),
        wan_nat(Proto::Udp, 224, 0)
    );
    // 0 にすれば、すべて通常経路
    c.xdp_slots = 0;
    let f = wan_frame(&ipv4(PEER_V4, MY_V4, 17, &udp(53, MY_PORT)));
    assert_eq!(
        classify_wan(&f[..], &c),
        WanVerdict::Pass(Stat::WanPassKernelPort)
    );
}

#[test]
fn wan_foreign_port_is_dropped() {
    for port in [OTHER_PORT, 80, 167 * 16, 0, 65535] {
        assert_eq!(
            wan(&wan_frame(&ipv4(PEER_V4, MY_V4, 17, &udp(53, port)))),
            WanVerdict::Drop(Stat::WanDropPort),
            "udp {port}"
        );
        assert_eq!(
            wan(&wan_frame(&ipv4(
                PEER_V4,
                MY_V4,
                6,
                &tcp(443, port, TCP_ACK, &[])
            ))),
            WanVerdict::Drop(Stat::WanDropPort),
            "tcp {port}"
        );
    }
    // 送信元ポートが自分のポートでも、宛先ポートで判定する
    assert_eq!(
        wan(&wan_frame(&ipv4(PEER_V4, MY_V4, 17, &udp(MY_PORT, 80)))),
        WanVerdict::Drop(Stat::WanDropPort)
    );
}

#[test]
fn wan_unsolicited_syn_echo_request_and_ttl() {
    let f = wan_frame(&ipv4(PEER_V4, MY_V4, 6, &tcp(443, MY_PORT, TCP_SYN, &[])));
    // SYN（ACK なし）は判定を通り、NAT 表を引いた側が、固定の割り当て宛てでなければ破棄する
    match wan(&f) {
        WanVerdict::Nat(flow) => assert!(flow.unsolicited_syn()),
        v => panic!("{v:?}"),
    }
    let f = wan_frame(&ipv4(
        PEER_V4,
        MY_V4,
        6,
        &tcp(443, MY_PORT, TCP_SYN | TCP_ACK, &[]),
    ));
    match wan(&f) {
        WanVerdict::Nat(flow) => assert!(!flow.unsolicited_syn()),
        v => panic!("{v:?}"),
    }
    let f = wan_frame(&ipv4(PEER_V4, MY_V4, 1, &icmp(8, MY_PORT, &[])));
    assert_eq!(wan(&f), WanVerdict::Drop(Stat::WanDropIcmp));
    for (ttl, drop) in [(0u8, true), (1, true), (2, false)] {
        let mut ip = ipv4(PEER_V4, MY_V4, 17, &udp(53, MY_PORT));
        ip[8] = ttl;
        assert_eq!(
            wan(&wan_frame(&ip)) == WanVerdict::Drop(Stat::WanDropTtl),
            drop,
            "{ttl}"
        );
    }
}

#[test]
fn wan_inner_destination_must_be_own_ipv4() {
    // LAN のアドレス宛てを BR 経由で送り込まれても転送しない
    for dst in [[192, 168, 1, 10], [192, 0, 2, 67], [255, 255, 255, 255]] {
        assert_eq!(
            wan(&wan_frame(&ipv4(PEER_V4, dst, 17, &udp(53, MY_PORT)))),
            WanVerdict::Drop(Stat::WanDropInnerDst)
        );
    }
}

#[test]
fn wan_non_tunnel_traffic_passes() {
    let inner = ipv4(PEER_V4, MY_V4, 17, &udp(53, MY_PORT));
    for ethertype in [[0x08, 0x06], [0x08, 0x00], [0x81, 0x00]] {
        let mut f = wan_frame(&inner);
        f[12..14].copy_from_slice(&ethertype);
        assert_eq!(wan(&f), WanVerdict::Pass(Stat::WanPassNotIpv6));
    }
    assert_eq!(
        wan(&wan_frame(&inner)[..53]),
        WanVerdict::Pass(Stat::WanPassNotIpv6)
    );
    assert_eq!(wan(&[]), WanVerdict::Pass(Stat::WanPassNotIpv6));
    // ICMPv6（RA・ND）、UDP（DHCPv6）、断片ヘッダー、Hop-by-Hop
    for next in [58, 17, 44, 0, 6, 41] {
        assert_eq!(
            wan(&wan_frame_from(BR, CE, next, &inner)),
            WanVerdict::Pass(Stat::WanPassIpv6Other),
            "next header {next}"
        );
    }
    // 送信元が BR でない、宛先が CE アドレスでない（どれも 1 ビット違い）
    let mut other = BR;
    other[15] ^= 1;
    assert_eq!(
        wan(&wan_frame_from(other, CE, 4, &inner)),
        WanVerdict::Pass(Stat::WanPassNotTunnel)
    );
    let mut other = CE;
    other[0] ^= 0x80;
    assert_eq!(
        wan(&wan_frame_from(BR, other, 4, &inner)),
        WanVerdict::Pass(Stat::WanPassNotTunnel)
    );
    let mut other = CE;
    other[8] ^= 1;
    assert_eq!(
        wan(&wan_frame_from(BR, other, 4, &inner)),
        WanVerdict::Pass(Stat::WanPassNotTunnel)
    );
}

#[test]
fn wan_inner_ipv4_special_cases() {
    let inner = ipv4(PEER_V4, MY_V4, 17, &udp(53, MY_PORT));
    let mut bad = inner.clone();
    bad[0] = 0x65;
    assert_eq!(
        wan(&wan_frame(&bad)),
        WanVerdict::Drop(Stat::WanDropMalformed)
    );
    let mut opt = inner.clone();
    opt[0] = 0x46;
    assert_eq!(
        wan(&wan_frame(&opt)),
        WanVerdict::Pass(Stat::WanPassInnerOptions)
    );
    // 断片：先頭以外は通常経路へ。XDP のポート宛ての先頭は破棄。DF だけなら断片ではない
    for (flags, verdict) in [
        ([0x00, 0xb9], WanVerdict::Pass(Stat::WanPassInnerFragment)),
        ([0x20, 0xb9], WanVerdict::Pass(Stat::WanPassInnerFragment)),
        ([0x20, 0x00], WanVerdict::Drop(Stat::WanDropFragment)),
        ([0x40, 0x00], wan_nat(Proto::Udp, 0, 0)),
        ([0x00, 0x00], wan_nat(Proto::Udp, 0, 0)),
    ] {
        let mut f = inner.clone();
        f[6..8].copy_from_slice(&flags);
        assert_eq!(wan(&wan_frame(&f)), verdict, "{flags:?}");
    }
    // 通常経路のポート宛ての断片の先頭は通常経路へ
    let mut f = ipv4(PEER_V4, MY_V4, 17, &udp(53, KERNEL_PORT));
    f[6] = 0x20;
    assert_eq!(
        wan(&wan_frame(&f)),
        WanVerdict::Pass(Stat::WanPassInnerFragment)
    );
    // 途中で切れている
    let f = wan_frame(&inner);
    assert_eq!(
        wan(&f[..WAN_IP_OFF + 19]),
        WanVerdict::Pass(Stat::WanPassTruncated)
    );
    assert_eq!(
        wan(&f[..WAN_L4_OFF + 7]),
        WanVerdict::Pass(Stat::WanPassTruncated)
    );
    assert_eq!(wan(&f[..WAN_L4_OFF + 8]), wan_nat(Proto::Udp, 0, 0));
    // TCP・UDP・ICMP 以外
    for proto in [47, 50, 132, 0, 255] {
        assert_eq!(
            wan(&wan_frame(&ipv4(PEER_V4, MY_V4, proto, &udp(53, MY_PORT)))),
            WanVerdict::Drop(Stat::WanDropProto)
        );
    }
    // 扱わない ICMP
    for kind in [5, 13, 17, 4] {
        assert_eq!(
            wan(&wan_frame(&ipv4(
                PEER_V4,
                MY_V4,
                1,
                &icmp(kind, MY_PORT, &[])
            ))),
            WanVerdict::Drop(Stat::WanDropIcmp)
        );
    }
}

#[test]
fn wan_remote_is_the_sender() {
    // TCP・UDP：内側の送信元アドレスと送信元ポート
    let f = wan_flow(&wan_frame(&ipv4(PEER_V4, MY_V4, 17, &udp(53, MY_PORT))));
    assert_eq!((f.remote_ip, f.remote_port), (PEER_V4, 53));
    let f = wan_flow(&wan_frame(&ipv4(
        PEER_V4,
        MY_V4,
        6,
        &tcp(443, MY_PORT, TCP_ACK, &[]),
    )));
    assert_eq!((f.remote_ip, f.remote_port), (PEER_V4, 443));
    // echo reply：ポートは 0
    let f = wan_flow(&wan_frame(&ipv4(PEER_V4, MY_V4, 1, &icmp(0, MY_PORT, &[]))));
    assert_eq!((f.remote_ip, f.remote_port), (PEER_V4, 0));
}

#[test]
fn wan_remote_of_icmp_error_is_the_original_destination() {
    // エラーを返したのは途中のルーター（203.0.113.77）。相手は、元パケットの宛先
    let router = [203, 0, 113, 77];
    let err = |orig: &[u8]| wan_frame(&ipv4(router, MY_V4, 1, &icmp(3, 0, orig)));
    let f = wan_flow(&err(&ipv4(MY_V4, PEER_V4, 17, &udp(MY_PORT, 53))));
    assert!(f.icmp_error);
    assert_eq!((f.remote_ip, f.remote_port), (PEER_V4, 53));
    let f = wan_flow(&err(&ipv4(
        MY_V4,
        PEER_V4,
        6,
        &tcp(MY_PORT, 443, TCP_SYN, &[]),
    )));
    assert_eq!((f.remote_ip, f.remote_port), (PEER_V4, 443));
    let f = wan_flow(&err(&ipv4(MY_V4, PEER_V4, 1, &icmp(8, MY_PORT, &[]))));
    assert_eq!((f.remote_ip, f.remote_port), (PEER_V4, 0));
}

#[test]
fn wan_icmp_error_is_judged_by_embedded_packet() {
    let err = |kind: u8, orig: &[u8]| wan_frame(&ipv4(PEER_V4, MY_V4, 1, &icmp(kind, 0, orig)));
    let nat = |proto, slot| {
        WanVerdict::Nat(WanFlow {
            proto,
            slot,
            remote_ip: [0; 4],
            remote_port: 0,
            tcp_flags: 0,
            icmp_error: true,
        })
    };
    let orig_udp = ipv4(MY_V4, PEER_V4, 17, &udp(MY_PORT, 53));
    // SYN への応答のエラーでも、SYN の破棄の対象にはしない
    let orig_tcp = ipv4(MY_V4, PEER_V4, 6, &tcp(MY_PORT + 2, 443, TCP_SYN, &[]));
    for kind in [3, 11, 12] {
        assert_eq!(wan(&err(kind, &orig_udp)), nat(Proto::Udp, 0));
        assert_eq!(wan(&err(kind, &orig_tcp)), nat(Proto::Tcp, 2));
    }
    // 元パケットは先頭 8 バイトしか含まれないことがある
    assert_eq!(wan(&err(3, &orig_tcp[..28])), nat(Proto::Tcp, 2));
    assert_eq!(
        wan(&err(3, &orig_tcp[..27])),
        WanVerdict::Pass(Stat::WanPassTruncated)
    );
    let orig_echo = ipv4(MY_V4, PEER_V4, 1, &icmp(8, MY_PORT + 5, &[]));
    assert_eq!(wan(&err(11, &orig_echo)), nat(Proto::Icmp, 5));
    let orig_reply = ipv4(MY_V4, PEER_V4, 1, &icmp(0, MY_PORT, &[]));
    assert_eq!(
        wan(&err(11, &orig_reply)),
        WanVerdict::Drop(Stat::WanDropIcmp)
    );
    // 別の契約者のポート、通常経路の範囲のポート
    let other = ipv4(MY_V4, PEER_V4, 17, &udp(OTHER_PORT, 53));
    assert_eq!(wan(&err(3, &other)), WanVerdict::Drop(Stat::WanDropPort));
    let kernel = ipv4(MY_V4, PEER_V4, 17, &udp(KERNEL_PORT, 53));
    assert_eq!(
        wan(&err(3, &kernel)),
        WanVerdict::Pass(Stat::WanPassKernelPort)
    );
    // 元パケットの送信元が自分のアドレスでない
    let other = ipv4([192, 168, 1, 10], PEER_V4, 17, &udp(MY_PORT, 53));
    assert_eq!(wan(&err(3, &other)), WanVerdict::Drop(Stat::WanDropIcmp));
    let mut o = orig_udp.clone();
    o[0] = 0x46;
    assert_eq!(
        wan(&err(3, &o)),
        WanVerdict::Pass(Stat::WanPassInnerOptions)
    );
    o[0] = 0x60;
    assert_eq!(wan(&err(3, &o)), WanVerdict::Drop(Stat::WanDropIcmp));
    let o = ipv4(MY_V4, PEER_V4, 47, &udp(MY_PORT, 53));
    assert_eq!(wan(&err(3, &o)), WanVerdict::Drop(Stat::WanDropIcmp));
}

// ---- 書き換え ----------------------------------------------------------

/// 書き換え後のパケットが、全体から計算し直したチェックサムと合っていることを確認する。
fn assert_valid(ip: &[u8], what: &str) {
    assert!(
        ipv4_header_ok(ip),
        "IPv4 ヘッダーのチェックサムが合わない: {what}"
    );
    assert!(l4_ok(ip), "L4 のチェックサムが合わない: {what}");
}

#[test]
fn rewrite_source_all_protocols() {
    // (プロトコル, L4, ポートの位置)
    let cases: [(Proto, Vec<u8>, usize); 4] = [
        (Proto::Udp, udp(40000, 53), 20),
        (Proto::Tcp, tcp(40000, 443, TCP_SYN, &[2, 4, 5, 0xb4]), 20),
        (Proto::Tcp, tcp(65535, 1, TCP_ACK, &[]), 20),
        (Proto::Icmp, icmp(8, 40000, b"echo-data"), 24),
    ];
    for (proto, l4, port_at) in cases {
        // 内側のアドレスと外側のポートをいくつか変えて、参照実装（全体の再計算）と突き合わせる
        for host in [HOST_V4, [10, 255, 0, 1], [172, 16, 254, 254]] {
            for ext_port in [MY_PORT, 64127, 4096 + 167 * 16 + 15] {
                let mut ip = ipv4(host, PEER_V4, proto as u8, &l4);
                assert_valid(&ip, "書き換え前");
                let before = ip.clone();
                let mut buf = vec![0xEE; LAN_IP_OFF];
                buf.extend_from_slice(&ip);
                assert!(rewrite_l4(
                    &mut buf[..],
                    LAN_IP_OFF,
                    Dir::Src,
                    proto,
                    MY_V4,
                    ext_port
                ));
                ip.copy_from_slice(&buf[LAN_IP_OFF..]);
                let what = std::format!("{proto:?} {host:?} -> {ext_port}");
                assert_valid(&ip, &what);
                assert_eq!(&ip[12..16], &MY_V4, "{what}");
                assert_eq!(&ip[16..20], &PEER_V4, "{what}");
                assert_eq!(be16([ip[port_at], ip[port_at + 1]]), ext_port, "{what}");
                assert_eq!(ip[8], before[8] - 1, "TTL: {what}");
                // 変わるのは、送信元アドレス・TTL・チェックサム・ポートだけ
                let mut expect = before.clone();
                expect[8] -= 1;
                expect[12..16].copy_from_slice(&MY_V4);
                expect[port_at..port_at + 2].copy_from_slice(&ext_port.to_be_bytes());
                fill_checksums(&mut expect);
                assert_eq!(ip, expect, "{what}");
                assert_eq!(&buf[..LAN_IP_OFF], &[0xEE; LAN_IP_OFF]);
            }
        }
    }
}

#[test]
fn rewrite_destination_restores_original() {
    // 行きの書き換えの後、応答を逆向きに書き換えると、端末が送った値に戻る
    for (proto, l4, port_at) in [
        (Proto::Udp, udp(53, MY_PORT), 22),
        (
            Proto::Tcp,
            tcp(443, MY_PORT, TCP_SYN | TCP_ACK, &[2, 4, 5, 0xb4]),
            22,
        ),
        (Proto::Icmp, icmp(0, MY_PORT, b"echo-data"), 24),
    ] {
        let mut ip = ipv4(PEER_V4, MY_V4, proto as u8, &l4);
        let mut buf = vec![0; WAN_IP_OFF];
        buf.extend_from_slice(&ip);
        assert!(rewrite_l4(
            &mut buf[..],
            WAN_IP_OFF,
            Dir::Dst,
            proto,
            HOST_V4,
            40000
        ));
        ip.copy_from_slice(&buf[WAN_IP_OFF..]);
        assert_valid(&ip, proto.name());
        assert_eq!(&ip[12..16], &PEER_V4);
        assert_eq!(&ip[16..20], &HOST_V4);
        assert_eq!(be16([ip[port_at], ip[port_at + 1]]), 40000);
        assert_eq!(ip[8], 63);
    }
}

#[test]
fn rewrite_udp_checksum_zero_and_ffff() {
    // チェックサム 0（計算なし）は 0 のまま
    let mut ip = ipv4(HOST_V4, PEER_V4, 17, &udp(40000, 53));
    ip[26..28].copy_from_slice(&[0, 0]);
    assert!(rewrite_l4(
        &mut ip[..],
        0,
        Dir::Src,
        Proto::Udp,
        MY_V4,
        MY_PORT
    ));
    assert_eq!(&ip[26..28], &[0, 0]);
    assert!(ipv4_header_ok(&ip));

    // 更新後の値が 0 になる組み合わせでは 0xFFFF を書く。宛先ポート（書き換えない側）を総当たりして、
    // 参照実装と常に一致することと、0 を書かないことを確認する
    let mut saw_ffff = false;
    for dport in 0..=65535u16 {
        let mut ip = ipv4(HOST_V4, PEER_V4, 17, &udp(40000, dport));
        assert!(rewrite_l4(
            &mut ip[..],
            0,
            Dir::Src,
            Proto::Udp,
            MY_V4,
            MY_PORT
        ));
        assert_ne!(&ip[26..28], &[0, 0], "dport {dport}");
        saw_ffff |= ip[26..28] == [0xFF, 0xFF];
        assert!(l4_ok(&ip), "dport {dport}");
    }
    assert!(saw_ffff, "0xFFFF になる場合を通っていない");
}

#[test]
fn rewrite_fails_on_short_packet() {
    let ip = ipv4(HOST_V4, PEER_V4, 6, &tcp(40000, 443, TCP_ACK, &[]));
    let mut short = ip[..39].to_vec();
    assert!(!rewrite_l4(
        &mut short[..],
        0,
        Dir::Src,
        Proto::Tcp,
        MY_V4,
        MY_PORT
    ));
    let mut short = ip[..19].to_vec();
    assert!(!rewrite_l4(
        &mut short[..],
        0,
        Dir::Src,
        Proto::Tcp,
        MY_V4,
        MY_PORT
    ));
}

#[test]
fn rewrite_icmp_error_restores_embedded_packet() {
    // 端末が送った元パケット（NAT 後の形で ICMP エラーに入って戻ってくる）
    let cases: [(Proto, Vec<u8>, Vec<u8>); 4] = [
        (
            Proto::Udp,
            ipv4(MY_V4, PEER_V4, 17, &udp(MY_PORT, 53)),
            ipv4(HOST_V4, PEER_V4, 17, &udp(40000, 53)),
        ),
        (
            Proto::Tcp,
            ipv4(MY_V4, PEER_V4, 6, &tcp(MY_PORT, 443, TCP_ACK, &[])),
            ipv4(HOST_V4, PEER_V4, 6, &tcp(40000, 443, TCP_ACK, &[])),
        ),
        (
            Proto::Icmp,
            ipv4(MY_V4, PEER_V4, 1, &icmp(8, MY_PORT, b"ping")),
            ipv4(HOST_V4, PEER_V4, 1, &icmp(8, 40000, b"ping")),
        ),
        // UDP のチェックサム 0
        (
            Proto::Udp,
            ipv4(MY_V4, PEER_V4, 17, &udp(MY_PORT, 53)),
            ipv4(HOST_V4, PEER_V4, 17, &udp(40000, 53)),
        ),
    ];
    for (n, (proto, mut natted, mut original)) in cases.into_iter().enumerate() {
        if n == 3 {
            natted[26..28].copy_from_slice(&[0, 0]);
            original[26..28].copy_from_slice(&[0, 0]);
        }
        // 途中のルーターが返す Fragmentation Needed（type 3 code 4）。元パケットは全体を含める場合と
        // 先頭 28 バイトだけの場合の両方
        for keep in [natted.len(), 28] {
            let mut body = vec![3, 4, 0, 0, 0, 0, 0x05, 0x00];
            body.extend_from_slice(&natted[..keep]);
            let router = [198, 51, 100, 1];
            let mut ip = ipv4(router, MY_V4, 1, &body);
            assert_valid(&ip, "書き換え前");
            let mut buf = vec![0; WAN_IP_OFF];
            buf.extend_from_slice(&ip);
            assert!(rewrite_icmp_error(
                &mut buf[..],
                WAN_IP_OFF,
                proto,
                HOST_V4,
                40000
            ));
            ip.copy_from_slice(&buf[WAN_IP_OFF..]);
            let what = std::format!("{proto:?} keep={keep} case={n}");
            // 外側：宛先が端末、TTL - 1、ヘッダーと ICMP のチェックサムが正しい
            assert_valid(&ip, &what);
            assert_eq!(&ip[12..16], &router);
            assert_eq!(&ip[16..20], &HOST_V4);
            assert_eq!(ip[8], 63);
            // 含まれている元パケット：端末が送ったものの先頭と一致する（TCP のチェックサムは
            // 先頭 8 バイトの外なので、全体を含む場合だけ NAT 後の値のまま残る）
            let embedded = &ip[28..28 + keep];
            assert!(ipv4_header_ok(embedded), "{what}");
            if proto == Proto::Tcp && keep > 28 {
                assert_eq!(&embedded[..36], &original[..36], "{what}");
                assert_eq!(&embedded[36..38], &natted[36..38], "{what}");
                assert_eq!(&embedded[38..], &original[38..keep], "{what}");
            } else {
                assert_eq!(embedded, &original[..keep], "{what}");
            }
        }
    }
    let mut short = [0u8; 20 + 8 + 27];
    short[0] = 0x45;
    assert!(!rewrite_icmp_error(
        &mut short[..],
        0,
        Proto::Udp,
        HOST_V4,
        40000
    ));
}

// ---- MSS ---------------------------------------------------------------

fn mss_opt(mss: u16) -> [u8; 4] {
    let m = mss.to_be_bytes();
    [2, 4, m[0], m[1]]
}

#[test]
fn mss_is_clamped_and_checksum_stays_valid() {
    let mut sack_first = vec![4, 2, 1, 1, 1, 3, 3, 7];
    sack_first.extend_from_slice(&mss_opt(1460));
    let mut nops = vec![1u8; 36];
    nops.extend_from_slice(&mss_opt(9000));
    // (オプション, IPv4 パケットの中の MSS の位置)
    let cases: [(Vec<u8>, usize); 4] = [
        (mss_opt(1460).to_vec(), 42),
        (
            [
                mss_opt(1460).as_slice(),
                &[4, 2, 8, 10, 0, 0, 0, 1, 0, 0, 0, 0, 1, 3, 3, 7],
            ]
            .concat(),
            42,
        ),
        (sack_first, 50),
        (nops, 78),
    ];
    for (options, mss_at) in cases {
        let mut ip = ipv4(HOST_V4, PEER_V4, 6, &tcp(40000, 443, TCP_SYN, &options));
        assert_valid(&ip, "書き換え前");
        assert!(clamp_tcp_mss(&mut ip[..], 20, 1420), "{options:?}");
        assert_eq!(be16([ip[mss_at], ip[mss_at + 1]]), 1420);
        assert_valid(&ip, "MSS の書き換え後");
        // 続けて NAT の書き換えをしても正しい
        assert!(rewrite_l4(
            &mut ip[..],
            0,
            Dir::Src,
            Proto::Tcp,
            MY_V4,
            MY_PORT
        ));
        assert_valid(&ip, "MSS + NAT");
    }
}

#[test]
fn mss_is_left_alone_when_not_needed() {
    let unchanged: [Vec<u8>; 8] = [
        vec![],                           // オプションなし
        mss_opt(1420).to_vec(),           // 上限と同じ
        mss_opt(536).to_vec(),            // 上限より小さい
        vec![1, 1, 1, 1],                 // MSS なし
        vec![0, 0, 0, 0, 2, 4, 5, 0xb4],  // End of Option List の後ろ
        vec![3, 0, 0, 0, 2, 4, 5, 0xb4],  // 長さ 0 のオプション（壊れている）
        vec![2, 6, 5, 0xb4, 0, 0, 1, 1],  // 長さが 4 でない MSS
        vec![8, 40, 0, 0, 2, 4, 5, 0xb4], // 長さがヘッダーを超えるオプション
    ];
    for options in unchanged {
        let mut seg = tcp(443, MY_PORT, TCP_SYN, &options);
        let before = seg.clone();
        assert!(!clamp_tcp_mss(&mut seg[..], 0, 1420), "{options:?}");
        assert_eq!(seg, before, "{options:?}");
    }
    // ヘッダー長がパケットより長い（途中で切れている）
    let mut seg = tcp(443, MY_PORT, TCP_SYN, &mss_opt(1460));
    seg[12] = 0xF0;
    seg.truncate(22);
    assert!(!clamp_tcp_mss(&mut seg[..], 0, 1420));
    let mut empty: [u8; 0] = [];
    assert!(!clamp_tcp_mss(&mut empty[..], 0, 1420));
}

// ---- カプセル化 --------------------------------------------------------

#[test]
fn tunnel_header_round_trips_through_classify_wan() {
    // LAN から届いた UDP を NAT してカプセル化した結果が、IPv6 ヘッダーとして正しく、
    // 向きを入れ替えると classify_wan が自分宛てのトンネルのパケットと判定する形になっている
    let ip = ipv4(HOST_V4, PEER_V4, 17, &udp(40000, 53));
    let LanVerdict::Nat(flow) = lan(&lan_frame(&ip)) else {
        panic!()
    };
    let mut out = vec![0u8; WAN_IP_OFF];
    out.extend_from_slice(&ip);
    assert!(rewrite_l4(
        &mut out[..],
        WAN_IP_OFF,
        Dir::Src,
        flow.proto,
        MY_V4,
        MY_PORT
    ));
    let wan_eth = [2, 0, 0, 0, 0, 0x99, 2, 0, 0, 0, 0, 2];
    let hdr: &mut [u8; WAN_IP_OFF] = (&mut out[..WAN_IP_OFF]).try_into().unwrap();
    write_tunnel_header(hdr, &wan_eth, &cfg(), flow.total_len);
    assert_eq!(&out[..12], &wan_eth);
    assert_eq!(&out[12..14], &[0x86, 0xDD]);
    assert_eq!(out[14], 0x60);
    assert_eq!(be16([out[18], out[19]]) as usize, ip.len());
    assert_eq!(out[20], 4);
    assert_eq!(out[21], 64);
    assert_eq!(&out[22..38], &CE);
    assert_eq!(&out[38..54], &BR);
    assert_valid(&out[WAN_IP_OFF..], "カプセル化後の内側");

    // BR が返す応答（送信元と宛先を入れ替えたもの）
    let reply = wan_frame(&ipv4(PEER_V4, MY_V4, 17, &udp(53, MY_PORT)));
    assert_eq!(wan(&reply), wan_nat(Proto::Udp, 0, 0));
}
