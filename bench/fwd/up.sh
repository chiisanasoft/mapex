#!/usr/bin/env bash
# 性能の計測用の構成を作る：X540 の 2 ポート（直結）を、1 つの名前空間（mx-router）へ移す。
#
#   sudo bench/fwd/up.sh            作成（削除は testbed/down.sh）
#   BENCH_PORT_A=<WAN 用のポート>（既定 enp1s0f0）、BENCH_PORT_B=<LAN 用のポート>（既定 enp1s0f1）
#
# testbed と同じ印（/run/mapex-testbed.*）を使うので、testbed や別の利用者の計測とは同時に動かない。
# 名前空間の名前も testbed と同じ mx-router にしてある（testbed/down.sh が、XDP を外し、ポートを DOWN に
# してホストへ戻す）。ホストで UP になっているポート、アドレスが付いているポートは移さない。
# ホストに残る変更は、pktgen のモジュールの読み込みだけ（計測の後も残る。害は無い）。
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
. "$HERE/../../testbed/lib/common.sh"
require_linux_root
A=${BENCH_PORT_A:-enp1s0f0}
B=${BENCH_PORT_B:-enp1s0f1}
testbed_begin create
for dev in "$A" "$B"; do
    [ -e "/sys/class/net/$dev/device" ] || die "$dev は、ホストにある物理ポートではありません"
    [ "$(cat "/sys/class/net/$dev/operstate")" = down ] || die "$dev はホストで使用中です（DOWN ではない）"
    [ -z "$(ip -o addr show dev "$dev")" ] || die "$dev にアドレスが付いています"
done
modprobe pktgen
ip netns add "$NS_ROUTER"
testbed_mark_owner
printf 'PHYS_WAN=%s:%s\nPHYS_LAN=\n' "$A" "$B" >"$PHYS_STATE"
# アドレスは付けない。IPv6 も無効にして、近隣探索などのパケットが計測に混ざらないようにする
nsx "$NS_ROUTER" sysctl -qw net.ipv6.conf.all.disable_ipv6=1 net.ipv6.conf.default.disable_ipv6=1
nsx "$NS_ROUTER" ip link set lo up
for dev in "$A" "$B"; do
    ip link set "$dev" netns "$NS_ROUTER"
    nsx "$NS_ROUTER" ip link set "$dev" promisc off up
    # フロー制御（pause）は切る。受信側が遅いときに送信側を止めると、送信の上限が測れない
    nsx "$NS_ROUTER" ethtool -A "$dev" autoneg off rx off tx off >/dev/null 2>&1 || true
done
for dev in "$A" "$B"; do wait_carrier "$NS_ROUTER" "$dev" 30 || die "$dev がリンクしません"; done
echo "計測用の構成を作成しました（$NS_ROUTER に $A・$B）。削除: testbed/down.sh"
