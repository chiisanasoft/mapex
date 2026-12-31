#!/usr/bin/env python3
"""IPv4-in-IPv6 のパケットを 1 個作って送る（wan_ingress の破棄・PASS の確認用）。

擬似BR は自分のポートセット宛てしか CE に送らないので、範囲外のポート宛てや BR 以外を
送信元にしたパケットは、mx-ngn からこのツールで直接送り込む。

    inject.py <外側の送信元 IPv6> <外側の宛先 IPv6> <内側の送信元 IPv4> <内側の宛先 IPv4> <UDP 宛先ポート>
              [<UDP 送信元ポート> [<内容> [<種類>]]]

UDP 送信元ポートの既定は 40000、内容の既定は "mapex-inject"。

種類（既定は udp）で、内側のパケットを変えられる（フィルタリングの確認用）。ポートの引数の意味は次のとおり。
  udp                                    宛先ポート・送信元ポート
  tcp-ack / tcp-syn / tcp-rst / tcp-fin  宛先ポート・送信元ポート。そのフラグの TCP セグメント（tcp-fin は FIN+ACK）
  echo-reply / echo-request              宛先ポートの引数が ICMP の ID（送信元ポートは使わない）

raw ソケット（IPPROTO_RAW）で IPv6 ヘッダーごと送るので、送信元は任意の値にできる。root が必要。
"""
import socket
import struct
import sys


def csum(data):
    if len(data) % 2:
        data += b"\0"
    s = sum(struct.unpack(f"!{len(data) // 2}H", data))
    while s >> 16:
        s = (s & 0xFFFF) + (s >> 16)
    return ~s & 0xFFFF


def main():
    if not 6 <= len(sys.argv) <= 9:
        print(__doc__, file=sys.stderr)
        return 2
    src6, dst6, src4, dst4, dport = sys.argv[1:6]
    sport = int(sys.argv[6]) if len(sys.argv) > 6 else 40000
    payload = sys.argv[7].encode() if len(sys.argv) > 7 else b"mapex-inject"
    kind = sys.argv[8] if len(sys.argv) > 8 else "udp"
    a_src, a_dst = socket.inet_aton(src4), socket.inet_aton(dst4)
    tcp_flags = {"tcp-ack": 0x10, "tcp-syn": 0x02, "tcp-rst": 0x04, "tcp-fin": 0x11}
    if kind == "udp":
        proto = 17
        l4 = struct.pack("!HHHH", sport, int(dport), 8 + len(payload), 0) + payload
    elif kind in tcp_flags:
        proto = 6
        l4 = struct.pack("!HHIIBBHHH", sport, int(dport), 1, 1, 5 << 4, tcp_flags[kind], 65535, 0, 0)
        if kind == "tcp-ack":
            l4 += payload
        pseudo = a_src + a_dst + struct.pack("!BBH", 0, proto, len(l4))
        l4 = l4[:16] + struct.pack("!H", csum(pseudo + l4)) + l4[18:]
    elif kind in ("echo-reply", "echo-request"):
        proto = 1
        l4 = struct.pack("!BBHHH", 0 if kind == "echo-reply" else 8, 0, 0, int(dport), 1) + payload
        l4 = l4[:2] + struct.pack("!H", csum(l4)) + l4[4:]
    else:
        print(f"種類が分からない: {kind}", file=sys.stderr)
        return 2
    ip = struct.pack("!BBHHHBBH4s4s", 0x45, 0, 20 + len(l4), 0, 0x4000, 64, proto, 0, a_src, a_dst)
    ip = ip[:10] + struct.pack("!H", csum(ip)) + ip[12:]
    inner = ip + l4
    outer = struct.pack("!IHBB", 0x60000000, len(inner), 4, 64) \
        + socket.inet_pton(socket.AF_INET6, src6) + socket.inet_pton(socket.AF_INET6, dst6)
    s = socket.socket(socket.AF_INET6, socket.SOCK_RAW, socket.IPPROTO_RAW)
    s.sendto(outer + inner, (dst6, 0))
    return 0


if __name__ == "__main__":
    sys.exit(main())
