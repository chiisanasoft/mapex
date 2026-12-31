#!/usr/bin/env bash
# 計測の組を実行する（measure.sh を条件を変えて繰り返す）。1 組は 10 分以内に終わる大きさにしてある。
#
#   sudo bench/fwd/run-set.sh <組> <結果のファイル（.tsv）> [measure.sh に足す引数 ...]
#     組：lan-cores（行き方向、転送の CPU の数）、wan-cores（戻り方向、振り分けの有無と CPU の数）、
#         flows（通信の数：1 本、配列、使い回し）、size（フレームの長さ）、repeat（1 個の CPU を 3 回ずつ）、
#         gen-limit（送信ツールのスレッドを変えて、転送の CPU を上限にできるかを見る）
#     足す引数の例：governor=performance
#
# 結果のファイルと同じ名前の .conditions に、条件（カーネル、CPU、NIC、IOMMU、コミット）を書く。
# 前提は measure.sh と同じ（bench/fwd/up.sh、bench/fwd/build.sh）。CPU は 6 個の実機に合わせてある
# （送信ツールが CPU 0・1、転送が CPU 2〜5）。
set -uo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
[ $# -ge 2 ] || { sed -n '2,10p' "$0" >&2; exit 2; }
SET=$1; OUT=$2; shift 2
case "$SET" in
lan-cores) RUNS=("dir=lan fwd=3 gen=0" "dir=lan fwd=3" "dir=lan fwd=2,3" "dir=lan fwd=2,3,4" "dir=lan fwd=2,3,4,5" "dir=lan fwd=3,4,5 gen=0,1,2") ;;
wan-cores) RUNS=("dir=wan fwd=3" "dir=wan fwd=2,3,4,5" "dir=wan fwd=3 spread=4" "dir=wan fwd=3 spread=4,5" "dir=wan fwd=3 spread=2,4,5" "dir=wan fwd=3 spread=3,4,5") ;;
flows) RUNS=("dir=lan fwd=3 flows=1" "dir=lan fwd=3 flows=224" "dir=lan fwd=3 flows=448 set=shared" "dir=lan fwd=3 flows=448 set=all"
    "dir=wan fwd=3 flows=1" "dir=wan fwd=3 flows=224" "dir=wan fwd=3 flows=448 set=shared" "dir=wan fwd=3 flows=448 set=all") ;;
size) RUNS=("dir=lan fwd=3 size=60" "dir=lan fwd=3 size=128" "dir=lan fwd=3 size=512" "dir=lan fwd=3 size=1474"
    "dir=wan fwd=3 size=100" "dir=wan fwd=3 size=512" "dir=wan fwd=3 size=1514") ;;
# 繰り返しのばらつき：1 個の CPU の条件を 3 回ずつ
repeat) RUNS=("dir=lan fwd=3" "dir=lan fwd=3" "dir=lan fwd=3" "dir=wan fwd=3" "dir=wan fwd=3" "dir=wan fwd=3") ;;
# 転送の CPU を 4 個まで上限にできるかの確認：送信ツールのスレッドを増やす（CPU が重なる組み合わせを含む）
gen-limit) RUNS=("dir=lan fwd=4,5 gen=0" "dir=lan fwd=4,5 gen=0,1,2,3" "dir=lan fwd=3,4,5 gen=0,1,2" "dir=lan fwd=2,3,4,5 gen=0,1" "dir=wan fwd=2 spread=3,4,5 gen=0,1") ;;
*) echo "error: 組が分からない: $SET" >&2; exit 2 ;;
esac
COND=${OUT%.tsv}.conditions
if [ ! -s "$COND" ]; then
    . "$HERE/../../testbed/lib/common.sh"
    dev=${PHYS_WAN%%:*}
    {
        echo "date: $(date -u +%Y-%m-%dT%H:%MZ)"
        echo "commit: $(git -C "$HERE" rev-parse --short HEAD 2>/dev/null)"
        echo "kernel: $(uname -r)"
        echo "cmdline: $(sed 's/root=[^ ]*//; s/BOOT_IMAGE=[^ ]*//' /proc/cmdline | xargs)"
        echo "iommu: $(if [ "$(ls /sys/class/iommu 2>/dev/null | wc -l)" -eq 0 ]; then echo off; elif grep -qE '(^| )(iommu\.passthrough=1|iommu=pt)( |$)' /proc/cmdline; then echo passthrough; else echo on; fi)"
        echo "cpu: $(sed -n 's/^model name[^:]*: //p' /proc/cpuinfo | head -1) x $(nproc)"
        echo "governor-host: $(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2>/dev/null || echo -)"
        [ -n "$dev" ] && ip netns exec "$NS_ROUTER" ethtool -i "$dev" 2>/dev/null | sed -n 's/^driver: /nic-driver: /p; s/^firmware-version: /nic-firmware: /p'
        [ -n "$dev" ] && echo "link: $(ip netns exec "$NS_ROUTER" ethtool "$dev" 2>/dev/null | sed -n 's/^[[:space:]]*Speed: //p')"
        [ -n "$dev" ] && echo "ring: $(ip netns exec "$NS_ROUTER" ethtool -g "$dev" 2>/dev/null | awk '/^Current/ {c = 1} c && /^[RT]X:/ {printf "%s%s ", $1, $2}')"
        echo "method: 実機 1 台、X540 の 2 ポートを直結。送信ツールは同じ実機で動く（bench/fwd/README.md）"
    } >"$COND"
fi
rc=0
for run in "${RUNS[@]}"; do
    echo "== $run $*"
    # shellcheck disable=SC2086
    "$HERE/measure.sh" gen=0,1 $run "$@" out="$OUT" label="$SET" 2>&1 | grep -E '^(error|fwd_pps|gen_pps|rx_missed_pps|fwd_busy|spread_busy|mapex_other) |cpu[0-9]+=' || rc=1
done
exit $rc
