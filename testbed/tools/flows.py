#!/usr/bin/env python3
"""多数のフローを同時に張って、NAT がどの外側ポートを使ったかを確認するツール。

  flows.py server udp|tcp BIND PORT OUTFILE
      届いた相手の「IP ポート」を OUTFILE に 1 行ずつ記録する（重複なし）。
      UDP は受け取った内容をそのまま返す。TCP は "ok" を返して接続を保持する。
  flows.py client udp|tcp HOST PORT N [TIMEOUT] [SPORT]
      N 本のフローを同時に張り、応答があった本数を "ok=<n> fail=<m>" で出力する。
      SPORT を指定すると、送信元ポートを SPORT から順に使う（指定しなければ OS が選ぶ）。
  flows.py client icmp HOST N [TIMEOUT] [BASE]
      ID の異なる echo request を N 個送り、応答があった ID の数を出力する。
      ID は BASE（既定 1000）から順に使う。
"""
import os
import select
import socket
import struct
import sys
import time


def server(proto, bind, port, outfile):
    seen = set()
    out = open(outfile, "w", buffering=1)

    def record(addr):
        if addr not in seen:
            seen.add(addr)
            out.write(f"{addr[0]} {addr[1]}\n")

    if proto == "udp":
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        # 多数のフローが同時に届くので、受信バッファを広げておく。物理 NIC で受信したパケットは
        # 1 個あたりのバッファの消費が大きく、既定の大きさでは 240 個が入りきらずに取りこぼした
        s.setsockopt(socket.SOL_SOCKET, 33, 8 << 20)  # SO_RCVBUFFORCE
        s.bind((bind, port))
        while True:
            data, addr = s.recvfrom(2048)
            record(addr)
            s.sendto(data, addr)
    else:
        s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        s.bind((bind, port))
        s.listen(1024)
        keep = []
        while True:
            c, addr = s.accept()
            record(addr)
            c.sendall(b"ok")
            keep.append(c)


def wait_readable(socks, timeout):
    """timeout 秒の間に読み取り可能になったソケットの集合を返す。"""
    pending = set(socks)
    done = set()
    deadline = time.monotonic() + timeout
    while pending and time.monotonic() < deadline:
        r, _, _ = select.select(list(pending), [], [], max(0, deadline - time.monotonic()))
        for s in r:
            try:
                if s.recv(64):
                    done.add(s)
            except OSError:
                pass
            pending.discard(s)
    return done


def client(proto, host, port, n, timeout, sport=None):
    socks = []
    for i in range(n):
        if proto == "udp":
            s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            if sport is not None:
                s.bind(("0.0.0.0", sport + i))
            s.connect((host, port))
            s.send(b"x")
        else:
            s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            if sport is not None:
                s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                s.bind(("0.0.0.0", sport + i))
            s.setblocking(False)
            s.connect_ex((host, port))
        socks.append(s)
    ok = len(wait_readable(socks, timeout))
    print(f"ok={ok} fail={n - ok}")


def icmp_checksum(data):
    if len(data) % 2:
        data += b"\0"
    total = sum(struct.unpack(f"!{len(data) // 2}H", data))
    total = (total >> 16) + (total & 0xFFFF)
    total += total >> 16
    return ~total & 0xFFFF


def client_icmp(host, n, timeout, base=1000):
    s = socket.socket(socket.AF_INET, socket.SOCK_RAW, socket.IPPROTO_ICMP)
    # 応答は送信が終わってからまとめて読むので、受信バッファを広げておく
    # （既定の大きさでは 240 個の応答が入りきらず、手元で取りこぼす）
    s.setsockopt(socket.SOL_SOCKET, 33, 4 << 20)  # SO_RCVBUFFORCE
    for i in range(n):
        ident = base + i
        hdr = struct.pack("!BBHHH", 8, 0, 0, ident, 1)
        payload = b"mapex-testbed"
        csum = icmp_checksum(hdr + payload)
        s.sendto(struct.pack("!BBHHH", 8, 0, csum, ident, 1) + payload, (host, 0))
    got = set()
    deadline = time.monotonic() + timeout
    while len(got) < n and time.monotonic() < deadline:
        r, _, _ = select.select([s], [], [], max(0, deadline - time.monotonic()))
        if not r:
            break
        pkt, _ = s.recvfrom(2048)
        ihl = (pkt[0] & 0x0F) * 4
        typ, _, _, ident, _ = struct.unpack("!BBHHH", pkt[ihl:ihl + 8])
        if typ == 0 and base <= ident < base + n:
            got.add(ident)
    print(f"ok={len(got)} fail={n - len(got)}")


def main():
    a = sys.argv[1:]
    if len(a) >= 5 and a[0] == "server":
        server(a[1], a[2], int(a[3]), a[4])
    elif len(a) >= 4 and a[0] == "client" and a[1] == "icmp":
        client_icmp(a[2], int(a[3]), float(a[4]) if len(a) > 4 else 3.0,
                    int(a[5]) if len(a) > 5 else 1000)
    elif len(a) >= 5 and a[0] == "client":
        client(a[1], a[2], int(a[3]), int(a[4]), float(a[5]) if len(a) > 5 else 3.0,
               int(a[6]) if len(a) > 6 else None)
    else:
        print(__doc__, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        os._exit(0)
