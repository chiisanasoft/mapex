#!/usr/bin/env bash
# mapex testbed を完全に削除する。
# 名前空間を消すと、その中の veth・ip6tnl・nftables・経路・ip rule もすべて消える。
# 名前空間の外には何も作っていないので、これで元の状態に戻る。
# 名前空間に移した物理ポート（up.sh の PHYS_WAN・PHYS_LAN）は、XDP を外し、DOWN にしてからホストへ戻す
# （名前空間を消すだけでもカーネルがホストへ戻すが、状態を決めてから戻す）。
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib/common.sh"
require_linux_root
# 別の利用者が作った testbed は削除しない（作成者の印が無い testbed を含む）。
# 残ってしまった testbed を人が確認して消すときだけ、MAPEX_TESTBED_FORCE_DOWN=1 を付ける
testbed_begin down

# mapex net up の設定は、名前空間ごと消える（物理ポートの RSS の設定だけは NIC に残るので、先に戻す）
if [ -e "$NET_STATE" ] && ns_exists "$NS_ROUTER" && [ -x "$MAPEX_BIN" ]; then
    net_down >/dev/null 2>&1 || echo "警告: mapex net down が失敗しました（名前空間は削除します）" >&2
fi

for ns in $NS_BK $ALL_NS $NS_MGMT $NS_SEG; do
    ns_exists "$ns" || continue
    # 名前空間の中に残っているプロセス（iperf3・tcpdump など）を止める
    pids=$(ip netns pids "$ns" 2>/dev/null || true)
    # shellcheck disable=SC2086
    [ -n "$pids" ] && kill $pids 2>/dev/null || true
    sleep 0.1
    pids=$(ip netns pids "$ns" 2>/dev/null || true)
    # shellcheck disable=SC2086
    [ -n "$pids" ] && kill -9 $pids 2>/dev/null || true
    # 物理ポートをホストへ戻す
    for dev in $(nsx "$ns" ls /sys/class/net); do
        nsx "$ns" test -e "/sys/class/net/$dev/device" || continue
        ip -n "$ns" link set dev "$dev" xdp off 2>/dev/null || true
        ip -n "$ns" link set dev "$dev" xdpgeneric off 2>/dev/null || true
        ip -n "$ns" link set dev "$dev" down || true
        ip -n "$ns" link set dev "$dev" netns 1 || true
        echo "ホストへ戻しました: $dev"
    done
    ip netns del "$ns"
    echo "削除: $ns"
done

left=0
for ns in $ALL_NS $NS_MGMT $NS_SEG $NS_BK; do
    if ns_exists "$ns"; then echo "残っています: $ns" >&2; left=1; fi
done
[ "$left" = 0 ] || die "削除できなかった名前空間があります"
# 物理ポートがホストに戻っていることを確認する
for pair in "$PHYS_WAN" "$PHYS_LAN"; do
    [ -n "$pair" ] || continue
    for dev in "${pair%%:*}" "${pair##*:}"; do
        for _ in $(seq 50); do [ -e "/sys/class/net/$dev" ] && break; sleep 0.1; done
        [ -e "/sys/class/net/$dev" ] || die "物理ポート $dev がホストに戻っていません"
    done
done
rm -f "$TESTBED_OWNER_FILE" "$PHYS_STATE" "$NET_CONFIG" "$NET_STATE" "$NET_STATE.map" "$NET_STATE.backup" "$NET_STATE.backup-dns" "$NET_PREFIX_STATE" "$NET_BACKUP_STATE"
echo "testbed は残っていません"
