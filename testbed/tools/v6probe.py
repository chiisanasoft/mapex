#!/usr/bin/env python3
"""IPv6 の通信の確認用（v6-check.sh が使う。標準ライブラリだけ）。

  v6probe.py serve PORT            TCP と UDP を [::]:PORT で待ち受ける。TCP は "ok" を返して閉じ、UDP は
                                   届いた内容をそのまま返す。届いた内容は 1 行ずつ標準出力に出す
  v6probe.py tcp ADDR PORT [SRC]   TCP でつなぎ、"ok" を受け取れば成功（終了コード 0）
  v6probe.py udp ADDR PORT [SRC]   UDP を 1 個送り、同じ内容が返れば成功
  v6probe.py ipip ADDR             Next Header が 4（IPv4-in-IPv6）のパケットを 1 個送る（内容は空の IPv4 ヘッダー）

待ち時間は 2 秒。SRC は送信元の IPv6 アドレス。
"""
import select
import socket
import sys


def serve(port):
    tcp = socket.socket(socket.AF_INET6, socket.SOCK_STREAM)
    tcp.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    tcp.bind(("::", port))
    tcp.listen(16)
    udp = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)
    udp.bind(("::", port))
    print("ready", flush=True)
    while True:
        for s in select.select([tcp, udp], [], [])[0]:
            if s is tcp:
                conn, peer = tcp.accept()
                print(f"tcp from {peer[0]}", flush=True)
                conn.sendall(b"ok")
                conn.close()
            else:
                data, peer = udp.recvfrom(2048)
                print(f"udp from {peer[0]} {data.decode(errors='replace')}", flush=True)
                udp.sendto(data, peer)


def client(kind, addr, port, src):
    s = socket.socket(socket.AF_INET6, socket.SOCK_STREAM if kind == "tcp" else socket.SOCK_DGRAM)
    s.settimeout(2)
    if src:
        s.bind((src, 0))
    try:
        if kind == "tcp":
            s.connect((addr, port))
            return 0 if s.recv(16) == b"ok" else 1
        s.sendto(b"v6probe", (addr, port))
        data, _ = s.recvfrom(2048)
        return 0 if data == b"v6probe" else 1
    except OSError as e:
        print(f"{kind}: {e}", file=sys.stderr)
        return 1


def ipip(addr):
    s = socket.socket(socket.AF_INET6, socket.SOCK_RAW, socket.IPPROTO_IPIP)
    s.sendto(bytes([0x45]) + bytes(19), (addr, 0))
    return 0


def main():
    a = sys.argv[1:]
    if len(a) == 2 and a[0] == "serve":
        serve(int(a[1]))
    elif len(a) in (3, 4) and a[0] in ("tcp", "udp"):
        return client(a[0], a[1], int(a[2]), a[3] if len(a) == 4 else None)
    elif len(a) == 2 and a[0] == "ipip":
        return ipip(a[1])
    else:
        print(__doc__, file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
