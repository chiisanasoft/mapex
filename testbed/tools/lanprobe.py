#!/usr/bin/env python3
"""LAN 側のサービス（DNS・NTP・DHCP）の確認用（lan-check.sh が使う。標準ライブラリだけ）。

  lanprobe.py dns-serve ADDR NAME=TYPE:VALUE ...   試験用の DNS サーバー（UDP 53）。ADDR で待ち受け、指定した
                                                   名前の A・AAAA だけ答える（ほかは NXDOMAIN）。届いたクエリを
                                                   「query from <送信元> <名前> <種類>」で標準出力に出す
  lanprobe.py dns SERVER NAME TYPE                 SERVER に NAME の TYPE（A・AAAA）をクエリし、答えのアドレスを
                                                   1 行ずつ出す。答えが 1 つ以上あれば終了コード 0
  lanprobe.py ntp SERVER                           SNTP のクエリを 1 個送る。応答があれば stratum を出して 0
  lanprobe.py dhcp IFACE                           DHCPDISCOVER をブロードキャストで送る。OFFER が届けば、
                                                   サーバーのアドレスを出して 0

待ち時間は 2 秒（dhcp は 3 秒）。
"""
import os
import socket
import struct
import sys

TYPES = {"A": 1, "AAAA": 28}


def encode_name(name):
    return b"".join(bytes([len(p)]) + p.encode() for p in name.rstrip(".").split(".")) + b"\0"


def decode_name(data, off):
    parts = []
    jumped, end = False, off
    while True:
        n = data[off]
        if n == 0:
            off += 1
            break
        if n & 0xC0 == 0xC0:
            if not jumped:
                end = off + 2
            off = ((n & 0x3F) << 8) | data[off + 1]
            jumped = True
            continue
        parts.append(data[off + 1:off + 1 + n].decode())
        off += 1 + n
    return ".".join(parts), (end if jumped else off)


def dns_serve(addr, records):
    table = {}
    for r in records:
        name, rest = r.split("=", 1)
        rtype, value = rest.split(":", 1)
        table.setdefault((name.lower(), TYPES[rtype]), []).append(value)
    fam = socket.AF_INET6 if ":" in addr else socket.AF_INET
    s = socket.socket(fam, socket.SOCK_DGRAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind((addr, 53))
    print("ready", flush=True)
    while True:
        data, peer = s.recvfrom(2048)
        if len(data) < 12:
            continue
        name, off = decode_name(data, 12)
        qtype = struct.unpack("!H", data[off:off + 2])[0]
        question = data[12:off + 4]
        tname = {v: k for k, v in TYPES.items()}.get(qtype, str(qtype))
        print(f"query from {peer[0]} {name} {tname}", flush=True)
        known = any(k[0] == name.lower() for k in table)
        answers = table.get((name.lower(), qtype), [])
        body = b""
        for v in answers:
            rdata = socket.inet_pton(socket.AF_INET if qtype == 1 else socket.AF_INET6, v)
            body += b"\xc0\x0c" + struct.pack("!HHIH", qtype, 1, 60, len(rdata)) + rdata
        # 応答、再帰可能、権威なし。名前を知らなければ NXDOMAIN
        flags = 0x8180 | (0 if known else 3)
        s.sendto(data[:2] + struct.pack("!HHHHH", flags, 1, len(answers), 0, 0) + question + body, peer)


def sockaddr(host, port):
    """sendto の宛先。リンクローカルアドレスの「アドレス%IF」は、IF の番号を明示する
    （文字列のまま渡すと、IF の指定が効かずに別の IF から出ることがある）。"""
    if ":" in host and "%" in host:
        addr, ifname = host.split("%", 1)
        return (addr, port, 0, socket.if_nametoindex(ifname))
    return (host, port)


def dns_query(server, name, rtype):
    fam = socket.AF_INET6 if ":" in server else socket.AF_INET
    s = socket.socket(fam, socket.SOCK_DGRAM)
    s.settimeout(2)
    qid = os.urandom(2)
    q = qid + struct.pack("!HHHHH", 0x0100, 1, 0, 0, 0) + encode_name(name) + struct.pack("!HH", TYPES[rtype], 1)
    try:
        s.sendto(q, sockaddr(server, 53))
        data, _ = s.recvfrom(2048)
    except OSError as e:
        print(f"dns: {e}", file=sys.stderr)
        return 1
    if data[:2] != qid:
        return 1
    flags, qd, an = struct.unpack("!HHH", data[2:8])
    off = 12
    for _ in range(qd):
        _, off = decode_name(data, off)
        off += 4
    found = 0
    for _ in range(an):
        _, off = decode_name(data, off)
        t, _c, _ttl, n = struct.unpack("!HHIH", data[off:off + 10])
        off += 10
        if t == TYPES[rtype]:
            print(socket.inet_ntop(socket.AF_INET if t == 1 else socket.AF_INET6, data[off:off + n]))
            found += 1
        off += n
    if not found:
        print(f"dns: rcode={flags & 0xF} answers=0", file=sys.stderr)
    return 0 if found else 1


def ntp_query(server):
    fam = socket.AF_INET6 if ":" in server else socket.AF_INET
    s = socket.socket(fam, socket.SOCK_DGRAM)
    s.settimeout(2)
    try:
        s.sendto(bytes([0x23]) + bytes(47), sockaddr(server, 123))   # LI=0, VN=4, Mode=3（クライアント）
        data, _ = s.recvfrom(256)
    except OSError as e:
        print(f"ntp: {e}", file=sys.stderr)
        return 1
    if len(data) < 48 or data[0] & 7 != 4:
        return 1
    print(f"stratum={data[1]}")
    return 0


def dhcp_discover(iface):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_BINDTODEVICE, iface.encode())
    s.bind(("0.0.0.0", 68))
    s.settimeout(3)
    mac = bytes.fromhex(open(f"/sys/class/net/{iface}/address").read().strip().replace(":", ""))
    xid = os.urandom(4)
    # BOOTREQUEST、ブロードキャストでの応答を要求（flags の先頭ビット）
    pkt = struct.pack("!BBBB4sHH4s4s4s4s", 1, 1, 6, 0, xid, 0, 0x8000, bytes(4), bytes(4), bytes(4), bytes(4))
    pkt += mac + bytes(10) + bytes(192) + b"\x63\x82\x53\x63" + bytes([53, 1, 1, 255])
    try:
        s.sendto(pkt, ("255.255.255.255", 67))
        while True:
            data, peer = s.recvfrom(2048)
            if data[4:8] == xid and data[0] == 2:
                print(f"offer from {peer[0]} yiaddr={socket.inet_ntoa(data[16:20])}")
                return 0
    except OSError as e:
        print(f"dhcp: {e}", file=sys.stderr)
        return 1


def main():
    a = sys.argv[1:]
    if len(a) >= 2 and a[0] == "dns-serve":
        dns_serve(a[1], a[2:])
    elif len(a) == 4 and a[0] == "dns" and a[3] in TYPES:
        return dns_query(a[1], a[2], a[3])
    elif len(a) == 2 and a[0] == "ntp":
        return ntp_query(a[1])
    elif len(a) == 2 and a[0] == "dhcp":
        return dhcp_discover(a[1])
    else:
        print(__doc__, file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
