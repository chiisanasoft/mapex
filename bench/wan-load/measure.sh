#!/usr/bin/env bash
# WAN 側の受信（BR → CE）に負荷をかけて、CPU ごとの使用率と処理した数を表示する（参考値の計測）。
#
# 前提：testbed を構成 W（PHYS_WAN）で作成済み。mapex は bench/experiments/wanload.patch を適用して
#       ビルドしたもの（送信ツール mapex wanload と、破棄用の mapex dummy --drop を使う）。
#       送信は mx-ngn の物理ポートから行う。送信ツール・mapex が 1 台の中で動き、LAN 側は veth なので、
#       性能の主張には使わない。
#
#   measure.sh <送信ツールの CPU（カンマ区切り）> <秒数> [mapex run に追加する引数...]
#   例：measure.sh 0,1 10                              そのまま（受信キューの CPU で全部処理する）
#       measure.sh 0,1 10 --wan-spread-cpus 2,3        cpumap による振り分け
#   MAPEX_WANLOAD_RATE=<数>   送信ツールの 1 スレッドあたりの上限（パケット/秒）。既定は上限なし
#   MAPEX_WANLOAD_SINK=stack  端末側（mx-lan）で破棄せず、通常経路で受信する（既定は XDP で破棄）
#   MAPEX_WANLOAD_FLOWLABEL=1 外側の IPv6 のフローラベルを 0 以外にする（固定値）
#   MAPEX_WANLOAD_PERF=1      受信キューの CPU と振り分け先の CPU で perf を取り、上位の関数を表示する
set -uo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
. "$HERE/../../testbed/lib/common.sh"
require_linux_root
testbed_begin use
[ -n "$PHYS_WAN" ] || die "構成 W（PHYS_WAN）の testbed で実行してください"
[ $# -ge 2 ] || die "使い方: measure.sh <送信ツールの CPU> <秒数> [mapex run の引数...]"
GEN_CPUS=$1; SECS=$2; shift 2
P=$ROUTER_WAN_IF
eval "$(mapcalc "$CE_PREFIX" CE_)"
TMP=$(mktemp -d /tmp/mapex-wanload.XXXX)
"$MAPEX_BIN" wanload --help >/dev/null 2>&1 || die "mapex に wanload がありません（bench/experiments/wanload.patch を適用してビルドする）"
MAPEX_PID=""
cleanup() {
    [ -n "$MAPEX_PID" ] && kill "$MAPEX_PID" 2>/dev/null
    local ns pids
    for ns in $ALL_NS; do
        pids=$(ip netns pids "$ns" 2>/dev/null)
        # shellcheck disable=SC2086
        [ -n "$pids" ] && kill $pids 2>/dev/null
    done
    nsx "$NS_LAN" ethtool -K "$LAN_HOST_IF" tx on >/dev/null 2>&1
    sleep 6
    wait_carrier "$NS_ROUTER" "$P" 30
    rm -rf "$TMP"
}
trap cleanup EXIT
xstat() { nsx "$NS_ROUTER" "$MAPEX_BIN" stats 2>/dev/null | awk -v k="$1" '$1 == k {print $2}'; }
nic() { nsx "$NS_ROUTER" ethtool -S "$P" | awk -v k="$1:" '$1 == k {print $2}'; }

nsx "$NS_LAN" ethtool -K "$LAN_HOST_IF" tx off >/dev/null
ip netns exec "$NS_LAN" "$MAPEX_BIN" dummy --iface "$LAN_HOST_IF" >/dev/null 2>&1 &
DUMMY_PID=$!
# 送信ツールは XDP の送信の経路（ndo_xdp_xmit）で送るので、送る側の物理ポートにも XDP プログラムが要る
ip netns exec "$NS_NGN" "$MAPEX_BIN" dummy --iface "$NGN_CE_IF" >/dev/null 2>&1 &
ip netns exec "$NS_ROUTER" "$MAPEX_BIN" run --lan-iface "$ROUTER_LAN_IF" --wan-iface "$ROUTER_WAN_IF" \
    --rule-ipv6 "$RULE_V6" --rule-ipv4 "$RULE_V4" --ea-bits "$EA_LEN" --psid-offset "$PSID_OFFSET" \
    --br-address "$BR_ADDR" --ce-address-format "$CE_ADDR_FORMAT" --prefix "$CE_PREFIX" \
    --local-prefix "$LAN_NET" "$@" >"$TMP/mapex.log" 2>&1 &
MAPEX_PID=$!
sleep 10
wait_carrier "$NS_ROUTER" "$P" 30 || die "リンクが上がりません"
wait_carrier "$NS_NGN" "$NGN_CE_IF" 30 || die "リンクが上がりません"
for _ in 1 2 3 4 5 6 7 8; do
    before=$(xstat lan_nat)
    nsx "$NS_LAN" ping -c 1 -W 2 "$INET_HOST_ADDR" >/dev/null 2>&1
    [ "$(xstat lan_nat)" -gt "${before:-0}" ] && break
done
[ "$(xstat lan_nat)" -gt 0 ] || die "XDP で処理されません: $(cat "$TMP/mapex.log")"

# XDP が使う外側ポートをすべて UDP の通信で埋める（端末側のソケットは開いたままにする）
SLOTS=$(xstat nat_slots)
ip netns exec "$NS_LAN" python3 "$TESTBED_DIR/tools/flows.py" client udp "$INET_HOST_ADDR" 9000 "$SLOTS" $((SECS + 30)) 20000 >/dev/null 2>&1 &
for _ in $(seq 50); do [ "$(xstat nat_used_udp)" = "$SLOTS" ] && break; sleep 0.2; done
[ "$(xstat nat_used_udp)" = "$SLOTS" ] || die "NAT 表を埋められません（nat_used_udp=$(xstat nat_used_udp)）"
# 送信ツールに渡す値は「送信元ポート × 65536 + 宛先ポート」（送信元は相手のポート 9000、宛先は外側ポート）
mapcalc_ports "$CE_PREFIX" | sort -n | head -n "$SLOTS" | awk '{print 9000 * 65536 + $1}' >"$TMP/ports"
if [ "${MAPEX_WANLOAD_SINK:-drop}" = drop ]; then
    kill "$DUMMY_PID"; sleep 0.5
    ip netns exec "$NS_LAN" "$MAPEX_BIN" dummy --drop --iface "$LAN_HOST_IF" >/dev/null 2>&1 &
    sleep 1
fi

MAC=$(nsx "$NS_ROUTER" cat "/sys/class/net/$P/address")
snap() {
    grep '^cpu[0-9]' /proc/stat >"$TMP/stat.$1"
    nsx "$NS_ROUTER" "$MAPEX_BIN" stats >"$TMP/stats.$1"
    nsx "$NS_ROUTER" "$MAPEX_BIN" stats --per-cpu >"$TMP/percpu.$1"
    nsx "$NS_ROUTER" ethtool -S "$P" >"$TMP/nic.$1"
    nsx "$NS_LAN" cat "/sys/class/net/$LAN_HOST_IF/statistics/rx_packets" >"$TMP/lanrx.$1"
}
delta() { echo $(($(awk -v k="$2" '$1 == k {print $2}' "$TMP/$1.1") - $(awk -v k="$2" '$1 == k {print $2}' "$TMP/$1.0"))); }
SRCMAC=$(nsx "$NS_NGN" cat "/sys/class/net/$NGN_CE_IF/address")
FRAME=$(python3 - "$MAC" "$SRCMAC" "$BR_ADDR" "$CE_ADDR" "$INET_HOST_ADDR" "$CE_IPV4" "${MAPEX_WANLOAD_FLOWLABEL:+1}" <<'PY'
import socket, struct, sys
dmac, smac, s6, d6, s4, d4, fl = sys.argv[1:8]
payload = bytes(18)
udp = struct.pack("!HHHH", 9000, 0, 8 + len(payload), 0) + payload   # 宛先ポートは送信ツールが書く。チェックサムは無し
ip4 = struct.pack("!BBHHHBBH4s4s", 0x45, 0, 20 + len(udp), 0, 0x4000, 64, 17, 0,
                  socket.inet_aton(s4), socket.inet_aton(d4))
c = sum(struct.unpack("!10H", ip4)); c = (c & 0xffff) + (c >> 16); c = ~(c + (c >> 16)) & 0xffff
ip4 = ip4[:10] + struct.pack("!H", c) + ip4[12:]
ip6 = struct.pack("!IHBB", 0x60000000 | (0x12345 if fl else 0), len(ip4) + len(udp), 4, 64) + \
    socket.inet_pton(socket.AF_INET6, s6) + socket.inet_pton(socket.AF_INET6, d6)
print((bytes.fromhex(dmac.replace(":", "")) + bytes.fromhex(smac.replace(":", "")) + b"\x86\xdd" + ip6 + ip4 + udp).hex())
PY
)
RXCPU=""
snap 0
if [ -n "${MAPEX_WANLOAD_PERF:-}" ]; then
    (sleep 2; perf record -a -o "$TMP/perf.data" -- sleep $((SECS > 6 ? 4 : 2)) >/dev/null 2>&1) &
    PERF_PID=$!
fi
gen=$(nsx "$NS_NGN" "$MAPEX_BIN" wanload --iface "$NGN_CE_IF" --frame-hex "$FRAME" --ports "$TMP/ports" \
    --seconds "$SECS" --cpus "$GEN_CPUS" --rate "${MAPEX_WANLOAD_RATE:-0}" 2>&1)
snap 1

echo "条件：mapex run の追加の引数「$*」、送信ツールの CPU $GEN_CPUS、$SECS 秒、フローラベル $([ -n "${MAPEX_WANLOAD_FLOWLABEL:-}" ] && echo '0 以外' || echo '0')、端末側 ${MAPEX_WANLOAD_SINK:-drop}、送信の上限 ${MAPEX_WANLOAD_RATE:-0}"
echo "送信：$gen"
echo "NIC（$P）：受信 $(($(delta nic rx_packets:) / SECS)) pps、取りこぼし（rx_missed_errors）$(($(delta nic rx_missed_errors:) / SECS)) pps"
echo "  受信キューごとの数：$(for q in 0 1 2 3 4 5 6 7; do d=$(delta nic "rx_queue_${q}_packets:" 2>/dev/null); [ "${d:-0}" -gt 0 ] && printf 'q%s=%s ' "$q" "$d"; done)"
echo "mapex：wan_nat $(($(delta stats wan_nat) / SECS)) pps、wan_drop_no_entry $(($(delta stats wan_drop_no_entry) / SECS)) pps"
echo "  wan_nat（CPU ごとの増分）：$(awk 'NR == FNR { if ($1 == "wan_nat") for (i = 2; i <= NF; i++) { split($i, kv, "="); b[kv[1]] = kv[2] } next }
    $1 == "wan_nat" { for (i = 2; i <= NF; i++) { split($i, kv, "="); if (kv[2] - b[kv[1]] > 0) printf "%s=%d ", kv[1], kv[2] - b[kv[1]] } }' "$TMP/percpu.0" "$TMP/percpu.1")"
echo "mapex のその他のカウンター（増分）：$(awk 'NR == FNR { b[$1] = $2; next } $1 != "wan_nat" && $2 - b[$1] != 0 && $1 !~ /^nat_/ { printf "%s +%d ", $1, $2 - b[$1] }' "$TMP/stats.0" "$TMP/stats.1")"
echo "端末側（$LAN_HOST_IF）の受信：$((($(cat "$TMP/lanrx.1") - $(cat "$TMP/lanrx.0")) / SECS)) pps"
echo "CPU ごとの使用率（アイドル以外の割合。うち softirq）："
awk 'NR == FNR { for (i = 2; i <= 9; i++) a[$1, i] = $i; next }
    { tot = 0; for (i = 2; i <= 9; i++) { d[i] = $i - a[$1, i]; tot += d[i] }
      printf "  %s %5.1f%%（softirq %5.1f%%、system %5.1f%%、user %5.1f%%）\n", $1, 100 * (tot - d[5] - d[6]) / tot, 100 * d[8] / tot, 100 * d[4] / tot, 100 * d[2] / tot }' "$TMP/stat.0" "$TMP/stat.1"
if [ -n "${MAPEX_WANLOAD_PERF:-}" ]; then
    wait "$PERF_PID"
    echo "perf（CPU ごとの上位の関数）："
    perf report -i "$TMP/perf.data" --no-children --sort cpu,symbol --stdio 2>/dev/null | grep -v '^#' | grep '%' | grep -v '^ *|' | grep -v -- '--' | head -40
fi
