#!/usr/bin/env python3
"""1 つの UDP ソケットから複数の宛先へ送り、届いた応答の送信元を出力する（EIM・フィルタリングの確認用）。

    eim.py <待つ秒数> <宛先 IP:ポート> [<宛先 IP:ポート> ...]

同じ内側の (IP, ポート) から複数の宛先へ送ったときに、NAT が同じ外側ポートを使うか（EIM）と、
送っていない相手からのパケットが届くか（フィルタリングの方式）を、相手側の記録とあわせて確認する。
出力は、届いたパケットの送信元 IP を重複なしで 1 行ずつ。
"""
import select
import socket
import sys
import time


def main():
    if len(sys.argv) < 3:
        print(__doc__, file=sys.stderr)
        return 2
    wait = float(sys.argv[1])
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.bind(("0.0.0.0", 0))
    # 間隔を空けずに続けて送る。物理ポートの LAN 側では、宛先が違うパケットは RSS で別の CPU に分かれ、
    # 同じ内側の (IP, ポート) の割り当てが 2 つの CPU で重なることがある。重なっても両方が届くこと
    for dst in sys.argv[2:]:
        host, port = dst.rsplit(":", 1)
        s.sendto(b"eim", (host, int(port)))
    seen = []
    deadline = time.monotonic() + wait
    while time.monotonic() < deadline:
        r, _, _ = select.select([s], [], [], max(0, deadline - time.monotonic()))
        if not r:
            break
        _, addr = s.recvfrom(2048)
        if addr[0] not in seen:
            seen.append(addr[0])
            print(addr[0], flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
