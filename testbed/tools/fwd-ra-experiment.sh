#!/usr/bin/env bash
# 調査用：net.ipv6.conf.all.forwarding=1 が、RA でアドレスと既定の経路を得ている IF（管理用ポートを想定）に
# 与える影響を、名前空間の中で確認する。testbed とは独立で、専用の名前空間 2 個（mxe-host・mxe-rtr）を作って消す。
# ホストの設定は変更しない。RA は、このスクリプトが ICMPv6 の raw ソケットで送る（radvd などは使わない）。
#   mxe-rtr（RA を送る側）--veth-- mxe-host（mapex のホストに当たる側。IF 名は mg0）
set -uo pipefail
[ "$(id -u)" = 0 ] || { echo "root で実行してください" >&2; exit 1; }
H=mxe-host; Rt=mxe-rtr
cleanup() { ip netns del $H 2>/dev/null; ip netns del $Rt 2>/dev/null; }
trap cleanup EXIT
ip netns list | grep -q '^mxe-' && { echo "mxe- の名前空間が残っています" >&2; trap - EXIT; exit 1; }
ip netns add $H; ip netns add $Rt
ip link add mg0 netns $H type veth peer name rt0 netns $Rt
for ns in $H $Rt; do ip netns exec $ns ip link set lo up; done
ip netns exec $H sysctl -qw net.ipv6.conf.mg0.router_solicitations=0   # RS を送らない（RA はこのスクリプトが送る）
ip netns exec $H ip link set mg0 up; ip netns exec $Rt ip link set rt0 up
# リンクローカルアドレスの重複検出が終わるまで待つ
for _ in $(seq 50); do ip netns exec $Rt ip -6 -o addr show dev rt0 | grep fe80 | grep -qv tentative && break; sleep 0.2; done
sleep 0.5
ra() {  # ra <ルーターの有効期間（秒）> … プレフィックス 2001:db8:aa::/64（有効 600 秒）の RA を 1 個送る
    ip netns exec $Rt python3 -c '
import socket, struct, sys
s = socket.socket(socket.AF_INET6, socket.SOCK_RAW, socket.IPPROTO_ICMPV6)
s.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_MULTICAST_HOPS, 255)
idx = socket.if_nametoindex("rt0")
mac = bytes.fromhex(open("/sys/class/net/rt0/address").read().strip().replace(":", ""))
ra = struct.pack("!BBHBBHII", 134, 0, 0, 64, 0, int(sys.argv[1]), 0, 0)
ra += struct.pack("!BBBBIII", 3, 4, 64, 0xC0, 600, 300, 0) + socket.inet_pton(socket.AF_INET6, "2001:db8:aa::")
ra += bytes([1, 1]) + mac
s.sendto(ra, ("ff02::1", 0, 0, idx))' "$1"
    sleep 0.5
}
show() {
    echo "--- $1"
    echo "  forwarding: all=$(ip netns exec $H sysctl -n net.ipv6.conf.all.forwarding) mg0=$(ip netns exec $H sysctl -n net.ipv6.conf.mg0.forwarding) accept_ra(mg0)=$(ip netns exec $H sysctl -n net.ipv6.conf.mg0.accept_ra)"
    echo "  アドレス: $(ip netns exec $H ip -6 -o addr show dev mg0 scope global | awk '{print $4, $(NF-3), $(NF-2), $(NF-1), $NF}' | tr '\n' ';')"
    echo "  既定の経路: $(ip netns exec $H ip -6 route show default | tr '\n' ';')"
}
ra 1800; show "1. forwarding=0 で RA を受け取った"
sleep 3
ip netns exec $H sysctl -qw net.ipv6.conf.all.forwarding=1; show "2. all.forwarding=1 にした直後"
ra 1800; show "3. その後に RA が届いた（アドレスの残り時間が 600 秒に戻れば、受け付けている）"
ip netns exec $H sysctl -qw net.ipv6.conf.mg0.forwarding=0; ra 1800; show "4. 対応 A：mg0 だけ forwarding=0 に戻して、RA が届いた"
ip netns exec $H sysctl -qw net.ipv6.conf.mg0.forwarding=1 net.ipv6.conf.mg0.accept_ra=2; ra 1800; show "5. 対応 B：mg0 を forwarding=1・accept_ra=2 にして、RA が届いた"
ip netns exec $H sysctl -qw net.ipv6.conf.all.forwarding=0; show "6. all.forwarding=0 に戻した直後（net down に当たる。mg0 の accept_ra は 2 のまま）"
ip netns exec $H sysctl -qw net.ipv6.conf.mg0.accept_ra=1; ra 1800; show "7. accept_ra=1 に戻して、RA が届いた"
