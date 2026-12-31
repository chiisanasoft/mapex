#!/usr/bin/env bash
# LAN 側へのネイティブ IPv6 の提供（設定 [lan_ipv6]）の確認。
#
# 前提：MAPEX_NET=1 testbed/up.sh で作った testbed（物理ポートの構成とも組み合わせられる）。
# RA を送るソフトウェアは未実装なので、LAN の端末のアドレスと既定の経路は、このスクリプトが手動で設定する。
# 確認すること：
#   [1] net up：IPv6 の転送、LAN の IF の /64、受け取ったプレフィックス全体への unreachable の経路、フィルター
#   [2] LAN の端末から inet-host へ、IPv6 で ping・TCP・UDP が通る（XDP を載せた状態。IPv4 の MAP-E も同時に通る）
#   [3] WAN から LAN への新しい通信は破棄される
#   [4] LAN からの、送信元が LAN の /64 でないパケットと、IPv4-in-IPv6 を直接送るパケットは破棄される
#   [5] 割り当てていない /64 宛てのパケットは、上流へ戻さない
#   [6] プレフィックスの取得・変更・期限切れで、割り当てが変わる・消える
#   [7] net down で、net up の前の状態に戻る
# MAPEX_WAN_SPREAD=<CPU,...> を付けると、cpumap の振り分けを有効にして確認する。
# 終了時は、up.sh の直後と同じ状態（net up fallback）に戻す。
set -uo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib/common.sh"
require_linux_root
testbed_begin use
net_mode || die "MAPEX_NET=1 testbed/up.sh で作った testbed で実行してください"
[ -x "$MAPEX_BIN" ] || die "mapex のバイナリがありません: $MAPEX_BIN"
eval "$(mapcalc "$CE_PREFIX" CE_)"

PASS=0; FAIL=0
ok() { PASS=$((PASS + 1)); echo "  PASS $1"; }
ng() { FAIL=$((FAIL + 1)); echo "  FAIL $1"; [ -n "${2:-}" ] && echo "$2" | sed 's/^/       /'; }
R() { nsx "$NS_ROUTER" "$@"; }
M() { nsx "$NS_ROUTER" "$MAPEX_BIN" "$@"; }
PROBE="$TESTBED_DIR/tools/v6probe.py"
TMP=$(mktemp -d /tmp/mapex-v6-check.XXXX)
PIDS=()
MAPEX_PID=""
LAN_PHYS=0; WAN_PHYS=0
is_phys "$NS_ROUTER" "$ROUTER_LAN_IF" && LAN_PHYS=1
is_phys "$NS_ROUTER" "$ROUTER_WAN_IF" && WAN_PHYS=1

# プレフィックスの中の /64 と、その中のアドレスを計算する：v6 <プレフィックス> <番号> <下位 64 ビット>
v6() { python3 -c 'import ipaddress, sys
n = ipaddress.ip_network(sys.argv[1])
print(ipaddress.ip_address(int(n.network_address) + (int(sys.argv[2]) << 64) + int(sys.argv[3], 16)))' "$@"; }
LAN6_NET="$(v6 "$CE_PREFIX" "$LAN6_SUBNET_ID" 0)/64"
ROUTER6=$(v6 "$CE_PREFIX" "$LAN6_SUBNET_ID" 1)
HOST6=$(v6 "$CE_PREFIX" "$LAN6_SUBNET_ID" 10)
UNUSED6=$(v6 "$CE_PREFIX" $((LAN6_SUBNET_ID + 1)) 1)     # 割り当てていない /64 の中のアドレス
SPOOF6=2001:db8:bad::10                                  # LAN の /64 の外の送信元
# 変更後のプレフィックス（擬似 BR だけが知っている別の契約者の値を借りる）
NEW_PREFIX=${BR_EXTRA_CE_PREFIXES%% *}
NEW_ROUTER6=$(v6 "$NEW_PREFIX" "$LAN6_SUBNET_ID" 1)

stop_mapex() {
    [ -n "$MAPEX_PID" ] && kill "$MAPEX_PID" 2>/dev/null && wait "$MAPEX_PID" 2>/dev/null
    MAPEX_PID=""
}
cleanup() {
    stop_mapex
    kill "${PIDS[@]}" 2>/dev/null
    nsx "$NS_LAN" ip -6 addr del "$HOST6/64" dev "$LAN_HOST_IF" 2>/dev/null
    nsx "$NS_LAN" ip -6 addr del "$SPOOF6/128" dev "$LAN_HOST_IF" 2>/dev/null
    nsx "$NS_LAN" ip -6 route del default 2>/dev/null
    [ "$LAN_PHYS" = 1 ] || nsx "$NS_LAN" ethtool -K "$LAN_HOST_IF" tx on >/dev/null 2>&1
    nsx "$NS_INET" ethtool -K "$INET_HOST_IF" tx on >/dev/null 2>&1
    # up.sh の直後と同じ状態に戻す
    net_down >/dev/null 2>&1
    rm -f "$NET_PREFIX_STATE"
    NET_LAN6=0 NET_PD=0 net_up fallback >/dev/null 2>&1 || echo "警告: net up fallback に失敗しました" >&2
    rm -rf "$TMP"
    testbed_exit_guard
}
trap cleanup EXIT

snapshot() {
    {
        echo "== addr"; R ip -o addr | awk '{$1 = ""; print}' | sed 's/ valid_lft.*//' | sort
        echo "== route"; R ip route show table all | sort
        echo "== route6"; R ip -6 route show table all | sed 's/ expires [0-9]*sec//' | sort
        echo "== rule"; R ip rule; R ip -6 rule
        echo "== nft"; R nft list ruleset | sed 's/packets [0-9]* bytes [0-9]*/packets N bytes N/'
        echo "== sysctl"; R sysctl net.ipv4.ip_forward net.ipv6.conf.all.forwarding
    } >"$1"
}
fw_counter() { R nft list counter inet mapex_fw "$1" 2>/dev/null | awk '/packets/ {print $2}'; }
xstat() { M stats 2>/dev/null | awk -v k="$1" '$1 == k {print $2}'; }
# 比較の前に、リンクの復帰（物理ポートは XDP を外すとリンクが数秒落ちる）と、重複検出の完了を待つ
wait_dad() {
    wait_carrier "$NS_ROUTER" "$ROUTER_LAN_IF" 30; wait_carrier "$NS_ROUTER" "$ROUTER_WAN_IF" 30
    for _ in $(seq 50); do R ip -6 addr | grep -q tentative || break; sleep 0.1; done
}
expect_ok() { local d=$1; shift; if "$@" >"$TMP/cmd.log" 2>&1; then ok "$d"; else ng "$d" "$(tail -3 "$TMP/cmd.log")"; fi; }
expect_fail() { local d=$1; shift; if "$@" >/dev/null 2>&1; then ng "$d（通ってしまった）"; else ok "$d"; fi; }
lan6_elements() { R nft list set inet mapex_fw lan6 2>/dev/null | tr -d '\n' | sed -n 's/.*elements = { *\([^}]*\) *}.*/\1/p' | tr -d ' '; }

# ------------------------------------------------------------------------
echo "[1] net up（[lan_ipv6] を有効にする）"
net_down >"$TMP/down0.log" 2>&1 || ng "最初の net down" "$(cat "$TMP/down0.log")"
wait_dad
snapshot "$TMP/s0"
[ "$(R sysctl -n net.ipv6.conf.all.forwarding)" = 0 ] && ok "net up の前は、IPv6 の転送は無効" || ng "net up の前の forwarding" "$(R sysctl net.ipv6.conf.all.forwarding)"
# 番号 0（CE アドレスと同じ /64）は未対応
NET_LAN6=1 NET_LAN6_SUBNET=0 net_write_config xdp
if M net plan --config "$NET_CONFIG" >"$TMP/plan0.log" 2>&1; then ng "subnet_id = 0 が受け付けられた"; else
    grep -q "subnet_id = 0 は未対応" "$TMP/plan0.log" && ok "subnet_id = 0 は未対応のエラーになる" || ng "subnet_id = 0 のエラーの表示" "$(cat "$TMP/plan0.log")"
fi
NET_LAN6=1 net_write_config xdp
M net plan --config "$NET_CONFIG" >"$TMP/plan.log" 2>&1
snapshot "$TMP/s0b"
if grep -q "sysctl net.ipv6.conf.all.forwarding=1" "$TMP/plan.log" && grep -q "ip addr add $ROUTER6/64 dev $ROUTER_LAN_IF" "$TMP/plan.log" &&
    grep -q "ip -6 route add unreachable $CE_PREFIX" "$TMP/plan.log" && cmp -s "$TMP/s0" "$TMP/s0b"; then
    ok "net plan が IPv6 の手順を表示し、何も変更しない"
else ng "net plan" "$(grep -n 'ipv6\|-6\|lan6' "$TMP/plan.log"; diff "$TMP/s0" "$TMP/s0b")"; fi
if NET_LAN6=1 net_up xdp >"$TMP/up1.log" 2>&1; then ok "net up"; else ng "net up" "$(cat "$TMP/up1.log")"; fi
[ "$(R sysctl -n net.ipv6.conf.all.forwarding)" = 1 ] && ok "IPv6 の転送が有効" || ng "forwarding"
R ip -6 -o addr show dev "$ROUTER_LAN_IF" | grep -q " $ROUTER6/64 " && ok "LAN の IF に $ROUTER6/64" || ng "LAN の IF のアドレス" "$(R ip -6 -o addr show dev "$ROUTER_LAN_IF")"
R ip -6 route show | grep -q "^unreachable $CE_PREFIX " && ok "受け取ったプレフィックス全体への unreachable の経路" || ng "unreachable の経路" "$(R ip -6 route show)"
[ "$(lan6_elements)" = "$LAN6_NET" ] && ok "フィルターの集合 lan6 は $LAN6_NET" || ng "集合 lan6" "$(R nft list set inet mapex_fw lan6)"
R ip -6 -o addr show dev "$ROUTER_WAN_IF" | grep -q " $CE_ADDR/128 " && ok "CE アドレス（$CE_ADDR）は WAN の IF にあり、LAN の /64 の外" || ng "CE アドレス" "$(R ip -6 -o addr show dev "$ROUTER_WAN_IF")"
wait_dad

# ---- LAN の端末（RA の代わりに手動で設定）、サーバー、mapex ----
nsx "$NS_LAN" ip -6 addr add "$HOST6/64" dev "$LAN_HOST_IF" nodad
nsx "$NS_LAN" ip -6 route add default via "$ROUTER6"
[ "$LAN_PHYS" = 1 ] || nsx "$NS_LAN" ethtool -K "$LAN_HOST_IF" tx off >/dev/null
nsx "$NS_INET" ethtool -K "$INET_HOST_IF" tx off >/dev/null
if [ "$LAN_PHYS" != 1 ]; then ip netns exec "$NS_LAN" "$MAPEX_BIN" dummy --iface "$LAN_HOST_IF" >"$TMP/dummy-lan.log" 2>&1 & PIDS+=($!); fi
if [ "$WAN_PHYS" != 1 ]; then ip netns exec "$NS_NGN" "$MAPEX_BIN" dummy --iface "$NGN_CE_IF" >"$TMP/dummy-ngn.log" 2>&1 & PIDS+=($!); fi
ip netns exec "$NS_INET" python3 "$PROBE" serve 8090 >"$TMP/srv-inet.log" 2>&1 & PIDS+=($!)
ip netns exec "$NS_LAN" python3 "$PROBE" serve 8091 >"$TMP/srv-lan.log" 2>&1 & PIDS+=($!)
ip netns exec "$NS_ROUTER" "$MAPEX_BIN" run --config "$NET_CONFIG" \
    ${MAPEX_WAN_SPREAD:+--wan-spread-cpus "$MAPEX_WAN_SPREAD"} >"$TMP/mapex.log" 2>&1 &
MAPEX_PID=$!
xdp_on() { R ip -o link show "$1" | grep -q ' xdp'; }
for _ in $(seq 40); do xdp_on "$ROUTER_LAN_IF" && xdp_on "$ROUTER_WAN_IF" && break; sleep 0.3; done
xdp_on "$ROUTER_LAN_IF" && xdp_on "$ROUTER_WAN_IF" || die "mapex を起動できません: $(cat "$TMP/mapex.log")"
wait_carrier "$NS_ROUTER" "$ROUTER_LAN_IF" 30; wait_carrier "$NS_ROUTER" "$ROUTER_WAN_IF" 30
for _ in $(seq 30); do grep -q ready "$TMP/srv-inet.log" && grep -q ready "$TMP/srv-lan.log" && break; sleep 0.1; done
echo "XDP: $(R ip -o link show "$ROUTER_WAN_IF" | grep -o ' xdp[a-z]* ' | tr -d ' ')${MAPEX_WAN_SPREAD:+、振り分け先 $MAPEX_WAN_SPREAD}"

# ------------------------------------------------------------------------
echo "[2] LAN の端末から inet-host へ（IPv6。XDP を載せた状態）"
# リンクの復帰と近隣探索が済むまで繰り返す
for _ in 1 2 3 4 5 6; do nsx "$NS_LAN" ping -6 -c 1 -W 2 "$INET6_HOST_ADDR" >/dev/null 2>&1 && break; done
p_lan=$(xstat lan_pass_not_ipv4); p_wan=$(xstat wan_pass_ipv6_other); nat=$(xstat lan_nat)
expect_ok "ping6 lan -> inet（$HOST6 -> $INET6_HOST_ADDR）" nsx "$NS_LAN" ping -6 -c 3 -W 2 "$INET6_HOST_ADDR"
expect_ok "TCP（IPv6）" nsx "$NS_LAN" python3 "$PROBE" tcp "$INET6_HOST_ADDR" 8090
expect_ok "UDP（IPv6）" nsx "$NS_LAN" python3 "$PROBE" udp "$INET6_HOST_ADDR" 8090
grep -q "tcp from $HOST6\$" "$TMP/srv-inet.log" && grep -q "udp from $HOST6 " "$TMP/srv-inet.log" && ok "inet-host から見た送信元は端末のアドレス（$HOST6。NAT されない）" || ng "inet-host から見た送信元" "$(cat "$TMP/srv-inet.log")"
# 振り分けありのときは、WAN 側の IPv4-in-IPv6 でないパケットは wan_spread が数えずに通常経路へ渡す
if [ -n "${MAPEX_WAN_SPREAD:-}" ]; then
    [ "$(xstat lan_pass_not_ipv4)" -gt "$p_lan" ] && ok "XDP は IPv6 を通常経路へ渡している（lan_pass_not_ipv4 が増えた。WAN 側は数えない）" || ng "XDP のカウンター" "$(M stats | grep -E 'pass')"
else
    [ "$(xstat lan_pass_not_ipv4)" -gt "$p_lan" ] && [ "$(xstat wan_pass_ipv6_other)" -gt "$p_wan" ] && ok "XDP は IPv6 を通常経路へ渡している（lan_pass_not_ipv4・wan_pass_ipv6_other が増えた）" || ng "XDP のカウンター" "$(M stats | grep -E 'pass')"
fi
for _ in 1 2 3 4 5; do nsx "$NS_LAN" ping -c 1 -W 2 "$INET_HOST_ADDR" >/dev/null 2>&1; [ "$(xstat lan_nat)" -gt "$nat" ] && break; done
expect_ok "同時に、IPv4（MAP-E）の ping も通る" nsx "$NS_LAN" ping -c 2 -W 2 "$INET_HOST_ADDR"
[ "$(xstat lan_nat)" -gt "$nat" ] && ok "IPv4 は XDP で転送されている（lan_nat が増えた）" || ng "lan_nat が増えない" "$(M stats | grep -E '^lan_')"
expect_ok "ルーター自身から inet-host へ ping6" R ping -6 -c 2 -W 2 "$INET6_HOST_ADDR"

# ------------------------------------------------------------------------
echo "[3] WAN から LAN への新しい通信は破棄する"
d0=$(fw_counter forward6_dropped)
: >"$TMP/srv-lan.mark"; lines=$(wc -l <"$TMP/srv-lan.log")
expect_fail "inet -> 端末 の TCP（新しい接続）" nsx "$NS_INET" python3 "$PROBE" tcp "$HOST6" 8091
expect_fail "inet -> 端末 の UDP" nsx "$NS_INET" python3 "$PROBE" udp "$HOST6" 8091
expect_fail "inet -> 端末 の ping6" nsx "$NS_INET" ping -6 -c 2 -W 1 "$HOST6"
[ "$(wc -l <"$TMP/srv-lan.log")" = "$lines" ] && ok "端末には届いていない" || ng "端末に届いた" "$(tail -3 "$TMP/srv-lan.log")"
d1=$(fw_counter forward6_dropped)
[ "$((d1 - d0))" -ge 4 ] && ok "forward6_dropped が増えた（+$((d1 - d0))）" || ng "forward6_dropped" "$d0 -> $d1"
expect_fail "inet -> ルーターの LAN 側のアドレス（$ROUTER6）の ping6" nsx "$NS_INET" ping -6 -c 1 -W 1 "$ROUTER6"
expect_ok "LAN 側からは、ルーターの LAN 側のアドレスへ ping6 が通る" nsx "$NS_LAN" ping -6 -c 1 -W 2 "$ROUTER6"
expect_ok "破棄の後も、LAN から始めた通信は通る" nsx "$NS_LAN" python3 "$PROBE" tcp "$INET6_HOST_ADDR" 8090

# ------------------------------------------------------------------------
echo "[4] LAN からの不正なパケット"
nsx "$NS_LAN" ip -6 addr add "$SPOOF6/128" dev "$LAN_HOST_IF" nodad
s0=$(fw_counter forward6_spoofed)
expect_fail "送信元が LAN の /64 の外（$SPOOF6）の TCP" nsx "$NS_LAN" python3 "$PROBE" tcp "$INET6_HOST_ADDR" 8090 "$SPOOF6"
s1=$(fw_counter forward6_spoofed)
[ "$s1" -gt "$s0" ] && ok "forward6_spoofed が増えた（+$((s1 - s0))）" || ng "forward6_spoofed" "$s0 -> $s1"
grep -q "from $SPOOF6" "$TMP/srv-inet.log" && ng "inet-host に届いた" || ok "inet-host には届いていない"
nsx "$NS_LAN" ip -6 addr del "$SPOOF6/128" dev "$LAN_HOST_IF"
d0=$(fw_counter forward6_dropped)
nsx "$NS_LAN" python3 "$PROBE" ipip "$INET6_HOST_ADDR" 2>"$TMP/ipip.log" || ng "IPv4-in-IPv6 のパケットを送れない" "$(cat "$TMP/ipip.log")"
sleep 0.3
d1=$(fw_counter forward6_dropped)
[ "$d1" -gt "$d0" ] && ok "端末が直接送った IPv4-in-IPv6（Next Header 4）は破棄する" || ng "IPv4-in-IPv6 の破棄" "$d0 -> $d1"

# ------------------------------------------------------------------------
echo "[5] 割り当てていない /64 宛て"
# unreachable の経路に当たると、ip route get は「No route to host」で失敗する（経路が無ければ、既定の経路で上流を指す）
rget=$(R ip -6 route get "$UNUSED6" 2>&1)
echo "$rget" | grep -q "No route to host" && ok "$UNUSED6 への経路は unreachable（上流を指さない）" || ng "経路" "$rget"
nsx "$NS_INET" ping -6 -c 1 -W 2 "$UNUSED6" >"$TMP/unused.log" 2>&1
if grep -qi "time exceeded\|hop limit" "$TMP/unused.log"; then ng "上流との間で往復している" "$(cat "$TMP/unused.log")"
elif grep -qi "unreachable\|no route" "$TMP/unused.log"; then ok "inet-host には、到達不能のエラーが返る（往復しない）"
else ng "到達不能のエラーが返らない" "$(cat "$TMP/unused.log")"; fi
stop_mapex

# ------------------------------------------------------------------------
echo "[6] プレフィックスの取得・変更・期限切れ（mapex prefix）"
net_down >"$TMP/down1.log" 2>&1 || ng "net down" "$(cat "$TMP/down1.log")"
rm -f "$NET_PREFIX_STATE"
if NET_LAN6=1 NET_PD=1 net_up xdp >"$TMP/up2.log" 2>&1; then ok "net up（プレフィックスなし）"; else ng "net up（プレフィックスなし）" "$(cat "$TMP/up2.log")"; fi
v6_globals() { R ip -6 -o addr show dev "$ROUTER_LAN_IF" scope global | awk '{print $4}' | tr '\n' ' '; }
[ -z "$(v6_globals)" ] && [ -z "$(lan6_elements)" ] && ok "プレフィックスが無いあいだ、LAN の IF に IPv6 のアドレスは無い" || ng "プレフィックスなしの状態" "$(v6_globals) / $(lan6_elements)"
P() { M prefix "$@" --config "$NET_CONFIG" --net-state "$NET_STATE"; }
P set "$CE_PREFIX" --valid-secs 600 >"$TMP/set1.log" 2>&1 || ng "prefix set" "$(cat "$TMP/set1.log")"
[ "$(v6_globals)" = "$ROUTER6/64 " ] && [ "$(lan6_elements)" = "$LAN6_NET" ] && R ip -6 route show | grep -q "^unreachable $CE_PREFIX " && ok "取得：LAN の IF に $ROUTER6/64、集合と unreachable の経路も入る" || ng "取得の後" "$(v6_globals) / $(lan6_elements) / $(R ip -6 route show | grep unreachable)"
P set "$CE_PREFIX" --valid-secs 900 >"$TMP/set2.log" 2>&1
[ "$(v6_globals)" = "$ROUTER6/64 " ] && ok "更新（同じプレフィックス）：割り当ては変わらない" || ng "更新の後" "$(v6_globals)"
P set "$NEW_PREFIX" --valid-secs 600 >"$TMP/set3.log" 2>&1 || ng "prefix set（変更）" "$(cat "$TMP/set3.log")"
new_net="$(v6 "$NEW_PREFIX" "$LAN6_SUBNET_ID" 0)/64"
if [ "$(v6_globals)" = "$NEW_ROUTER6/64 " ] && [ "$(lan6_elements)" = "$new_net" ] && R ip -6 route show | grep -q "^unreachable $NEW_PREFIX " && ! R ip -6 route show | grep -q "^unreachable $CE_PREFIX "; then
    ok "変更：古い割り当てが消え、新しいプレフィックスの $NEW_ROUTER6/64 になる（集合・経路も）"
else ng "変更の後" "$(v6_globals) / $(lan6_elements) / $(R ip -6 route show | grep unreachable)"; fi
P clear >"$TMP/clear.log" 2>&1 || ng "prefix clear" "$(cat "$TMP/clear.log")"
if [ -z "$(v6_globals)" ] && [ -z "$(lan6_elements)" ] && ! R ip -6 route show | grep -q "^unreachable"; then ok "期限切れ・解放：割り当て、集合、unreachable の経路が消える"; else ng "解放の後" "$(v6_globals) / $(lan6_elements) / $(R ip -6 route show | grep unreachable)"; fi
[ "$(R sysctl -n net.ipv6.conf.all.forwarding)" = 1 ] && ok "プレフィックスが無くなっても、転送の設定とフィルターは残る（net down まで）" || ng "forwarding"
# /64 を受け取った場合は、IPv6 だけ設定しない（IPv4 の設定は行う）
P set "$(v6 "$CE_PREFIX" 0 0)/64" --valid-secs 600 >"$TMP/set64.log" 2>&1
if grep -q "LAN 側の IPv6 を設定しない" "$TMP/set64.log" && [ -z "$(v6_globals)" ] && R ip link show "$ROUTER_TUN_IF" >/dev/null 2>&1; then ok "/64 を受け取った場合は警告を出し、IPv6 だけ設定しない（トンネルは作る）"; else ng "/64 の場合" "$(cat "$TMP/set64.log"; v6_globals)"; fi
P clear >/dev/null 2>&1

# ------------------------------------------------------------------------
echo "[7] net down で元の状態に戻る"
net_down >"$TMP/down2.log" 2>&1 || ng "net down" "$(cat "$TMP/down2.log")"
rm -f "$NET_PREFIX_STATE"
wait_dad
snapshot "$TMP/s9"
if cmp -s "$TMP/s0" "$TMP/s9"; then ok "net down の後、net up の前と同じ（アドレス・経路・nftables・forwarding）"; else ng "net down の後の差分" "$(diff "$TMP/s0" "$TMP/s9")"; fi
[ "$(R sysctl -n net.ipv6.conf.all.forwarding)" = 0 ] && ok "IPv6 の転送は無効に戻っている" || ng "forwarding が戻っていない"

echo
echo "結果: PASS $PASS / FAIL $FAIL"
testbed_finish "$PASS" "$FAIL" 41
