#!/usr/bin/env python3
"""計測用のフレームを作る・送る（標準ライブラリだけ）。

  frame.py lan DST_MAC SRC_MAC SRC_IP DST_IP SIZE
      行き方向（LAN → WAN）の IPv4・UDP のフレームを 16 進で出力する。SIZE はフレームの長さ（FCS を除く。最小 60）。
  frame.py wan DST_MAC SRC_MAC BR_ADDR CE_ADDR REMOTE_IP CE_IPV4 SIZE
      戻り方向（WAN → LAN）の IPv4-in-IPv6（内側は UDP）のフレームを 16 進で出力する。SIZE は外側のフレームの
      長さ（FCS を除く。最小 82）。
  frame.py send IF HEX
      フレームを 1 個、IF から送る（AF_PACKET。WAN 側の MAC アドレスの学習用）。

UDP のポートは 0 にしてある（送信ツール mapex wanload が書き換える）。UDP のチェックサムは 0（無し）。
"""
import socket
import struct
import sys


def csum(data):
    s = sum(struct.unpack(f"!{len(data) // 2}H", data))
    while s >> 16:
        s = (s & 0xFFFF) + (s >> 16)
    return ~s & 0xFFFF


def mac(s):
    return bytes.fromhex(s.replace(":", ""))


def ipv4_udp(src, dst, length):
    """length バイトの IPv4・UDP のパケット。"""
    udp = struct.pack("!HHHH", 0, 0, length - 20, 0) + b"\0" * (length - 28)
    ip = struct.pack("!BBHHHBBH4s4s", 0x45, 0, length, 0, 0x4000, 64, 17, 0,
                     socket.inet_aton(src), socket.inet_aton(dst))
    return ip[:10] + struct.pack("!H", csum(ip)) + ip[12:] + udp


def main():
    a = sys.argv[1:]
    if len(a) == 6 and a[0] == "lan":
        size = int(a[5])
        if size < 60:
            raise SystemExit("SIZE は 60 以上")
        print((mac(a[1]) + mac(a[2]) + b"\x08\x00" + ipv4_udp(a[3], a[4], size - 14)).hex())
    elif len(a) == 8 and a[0] == "wan":
        size = int(a[7])
        if size < 82:
            raise SystemExit("SIZE は 82 以上")
        inner = ipv4_udp(a[5], a[6], size - 54)
        outer = struct.pack("!IHBB", 0x60000000, len(inner), 4, 64) \
            + socket.inet_pton(socket.AF_INET6, a[3]) + socket.inet_pton(socket.AF_INET6, a[4])
        print((mac(a[1]) + mac(a[2]) + b"\x86\xdd" + outer + inner).hex())
    elif len(a) == 3 and a[0] == "send":
        s = socket.socket(socket.AF_PACKET, socket.SOCK_RAW)
        s.bind((a[1], 0))
        s.send(bytes.fromhex(a[2]))
    else:
        print(__doc__, file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
