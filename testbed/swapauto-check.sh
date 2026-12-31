#!/bin/bash
# 切り替えを実機だけで進めるスクリプト（crates/mapex/systemd/mapex-swap.sh）の確認。
#
# 構成：管理用のポートを、家の LAN と同じスイッチにつないだ状態（mx-lan の中のブリッジ）。管理用の IF には、
# 家の LAN と同じサブネットのアドレスと、既定の経路を付ける（実機の切り替えの前の状態に合わせる）。
# 「ケーブルを挿す・抜く」は、相手の IF（LAN は mx-lan の端末の IF、WAN は mx-ngn の IF）の UP・DOWN で行う。
# unit の起動・停止（systemctl）は、testbed 用の差し替え（MAPEX_SWAP_HOOKS）で、net up・mapex run・net down を
# 直接実行する。管理用の IF の設定のやり直し（networkctl）は、差し替えで何もしない。
#
#   [1] 仕掛けた時点で LAN のリンクが上がっている → 何も変えずにエラーで終わる
#   [2] 待つ時間のうちにリンクが上がらない → 何も変えずに終わる
#   [3] 待機中の取り消し（rollback）→ 何も変えずに終わる
#   [4] WAN のケーブルを挿しただけでは進まない。LAN のリンクが上がると進む：管理用の IF を無効にして起動し、
#       到達の判定を通って監視に入る。端末の通信は XDP で転送。confirm で監視を終える。
#       その後の rollback コマンド（arm が動いていない状態）で、元の状態に戻る
#   [5] WAN のケーブルを先につないだ状態で仕掛けられる（WAN の IF には、net up まで触れない）。監視中：LAN の短いリンク断では戻さない。LAN のケーブルを抜いたままにすると自動で戻す。
#       管理用の IF のアドレスが消えていても、控えた値で戻す
#   [6] 到達の判定が通らない → 自動で戻す
#   [7] unit の起動に失敗 → 自動で戻す
# 終了時は、up.sh の直後と同じ状態に戻す。
set -uo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib/common.sh"
require_linux_root
testbed_begin use
net_mode || die "MAPEX_NET=1 testbed/up.sh で作った testbed で実行してください"
[ -x "$MAPEX_BIN" ] || die "mapex のバイナリがありません: $MAPEX_BIN"
SWAP="$TESTBED_DIR/../crates/mapex/systemd/mapex-swap.sh"

PASS=0; FAIL=0
ok() { PASS=$((PASS + 1)); echo "  PASS $1"; }
ng() { FAIL=$((FAIL + 1)); echo "  FAIL $1"; [ -n "${2:-}" ] && echo "$2" | sed 's/^/       /'; }
R() { nsx "$NS_ROUTER" "$@"; }
L() { nsx "$NS_LAN" "$@"; }
M() { nsx "$NS_ROUTER" "$MAPEX_BIN" "$@"; }
TMP=$(mktemp -d /tmp/mapex-swapauto-check.XXXX)
chmod 755 "$TMP"
SDIR="$TMP/swap"
PIDS=(); ARM_PID=
LAN_PHYS=0; WAN_PHYS=0
is_phys "$NS_ROUTER" "$ROUTER_LAN_IF" && LAN_PHYS=1
is_phys "$NS_ROUTER" "$ROUTER_WAN_IF" && WAN_PHYS=1
MGMT=$ROUTER_MGMT_IF
SAME_ADDR="${ROUTER_LAN_ADDR%.*}.2"
MGMT_GW="${ROUTER_LAN_ADDR%.*}.254"
BRIDGED=0

wait_for() { local n=$(($1 * 5)) i; shift; for ((i = 0; i < n; i++)); do "$@" >/dev/null 2>&1 && return 0; sleep 0.2; done; return 1; }
xstat() { M stats 2>/dev/null | awk -v k="$1" '$1 == k {print $2}'; }
xdp_on() { R ip -o link show "$1" | grep -q ' xdp'; }
rcarrier() { [ "$(R cat "/sys/class/net/$1/carrier" 2>/dev/null)" = 1 ]; }
no_rcarrier() { ! rcarrier "$1"; }
flags() { R cat "/sys/class/net/$ROUTER_LAN_IF/flags" "/sys/class/net/$ROUTER_WAN_IF/flags" | tr '\n' ' '; }
st() { cat "$SDIR/status" 2>/dev/null; }
st_is() { st | grep -q "^$1"; }

# ケーブルを挿す・抜く
lan_unplug() { L ip link set "$LAN_HOST_IF" down; }
lan_plug() { L ip link set "$LAN_HOST_IF" up; }
wan_unplug() { nsx "$NS_NGN" ip link set "$NGN_CE_IF" down; }
wan_plug() {
    nsx "$NS_NGN" ip link set "$NGN_CE_IF" up
    # IF を落とすと、IPv6 のアドレスと経路が消える
    nsx "$NS_NGN" ip -6 addr replace "$NGN_CE_LL/64" dev "$NGN_CE_IF" nodad
    nsx "$NS_NGN" ip -6 route replace "$CE_PREFIX" via "$ROUTER_WAN_LL" dev "$NGN_CE_IF"
}
unplug_both() {
    lan_unplug; wan_unplug
    wait_for 15 no_rcarrier "$ROUTER_LAN_IF"; wait_for 15 no_rcarrier "$ROUTER_WAN_IF"
}

# プロセスが動いているか（終了して回収を待っているだけのものは、動いていない扱い。arm が先に終わると、
# mapex run の親がいなくなり、コンテナでは回収されないことがある）
alive() { [ -d "/proc/$1" ] && ! grep -q '^State:[[:space:]]*Z' "/proc/$1/status" 2>/dev/null; }
run_pid() { cat "$TMP/run.pid" 2>/dev/null; }
stop_run() {
    local p; p=$(run_pid)
    [ -n "$p" ] && kill "$p" 2>/dev/null && while alive "$p"; do sleep 0.2; done
    rm -f "$TMP/run.pid"
}
stop_arm() {
    [ -n "$ARM_PID" ] || return 0
    kill "$ARM_PID" 2>/dev/null
    wait "$ARM_PID" 2>/dev/null
    ARM_PID=
}
cleanup() {
    stop_arm
    stop_run
    kill "${PIDS[@]}" 2>/dev/null
    wait "${PIDS[@]}" 2>/dev/null
    net_down >/dev/null 2>&1
    lan_plug; wan_plug
    [ "$LAN_PHYS" = 1 ] || L ethtool -K "$LAN_HOST_IF" tx on >/dev/null 2>&1
    nsx "$NS_INET" ethtool -K "$INET_HOST_IF" tx on >/dev/null 2>&1
    if [ "$BRIDGED" = 1 ]; then
        L ip link set mgsw nomaster 2>/dev/null
        ip -n "$NS_LAN" link set mgsw netns "$NS_MGMT" name "$MGMT_HOST_IF" 2>/dev/null
        L ip link del br-sw 2>/dev/null
        L ip addr replace "$LAN_HOST_ADDR/$LAN_PLEN" dev "$LAN_HOST_IF"
        L ip route replace default via "$ROUTER_LAN_ADDR"
        nsx "$NS_MGMT" ip addr replace "$MGMT_HOST_ADDR/$MGMT_PLEN" dev "$MGMT_HOST_IF"
    fi
    # 管理用の IF と、LAN・WAN の IF を、up.sh の直後の状態に戻す
    nsx "$NS_MGMT" ip link set "$MGMT_HOST_IF" up
    R ip link set "$MGMT" up
    R ip route del default via "$MGMT_GW" dev "$MGMT" 2>/dev/null
    R ip addr flush dev "$MGMT" scope global 2>/dev/null
    R ip addr replace "$ROUTER_MGMT_ADDR/$MGMT_PLEN" dev "$MGMT"
    R ip link set "$ROUTER_LAN_IF" up; R ip link set "$ROUTER_WAN_IF" up
    wan_v6
    wait_carrier "$NS_ROUTER" "$MGMT" 10
    nsx "$NS_MGMT" ip route replace default via "$ROUTER_MGMT_ADDR"
    testbed_settle
    net_up fallback >/dev/null 2>&1 || echo "警告: net up fallback に失敗しました" >&2
    if [ "$FAIL" -gt 0 ]; then
        for f in arm.log hooks.log mapex.log; do echo "-- $f"; tail -n 20 "$TMP/$f" 2>/dev/null; done
    fi
    rm -rf "$TMP"
    testbed_exit_guard
}
trap cleanup EXIT

# arm を、router の名前空間で起動する：arm <引数…>
arm() {
    ip netns exec "$NS_ROUTER" env MAPEX_SWAP_DIR="$SDIR" MAPEX_SWAP_HOOKS="$TMP/hooks.sh" MAPEX_SWAP_TEST_FAIL="${TEST_FAIL:-}" \
        bash "$SWAP" arm --lan "$ROUTER_LAN_IF" --wan "$ROUTER_WAN_IF" --mgmt "$MGMT" --init 2 --settle 2 "$@" >"$TMP/arm.log" 2>&1 &
    ARM_PID=$!
}
# arm の終了を待ち、終了コードを rc に入れる
arm_rc() { wait "$ARM_PID"; rc=$?; ARM_PID=; }
# arm が待機に入るのを待つ。arm が WAN の IF を UP にした後で、testbed の固定のリンクローカルアドレスと
# IPv6 の既定の経路を入れ直す（IF を DOWN にすると消える。実機では RA で入るもの）
wan_v6() {
    R ip -6 addr replace "$ROUTER_WAN_LL/64" dev "$ROUTER_WAN_IF" nodad
    R ip -6 route replace default via "$NGN_CE_LL" dev "$ROUTER_WAN_IF"
}
armed_wait() { wait_for 20 st_is "armed:" || ng "待機に入らない" "$(st)"; }
wan_is_up() { (( $(R cat "/sys/class/net/$ROUTER_WAN_IF/flags") & 1 )); }
# LAN のケーブルを挿した後：net up が WAN の IF を UP にしたら、アドレスと経路を入れ直す
after_lan_plug() { wait_for 30 wan_is_up && wan_v6; }
swapcmd() { ip netns exec "$NS_ROUTER" env MAPEX_SWAP_DIR="$SDIR" MAPEX_SWAP_HOOKS="$TMP/hooks.sh" bash "$SWAP" "$@"; }
# 切り替えの前の状態か：管理用の IF は有効でアドレスと既定の経路があり、mapex の設定は入っておらず、LAN・WAN の IF の UP・DOWN も同じ
pristine() {
    local why=
    (( $(R cat "/sys/class/net/$MGMT/flags") & 1 )) || why+=" 管理用の IF が無効"
    R ip -o -4 addr show dev "$MGMT" | grep -q " $SAME_ADDR/" || why+=" 管理用のアドレスが無い"
    R ip route show default | grep -q "via $MGMT_GW dev $MGMT" || why+=" 管理用の既定の経路が無い"
    [ ! -e "$NET_STATE" ] || why+=" net up の状態ファイルがある"
    R nft list table inet mapex_fw >/dev/null 2>&1 && why+=" nftables のテーブルがある"
    xdp_on "$ROUTER_LAN_IF" && why+=" XDP が載っている"
    [ -z "$(run_pid)" ] || why+=" mapex run が動いている"
    [ "$(flags)" = "$FLAGS0" ] || why+=" LAN・WAN の IF の状態が違う（$FLAGS0 -> $(flags)）"
    [ -z "$why" ] || { echo "$why"; return 1; }
}
expect_pristine() { local why; if why=$(pristine); then ok "$1"; else ng "$1" "$why / $(st)"; fi; }

# ------------------------------------------------------------------------
# 準備
net_down >"$TMP/down0.log" 2>&1 || ng "最初の net down" "$(cat "$TMP/down0.log")"
[ "$LAN_PHYS" = 1 ] || L ethtool -K "$LAN_HOST_IF" tx off >/dev/null
nsx "$NS_INET" ethtool -K "$INET_HOST_IF" tx off >/dev/null
if [ "$LAN_PHYS" != 1 ]; then ip netns exec "$NS_LAN" "$MAPEX_BIN" dummy --iface "$LAN_HOST_IF" >"$TMP/dummy-lan.log" 2>&1 & PIDS+=($!); fi
if [ "$WAN_PHYS" != 1 ]; then ip netns exec "$NS_NGN" "$MAPEX_BIN" dummy --iface "$NGN_CE_IF" >"$TMP/dummy-ngn.log" 2>&1 & PIDS+=($!); fi
# 管理用のポートを、家の LAN と同じスイッチにつなぐ
BRIDGED=1
ip -n "$NS_MGMT" link set "$MGMT_HOST_IF" netns "$NS_LAN" name mgsw
L ip link add br-sw type bridge
L ip link set br-sw up
L ip addr flush dev "$LAN_HOST_IF" scope global
L ip link set "$LAN_HOST_IF" master br-sw
L ip link set mgsw master br-sw
L ip link set mgsw up
L ip addr add "$LAN_HOST_ADDR/$LAN_PLEN" dev br-sw
L ip route replace default via "$ROUTER_LAN_ADDR"
R ip addr flush dev "$MGMT" scope global
R ip addr add "$SAME_ADDR/$LAN_PLEN" dev "$MGMT"
wait_carrier "$NS_ROUTER" "$MGMT" 10
R ip route add default via "$MGMT_GW" dev "$MGMT"
# 実機の切り替えの前と同じく、LAN・WAN の IF は無効（DOWN）にしておく
R ip link set "$ROUTER_LAN_IF" down; R ip link set "$ROUTER_WAN_IF" down
FLAGS0=$(flags)
NET_SVC=0 net_write_config xdp
cat >"$TMP/hooks.sh" <<EOF
swap_start() {
    "$MAPEX_BIN" net up --config "$NET_CONFIG" --state "$NET_STATE" >>"$TMP/hooks.log" 2>&1 || return 1
    [ -z "\${MAPEX_SWAP_TEST_FAIL:-}" ] || return 1
    "$MAPEX_BIN" run --config "$NET_CONFIG" --net-state "$NET_STATE" >"$TMP/mapex.log" 2>&1 &
    echo \$! >"$TMP/run.pid"
}
swap_stop() {
    local p
    p=\$(cat "$TMP/run.pid" 2>/dev/null)
    if [ -n "\$p" ]; then
        kill "\$p" 2>/dev/null
        while [ -d "/proc/\$p" ] && ! grep -q '^State:[[:space:]]*Z' "/proc/\$p/status" 2>/dev/null; do sleep 0.2; done
        rm -f "$TMP/run.pid"
    fi
    [ ! -e "$NET_STATE" ] || "$MAPEX_BIN" net down --state "$NET_STATE" >>"$TMP/hooks.log" 2>&1
}
swap_reconfigure() { :; }
EOF

# ------------------------------------------------------------------------
echo "[1] 仕掛けた時点で LAN のリンクが上がっている"
arm --target "$INET_HOST_ADDR" --wait 20 --init 12
arm_rc
[ "$rc" = 2 ] && st_is "error: 仕掛けた時点で" && ok "何も変えずにエラーで終わる（終了コード 2）" || ng "リンクが上がっている場合" "rc=$rc $(st)"
expect_pristine "何も変更していない"

# ------------------------------------------------------------------------
echo "[2] 待つ時間のうちにリンクが上がらない"
unplug_both
arm --target "$INET_HOST_ADDR" --wait 4
arm_rc
[ "$rc" = 4 ] && st_is "timeout:" && ok "待つ時間（4 秒）を過ぎると終わる（終了コード 4）" || ng "時間切れ" "rc=$rc $(st)"
expect_pristine "何も変更していない（リンクを待つために UP にした IF も、元に戻っている）"

# ------------------------------------------------------------------------
echo "[3] 待機中の取り消し"
arm --target "$INET_HOST_ADDR" --wait 60
armed_wait
swapcmd rollback >"$TMP/cmd.log" 2>&1
arm_rc
[ "$rc" = 3 ] && st_is "cancelled:" && ok "rollback コマンドで、待機が終わる（終了コード 3）" || ng "待機中の取り消し" "rc=$rc $(st)"
expect_pristine "何も変更していない"

# ------------------------------------------------------------------------
echo "[4] リンクが上がると進む → 判定 → 監視 → confirm"
arm --target "$INET_HOST_ADDR" --wait 60 --judge 60 --down-secs 12
armed_wait
wan_plug
sleep 5
st_is "armed:" && (( $(R cat "/sys/class/net/$MGMT/flags") & 1 )) && [ ! -e "$NET_STATE" ] && ! wan_is_up &&
    ok "WAN のケーブルを挿しただけでは進まない（待機のまま。管理用の IF は有効。WAN の IF は DOWN のまま）" || ng "WAN だけで進んだ" "$(st)"
t0=$(date +%s)
lan_plug; after_lan_plug
if wait_for 90 st_is "watching:"; then ok "LAN のリンクが上がると、起動して判定を通り、監視に入る（LAN を挿してから $(($(date +%s) - t0)) 秒）"
else ng "監視に入らない" "$(st)"; fi
if (( $(R cat "/sys/class/net/$MGMT/flags") & 1 )); then ng "管理用の IF が有効のまま"; else ok "管理用の IF は無効になっている"; fi
[ -e "$NET_STATE" ] && xdp_on "$ROUTER_LAN_IF" && xdp_on "$ROUTER_WAN_IF" && ok "net up が済み、XDP が LAN・WAN に載っている" || ng "起動の状態" "$(tail -3 "$TMP/hooks.log")"
grep -q "gratuitous ARP：$ROUTER_LAN_IF から $ROUTER_LAN_ADDR を 3 回送った" "$TMP/hooks.log" &&
    ok "net up の時点でリンクが上がっているので、net up の gratuitous ARP が送られる" || ng "net up の gratuitous ARP" "$(grep -i gratuitous "$TMP/hooks.log")"
nat0=$(xstat lan_nat)
for _ in 1 2 3 4 5 6; do L ping -c 1 -W 2 "$INET_HOST_ADDR" >/dev/null 2>&1 && break; done
L ping -c 3 -W 2 "$INET_HOST_ADDR" >/dev/null 2>&1 && [ "$(xstat lan_nat)" -gt "$nat0" ] &&
    ok "端末からインターネットへ通信できる（XDP で転送）" || ng "端末の通信" "lan_nat $nat0 -> $(xstat lan_nat)"
L ping -c 2 -W 2 "$ROUTER_LAN_ADDR" >/dev/null 2>&1 && L ping -c 2 -W 2 "$SAME_ADDR" >/dev/null 2>&1 &&
    ok "端末から、ルーターの LAN 側のアドレスと管理用のアドレスへ届く（どちらも LAN の IF 経由）" || ng "端末からルーターへ"
swapcmd confirm >"$TMP/cmd.log" 2>&1
arm_rc
[ "$rc" = 0 ] && st_is "confirmed:" && [ -e "$NET_STATE" ] && xdp_on "$ROUTER_LAN_IF" &&
    ok "confirm で監視が終わる（終了コード 0）。切り替えた状態は残る" || ng "confirm" "rc=$rc $(st) $(cat "$TMP/cmd.log")"
swapcmd rollback >"$TMP/cmd.log" 2>&1
st_is "rolled-back:" || ng "rollback コマンド" "$(st) $(cat "$TMP/cmd.log")"
R ip link set "$ROUTER_LAN_IF" down # arm が UP にした分。arm は終わっているので、手で戻す
expect_pristine "confirm の後の rollback コマンド（arm は動いていない）で、切り替えの前の状態に戻る"

# ------------------------------------------------------------------------
echo "[5] 監視中に、LAN のケーブルを抜く"
unplug_both
wan_plug
arm --target "$INET_HOST_ADDR" --wait 60 --judge 60 --down-secs 12
armed_wait
st_is "armed:" && ! wan_is_up && ok "WAN のケーブルを先につないだ状態で仕掛けられる（待機に入る。WAN の IF は DOWN のまま）" || ng "WAN をつないだ状態の arm" "$(st)"
lan_plug; after_lan_plug
wait_for 90 st_is "watching:" || ng "監視に入らない" "$(st)"
lan_unplug; sleep 1; lan_plug
sleep 14
st_is "watching:" && [ -e "$NET_STATE" ] && ok "LAN の短いリンク断（12 秒未満）では戻さない" || ng "短いリンク断で戻した" "$(st)"
# 管理のサービスが、無効にした IF のアドレスを消した場合に当たる状態
R ip addr del "$SAME_ADDR/$LAN_PLEN" dev "$MGMT"
t0=$(date +%s)
lan_unplug
arm_rc
[ "$rc" = 1 ] && st | grep -q "^rolled-back: .*リンクが 12 秒落ちた" && ok "LAN のケーブルを抜いたままにすると、自動で戻す（抜いてから $(($(date +%s) - t0)) 秒。終了コード 1）" || ng "自動で戻らない" "rc=$rc $(st)"
grep -q "アドレスが戻らないので、控えた値を付ける" "$TMP/arm.log" && ok "管理用の IF のアドレスが消えていた場合は、控えた値を付ける" || ng "アドレスの付け直し" "$(tail -5 "$TMP/arm.log")"
expect_pristine "戻した後は、切り替えの前の状態（管理用の IF は有効で、アドレスと既定の経路がある。mapex の設定は無い）"
L ping -c 2 -W 2 "$SAME_ADDR" >/dev/null 2>&1 && ok "戻した後、同じスイッチから管理用のアドレスへ届く" || ng "管理用のアドレスへ届かない" "$(R ip -br addr show dev "$MGMT")"

# ------------------------------------------------------------------------
echo "[6] 到達の判定が通らない"
unplug_both
arm --target 203.0.113.250 --wait 60 --judge 12 --down-secs 12
armed_wait
wan_plug; lan_plug; after_lan_plug
arm_rc
[ "$rc" = 1 ] && st | grep -q "^rolled-back: .*到達できなかった" && ok "判定の時間（12 秒）のうちに到達できないと、自動で戻す" || ng "判定の失敗" "rc=$rc $(st)"
expect_pristine "戻した後は、切り替えの前の状態"

# ------------------------------------------------------------------------
echo "[7] unit の起動に失敗"
unplug_both
TEST_FAIL=1 arm --target "$INET_HOST_ADDR" --wait 60 --judge 30 --down-secs 12
armed_wait
wan_plug; lan_plug; after_lan_plug
arm_rc
[ "$rc" = 1 ] && st | grep -q "^rolled-back: unit の起動に失敗" && ok "起動に失敗すると、すぐに戻す" || ng "起動の失敗" "rc=$rc $(st)"
expect_pristine "戻した後は、切り替えの前の状態（途中まで入った net up の設定も消えている）"

echo
echo "結果: PASS $PASS / FAIL $FAIL"
testbed_finish "$PASS" "$FAIL" 25
