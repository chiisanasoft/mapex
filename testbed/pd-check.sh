#!/usr/bin/env bash
# プレフィックスの取得（DHCPv6-PD）の確認。
#
# 前提：MAPEX_NET=1 testbed/up.sh で作った testbed（物理ポートの構成とも組み合わせられる）。
# 構成：mx-ngn で試験用の DHCPv6-PD サーバー（tools/dhcp6pd.py。RA も送る）、mx-router で dhcpcd を動かす。
#       dhcpcd のフックが mapex prefix hook を実行し、動いている mapex run が状態ファイルの変化で設定を更新する。
# 確認すること：
#   [1] プレフィックスが無い状態：net up はプレフィックスによらない設定だけ、mapex run は XDP を載せて待つ
#   [2] 取得：状態ファイル（権限 600）、通常経路（トンネル・NAT）、XDP での通信、dhcpcd が WAN の IF だけを扱う
#   [3] 更新（同じプレフィックス）：期限が延びる。NAT 表は消えず、通信中の TCP が続く
#   [4] プレフィックスの変更：MAP の計算をやり直し、NAT 表を消し、XDP を載せたまま設定を更新する
#   [5] サーバーが応答しない：期限切れで転送を止め、トンネルを外す。応答が戻れば再び取得する
#   [6] dhcpcd が止まったまま期限が切れた場合も、mapex run が転送を止めてトンネルを外す
#   [7] 切り替えのあいだも、ポートセット外・NAT されていない送信元のパケットが BR に届かない
# 終了時は、up.sh の直後と同じ状態（固定のプレフィックスで net up fallback）に戻す。
# 所要時間は 2〜3 分（期限切れを待つため）。
set -uo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib/common.sh"
require_linux_root
testbed_begin use
net_mode || die "MAPEX_NET=1 testbed/up.sh で作った testbed で実行してください"
[ -x "$MAPEX_BIN" ] || die "mapex のバイナリがありません: $MAPEX_BIN"
command -v dhcpcd >/dev/null || die "dhcpcd がありません"
dhcpcd_running && die "dhcpcd が既に動いています（この確認は、ほかの dhcpcd が無い状態で行う）"
eval "$(mapcalc "$CE_PREFIX" CE_)"
NEW_PREFIX=${BR_EXTRA_CE_PREFIXES%% *}
# 試験用のサーバーが返す DNS サーバー（ドキュメント用のアドレス）
DNS_LIST=2001:db8:ffff::53,2001:db8:ffff::54
eval "$(mapcalc "$NEW_PREFIX" NEW_)"
T1=5; T2=8; VALID=16

PASS=0; FAIL=0
ok() { PASS=$((PASS + 1)); echo "  PASS $1"; }
ng() { FAIL=$((FAIL + 1)); echo "  FAIL $1"; [ -n "${2:-}" ] && echo "$2" | sed 's/^/       /'; }
R() { nsx "$NS_ROUTER" "$@"; }
M() { R "$MAPEX_BIN" "$@"; }
TMP=$(mktemp -d /tmp/mapex-pd-check.XXXX)
SERVER_PID=; DHCPCD_PID=; MAPEX_PID=; HOLD_PID=; ECHO_PID=; DUMMY_PIDS=()
MADE_RUN_DIR=0
stop() { [ -n "$1" ] && kill "$1" 2>/dev/null && wait "$1" 2>/dev/null; }
cleanup() {
    stop "$HOLD_PID"; stop "$ECHO_PID"; stop "$DHCPCD_PID"; stop "$SERVER_PID"; stop "$MAPEX_PID"
    for pid in "${DUMMY_PIDS[@]}"; do stop "$pid"; done
    is_phys "$NS_ROUTER" "$ROUTER_LAN_IF" || nsx "$NS_LAN" ethtool -K "$LAN_HOST_IF" tx on >/dev/null 2>&1
    nsx "$NS_INET" ethtool -K "$INET_HOST_IF" tx on >/dev/null 2>&1
    nsx "$NS_NGN" ip -6 route del "$NEW_PREFIX" 2>/dev/null
    net_down >/dev/null 2>&1
    rm -f "$NET_PREFIX_STATE"
    # up.sh の直後と同じ状態に戻す（固定のプレフィックス、静的な既定の経路）
    R ip -6 route replace default via "$NGN_CE_LL" dev "$ROUTER_WAN_IF"
    NET_PD=0 net_up fallback >/dev/null 2>&1 || echo "警告: net up fallback に失敗しました" >&2
    [ "$MADE_RUN_DIR" = 1 ] && rmdir /run/dhcpcd 2>/dev/null
    if [ "$FAIL" -gt 0 ]; then
        for f in mapex.log dhcpcd.log server.log hook.log; do
            echo "-- $f"; grep -v 'ROUTERADVERT\|Router Advertisement' "$TMP/$f" 2>/dev/null | tail -n 40
        done
    fi
    rm -rf "$TMP"
    testbed_exit_guard
}
trap cleanup EXIT

xstat() { M stats 2>/dev/null | awk -v k="$1" '$1 == k {print $2}'; }
xdp_on() { R ip link show "$1" | grep -q 'prog/xdp'; }
# wait_for <秒> <コマンド...> … コマンドが成功するまで待つ
wait_for() { local n=$(($1 * 5)) i; shift; for ((i = 0; i < n; i++)); do "$@" >/dev/null 2>&1 && return 0; sleep 0.2; done; return 1; }
state_prefix() { sed -n 's/^prefix=//p' "$NET_PREFIX_STATE" 2>/dev/null; }
state_expires() { sed -n 's/^expires=//p' "$NET_PREFIX_STATE" 2>/dev/null; }
state_is() { [ "$(state_prefix)" = "$1" ]; }
log_count() { grep -c "$1" "$TMP/server.log" 2>/dev/null; }
lan_ping() { nsx "$NS_LAN" ping -c 1 -W 1 "$INET_HOST_ADDR"; }
expect_ok() { local d=$1; shift; if "$@" >/dev/null 2>&1; then ok "$d"; else ng "$d"; fi; }
expect_fail() { local d=$1; shift; if "$@" >/dev/null 2>&1; then ng "$d（通ってしまった）"; else ok "$d"; fi; }
# inet 側から見た送信元のポート（UDP）
seen_port() {
    nsx "$NS_LAN" python3 -c 'import socket, sys
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.settimeout(2)
s.sendto(b"x", (sys.argv[1], 7077)); print(s.recv(64).decode())' "$INET_HOST_ADDR" 2>/dev/null
}
psid_of() { echo $((($1 >> 4) & 0xff)); }
# mgmt0・lan0 の設定（dhcpcd が変更していないことの確認用）。重複検出の途中の印（tentative）は比べない
other_ifaces() {
    for ifc in "$ROUTER_MGMT_IF" "$ROUTER_LAN_IF"; do
        R ip -o addr show dev "$ifc" | awk '{$1 = ""; print}' | sed -e 's/ valid_lft.*//' -e 's/ tentative//'
        R ip route show dev "$ifc"; R ip -6 route show dev "$ifc"
    done
}

br_counter() { nsx "$NS_BR" nft list counter ip mapex_br "$1" | awk '/packets/ {print $2}'; }
bad_before=$(br_counter bad_src)

# ---- 準備 ----------------------------------------------------------------
net_down >/dev/null 2>&1
rm -f "$NET_PREFIX_STATE"
# 既定の経路は、dhcpcd が RA から設定する（実機と同じ）
R ip -6 route del default 2>/dev/null
# 試験用のサーバーは、プレフィックスを配るだけで経路を追加しない。変更後のプレフィックス宛ての経路をここで入れる
nsx "$NS_NGN" ip -6 route add "$NEW_PREFIX" via "$ROUTER_WAN_LL" dev "$NGN_CE_IF"
# inet 側：送信元のポートを返す UDP サーバー、接続を保持する TCP サーバー
ip netns exec "$NS_INET" python3 -c 'import socket, sys, threading
u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); u.bind((sys.argv[1], 7077))
def udp():
    while True:
        d, a = u.recvfrom(64); u.sendto(str(a[1]).encode(), a)
threading.Thread(target=udp, daemon=True).start()
t = socket.socket(); t.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); t.bind((sys.argv[1], 7078)); t.listen(8)
def echo(c):
    while True:
        d = c.recv(64)
        if not d: return
        c.sendall(d)
while True: threading.Thread(target=echo, args=(t.accept()[0],), daemon=True).start()' "$INET_HOST_ADDR" >/dev/null 2>&1 &
ECHO_PID=$!

# verify.sh --xdp と同じ準備：veth では、端末側のチェックサムのオフロードを切り、
# XDP_REDIRECT を受け取る側（相手の veth）に XDP プログラムを載せる（物理ポートでは不要）
nsx "$NS_INET" ethtool -K "$INET_HOST_IF" tx off >/dev/null
if ! is_phys "$NS_ROUTER" "$ROUTER_LAN_IF"; then
    nsx "$NS_LAN" ethtool -K "$LAN_HOST_IF" tx off >/dev/null
    ip netns exec "$NS_LAN" "$MAPEX_BIN" dummy --iface "$LAN_HOST_IF" >/dev/null 2>&1 &
    DUMMY_PIDS+=($!)
fi
if ! is_phys "$NS_ROUTER" "$ROUTER_WAN_IF"; then
    ip netns exec "$NS_NGN" "$MAPEX_BIN" dummy --iface "$NGN_CE_IF" >/dev/null 2>&1 &
    DUMMY_PIDS+=($!)
fi

# ------------------------------------------------------------------------
echo "[1] プレフィックスが無い状態"
export NET_PD=1
out=$(net_up xdp 2>&1) && echo "$out" | grep -q 'プレフィックスが無い' && ok "net up は、プレフィックスによらない設定だけを行う" || ng "net up" "$out"
R ip link show "$ROUTER_TUN_IF" >/dev/null 2>&1 && ng "トンネルがある" || ok "トンネルは無い"
[ -e "$NET_STATE.map" ] && ng "プレフィックスで決まる設定の状態ファイルがある" || ok "プレフィックスで決まる設定は行っていない"
ip netns exec "$NS_ROUTER" "$MAPEX_BIN" run --config "$NET_CONFIG" --net-state "$NET_STATE" \
    --gc-interval-ms 300 >"$TMP/mapex.log" 2>&1 &
MAPEX_PID=$!
wait_for 15 xdp_on "$ROUTER_LAN_IF" && wait_for 15 xdp_on "$ROUTER_WAN_IF" && grep -q 'まだ受け取っていない' "$TMP/mapex.log" &&
    ok "mapex run は XDP を載せて、プレフィックスを待つ" || ng "mapex run が起動しない" "$(cat "$TMP/mapex.log")"
# 物理ポートでは、XDP を載せるとリンクが数秒落ちる
wait_for 20 nsx "$NS_ROUTER" ping -6 -c 1 -W 1 "$NGN_CE_LL%$ROUTER_WAN_IF"
wait_for 20 nsx "$NS_LAN" ping -c 1 -W 1 "$ROUTER_LAN_ADDR"
expect_fail "lan -> inet の ping は通らない" lan_ping
other_ifaces >"$TMP/other.before"

# ------------------------------------------------------------------------
echo "[2] プレフィックスの取得"
# 実回線のサーバーと同じく、vendor-class 付きの Solicit には応答させない
printf 'prefix=%s\nno_vendor_class=1\ndns=%s\n' "$CE_PREFIX" "$DNS_LIST" >"$TMP/ctl"
ip netns exec "$NS_NGN" python3 "$TESTBED_DIR/tools/dhcp6pd.py" "$NGN_CE_IF" "$TMP/ctl" "$TMP/server.log" \
    --t1 "$T1" --t2 "$T2" --valid "$VALID" >"$TMP/server.out" 2>&1 &
SERVER_PID=$!
# フック：mapex prefix hook を実行するだけ。dhcpcd が渡す環境変数を mapex が読む
cat >"$TMP/hook" <<HOOK
#!/bin/sh
echo "\$reason \$interface" >>"$TMP/hook.log"
exec "$MAPEX_BIN" prefix hook --config "$NET_CONFIG" --net-state "$NET_STATE" >>"$TMP/hook.log" 2>&1
HOOK
chmod 700 "$TMP/hook"
# dhcpcd の設定：実機に導入するもの（crates/mapex/systemd/dhcpcd.conf.in）から作る。
# 置き換えるのは WAN の IF 名とフックの場所だけ。
sed -e "s|@WAN@|$ROUTER_WAN_IF|g" -e "s|^script .*|script $TMP/hook|" \
    "$TESTBED_DIR/../crates/mapex/systemd/dhcpcd.conf.in" >"$TMP/dhcpcd.conf"
grep -qx "script $TMP/hook" "$TMP/dhcpcd.conf" && grep -qx "allowinterfaces $ROUTER_WAN_IF" "$TMP/dhcpcd.conf" || die "dhcpcd の設定を作れない"
# dhcpcd が書くファイル（リース、pid、制御用ソケット）は、この実行だけのマウントに置く（ホストに残さない）
[ -d /run/dhcpcd ] || { mkdir /run/dhcpcd && MADE_RUN_DIR=1; }
cat >"$TMP/wrap" <<'WRAP'
#!/bin/sh
mkdir -p /var/lib/dhcpcd
mount -t tmpfs tmpfs /var/lib/dhcpcd && mount -t tmpfs tmpfs /run/dhcpcd || exit 1
exec "$@"
WRAP
chmod 700 "$TMP/wrap"
dhcpcd_start() {
    ip netns exec "$NS_ROUTER" "$TMP/wrap" dhcpcd -B -d -f "$TMP/dhcpcd.conf" "$ROUTER_WAN_IF" >>"$TMP/dhcpcd.log" 2>&1 &
    DHCPCD_PID=$!
}
# WAN の IF のアドレスの重複検出が終わってから dhcpcd を起動する。up.sh の直後は、自動のリンクローカルアドレスが
# まだ検出の途中で、このとき起動すると、dhcpcd が待ち受けるアドレスと Solicit の送信元（testbed が付けた
# もう 1 個のリンクローカルアドレス）が食い違い、サーバーの応答が dhcpcd に届かない（testbed だけの事情。
# 実機の WAN の IF のリンクローカルアドレスは 1 個）
wan_dad_done() { ! R ip -6 addr show dev "$ROUTER_WAN_IF" | grep -q tentative; }
wait_for 10 wan_dad_done || die "WAN の IF のアドレスの重複検出が終わらない"
dhcpcd_start
wait_for 20 state_is "$CE_PREFIX" && ok "状態ファイルにプレフィックスが入る" || ng "状態ファイル" "$(cat "$NET_PREFIX_STATE" 2>&1)"
[ "$(stat -c %a "$NET_PREFIX_STATE" 2>/dev/null)" = 600 ] && ok "状態ファイルの権限は 600" || ng "状態ファイルの権限" "$(stat -c %a "$NET_PREFIX_STATE" 2>&1)"
grep -q 'rx SOLICIT duid_type=3 rapid_commit=0 reconf_accept=1 ia_pd=1 oro=23,82,83 prefix=- vendor_class=0' "$TMP/server.log" && grep -q 'rx REQUEST' "$TMP/server.log" &&
    ! grep -q 'vendor_class=1' "$TMP/server.log" &&
    ok "Solicit → Advertise → Request → Reply（DUID-LL、rapid-commit なし、reconfigure-accept あり、vendor-class なし、option-request は 23・82・83）" || ng "サーバーの記録" "$(cat "$TMP/server.log")"
wait_for 10 R ip link show "$ROUTER_TUN_IF" && R ip -6 addr show dev "$ROUTER_WAN_IF" | grep -q "$CE_ADDR/" &&
    ok "通常経路：CE アドレスとトンネルが設定される" || ng "通常経路" "$(R ip -6 addr show dev "$ROUTER_WAN_IF"; cat "$TMP/hook.log")"
wait_for 10 grep -q "プレフィックスを受け取ったので設定を更新: ipv4=$CE_IPV4 psid=$CE_PSID " "$TMP/mapex.log" && ok "mapex run が設定を入れる（XDP は載せたまま）" || ng "mapex run の設定" "$(cat "$TMP/mapex.log")"
ra_route() { R ip -6 route show default | grep -q "via $NGN_CE_LL.*proto ra"; }
wait_for 10 ra_route && ok "IPv6 の既定の経路は RA から入る" || ng "既定の経路" "$(R ip -6 route)"
# 最初の通信は WAN 側の MAC アドレスの学習まで通常経路を通る
wait_for 15 lan_ping; for _ in 1 2 3; do lan_ping >/dev/null 2>&1; done
before=$(xstat lan_nat)
expect_ok "lan -> inet の ping" lan_ping
[ "$(($(xstat lan_nat) - before))" -ge 1 ] && ok "XDP で転送している（lan_nat が増える）" || ng "XDP で転送していない" "$(M stats | awk '$2 > 0' | tr '\n' ' ')"
port=$(seen_port)
[ -n "$port" ] && [ "$(psid_of "$port")" = "$CE_PSID" ] && ok "外側ポート $port は PSID $CE_PSID のポート" || ng "外側ポート" "port=$port"
expect_ok "通常経路の通信（ルーター自身 -> inet の ping）" R ping -c 1 -W 2 "$INET_HOST_ADDR"
M prefix show --config "$NET_CONFIG" >"$TMP/show.txt" 2>&1
grep -q "^prefix=$CE_PREFIX（残り" "$TMP/show.txt" && grep -q "ipv4=$CE_IPV4 psid=$CE_PSID " "$TMP/show.txt" && ok "prefix show が状態と計算結果を表示する" || ng "prefix show" "$(cat "$TMP/show.txt")"
grep -q "^dns=${DNS_LIST//,/ }\$" "$NET_PREFIX_STATE" && grep -q "^dns=${DNS_LIST//,/ }（" "$TMP/show.txt" && ok "DHCPv6 で受け取った DNS サーバーを状態ファイルに記録する" || ng "DNS サーバーの記録" "$(grep -v '^prefix\|^expires' "$NET_PREFIX_STATE"; cat "$TMP/show.txt")"
other_ifaces >"$TMP/other.after"
if [ "${NET_LAN6:-0}" = 1 ]; then
    # [lan_ipv6] が有効のときは、フックが LAN の IF に /64 のアドレスを付ける。増えるのが、そのアドレスと
    # その /64 の経路だけであることを確認し、比較からは除く（dhcpcd 自身が LAN の IF を扱っていないことは、下で dhcpcd の記録で見る）
    lan6=$(python3 -c 'import ipaddress, sys
n = ipaddress.ip_network(sys.argv[1]); base = int(n.network_address) + (int(sys.argv[2]) << 64)
print(ipaddress.ip_address(base + 1), ipaddress.ip_address(base))' "$CE_PREFIX" "${NET_LAN6_SUBNET:-$LAN6_SUBNET_ID}")
    grep -qF " $ROUTER_LAN_IF inet6 ${lan6% *}/64 scope global" "$TMP/other.after" || echo "LAN の IF に ${lan6% *}/64 が無い" >>"$TMP/other.after"
    grep -vF -e " $ROUTER_LAN_IF inet6 ${lan6% *}/64 scope global" -e "${lan6#* }/64 proto kernel" "$TMP/other.after" >"$TMP/other.after.f"
    mv "$TMP/other.after.f" "$TMP/other.after"
fi
diff "$TMP/other.before" "$TMP/other.after" >"$TMP/other.diff" && ! grep -q "$ROUTER_MGMT_IF\|$ROUTER_LAN_IF" "$TMP/dhcpcd.log" &&
    ok "dhcpcd は WAN の IF だけを扱う（管理用・LAN の IF のアドレスと経路は変わらない。[lan_ipv6] が有効のときは、フックが付けた /64 だけが増える）" || ng "dhcpcd がほかの IF を扱った" "$(cat "$TMP/other.diff"; grep "$ROUTER_MGMT_IF\|$ROUTER_LAN_IF" "$TMP/dhcpcd.log")"

# mapex の ip rule が外から消された場合（systemd-networkd の再設定で起きる）：mapex run が入れ直す
R ip rule show >"$TMP/rules.before"
R ip rule del pref 1000; R ip rule del pref 32800
rules_back() { R ip rule show | diff -q "$TMP/rules.before" - >/dev/null; }
wait_for 20 rules_back && grep -q 'ip rule が消えていたので、2 件を入れ直した' "$TMP/mapex.log" &&
    ok "ip rule が消されると、mapex run が入れ直して警告を記録する" || ng "ip rule の入れ直し" "$(R ip rule show; tail -n 3 "$TMP/mapex.log")"
expect_ok "入れ直した後の通常経路の通信（ルーター自身 -> inet の ping）" R ping -c 1 -W 2 "$INET_HOST_ADDR"

# ------------------------------------------------------------------------
echo "[3] 更新（同じプレフィックス）"
# 通信中の TCP：1 秒ごとに 1 往復し、結果を記録する
ip netns exec "$NS_LAN" python3 -c 'import socket, sys, time
s = socket.create_connection((sys.argv[1], 7078), timeout=3)
n = 0
while True:
    try:
        s.sendall(b"x"); s.recv(64); n += 1; r = "ok %d" % n
    except OSError as e:
        r = "dead %d" % n
    open(sys.argv[2], "w").write(r + "\n")
    if r.startswith("dead"): break
    time.sleep(1)' "$INET_HOST_ADDR" "$TMP/hold.txt" >/dev/null 2>&1 &
HOLD_PID=$!
wait_for 5 grep -q '^ok' "$TMP/hold.txt"
renew0=$(log_count 'rx RENEW'); exp0=$(state_expires); map0=$(stat -c %Y.%i "$NET_STATE.map")
updates0=$(grep -c '設定を更新' "$TMP/mapex.log")
renewed() { [ "$(log_count 'rx RENEW')" -gt "$renew0" ] && [ "$(state_expires)" -gt "$exp0" ]; }
wait_for $((T1 + 8)) renewed && ok "Renew で状態ファイルの期限が延びる" || ng "期限が延びない" "renew=$(log_count 'rx RENEW') expires=$exp0 -> $(state_expires)"
sleep 1.5
[ "$(stat -c %Y.%i "$NET_STATE.map")" = "$map0" ] && [ "$(grep -c '設定を更新' "$TMP/mapex.log")" = "$updates0" ] &&
    ok "通常経路と XDP の設定は作り直さない" || ng "設定が作り直された" "$(cat "$TMP/mapex.log")"
n1=$(awk '{print $2}' "$TMP/hold.txt"); sleep 2.2
grep -q '^ok' "$TMP/hold.txt" && [ "$(awk '{print $2}' "$TMP/hold.txt")" -gt "$n1" ] && ok "通信中の TCP は続く（NAT 表は消えない）" || ng "TCP が切れた" "$(cat "$TMP/hold.txt")"

# ------------------------------------------------------------------------
echo "[3b] WAN のリンク断（mapex run の起動し直しで XDP を載せ直す場合に当たる）"
# dhcpcd は、リンクが落ちると NOCARRIER に続けて EXPIRE6 を通知する。期限の前なので、プレフィックスは保持する
hook0=$(wc -l <"$TMP/hook.log"); gone0=$(grep -c 'プレフィックスが無くなった' "$TMP/mapex.log"); upd0=$(grep -c '設定を更新' "$TMP/mapex.log")
hook_new() { tail -n +$((hook0 + 1)) "$TMP/hook.log"; }
# リンク断は、相手（NGN の側）の IF を down にして作る。down にすると NGN の側の経路（CE 宛てなど）も消えるので、
# 控えておいて、up の後に入れ直す（testbed だけの事情）
ngn_routes=$(ip netns exec "$NS_NGN" ip -6 route show dev "$NGN_CE_IF" | grep -v 'proto kernel\|^fe80\|^ff00' | sed 's/ pref [a-z]*//; s/ linkdown//')
ip netns exec "$NS_NGN" ip link set "$NGN_CE_IF" down
wait_for 5 eval 'hook_new | grep -q "^EXPIRE6 "'; sleep 2
hook_new | grep -q '^NOCARRIER ' && hook_new | grep -q '^EXPIRE6 ' && hook_new | grep -q 'プレフィックスを保持する' &&
    ok "リンク断で dhcpcd が EXPIRE6 を通知しても、期限の前なら、フックはプレフィックスを消さない" || ng "リンク断のときのフック" "$(hook_new)"
state_is "$CE_PREFIX" && R ip link show "$ROUTER_TUN_IF" >/dev/null 2>&1 && [ "$(grep -c 'プレフィックスが無くなった' "$TMP/mapex.log")" = "$gone0" ] &&
    ok "リンク断のあいだ、状態ファイル・トンネル・mapex run の設定は残る" || ng "リンク断のあいだの状態" "$(cat "$NET_PREFIX_STATE" 2>&1; tail -n 3 "$TMP/mapex.log")"
ip netns exec "$NS_NGN" ip link set "$NGN_CE_IF" up
while read -r r; do [ -n "$r" ] && ip netns exec "$NS_NGN" ip -6 route replace $r dev "$NGN_CE_IF"; done <<<"$ngn_routes"
wait_for 20 eval 'hook_new | grep -q "^\(REBIND6\|REBOOT6\|BOUND6\|RENEW6\) "'
state_is "$CE_PREFIX" && [ "$(grep -c 'プレフィックスが無くなった' "$TMP/mapex.log")" = "$gone0" ] && [ "$(grep -c '設定を更新' "$TMP/mapex.log")" = "$upd0" ] &&
    ok "リンクが戻ると dhcpcd が取得し直し、同じプレフィックスのまま続く（mapex run は設定を作り直さない）" || ng "リンクが戻った後" "$(hook_new | grep -v ROUTERADVERT; tail -n 3 "$TMP/mapex.log"; tail -n 5 "$TMP/server.log")"
wait_for 15 lan_ping; before=$(xstat lan_nat)
lan_ping >/dev/null 2>&1 && [ "$(($(xstat lan_nat) - before))" -ge 1 ] && ok "リンクが戻った後、lan -> inet の ping が XDP で通る" || ng "リンクが戻った後の通信" "$(M stats | awk '$2 > 0' | tr '\n' ' ')"

# ------------------------------------------------------------------------
echo "[4] プレフィックスの変更"
printf 'prefix=%s\nno_vendor_class=1\ndns=%s\n' "$NEW_PREFIX" "$DNS_LIST" >"$TMP/ctl"
wait_for $((T1 + 10)) state_is "$NEW_PREFIX" && ok "状態ファイルが新しいプレフィックスになる" || ng "状態ファイル" "$(cat "$NET_PREFIX_STATE" 2>&1; tail -n 5 "$TMP/server.log")"
wait_for 10 grep -q "プレフィックスが変わったので設定を更新: ipv4=$NEW_IPV4 psid=$NEW_PSID " "$TMP/mapex.log" &&
    ok "mapex run が MAP の計算をやり直す（psid=$NEW_PSID）" || ng "mapex run の更新" "$(cat "$TMP/mapex.log")"
xdp_on "$ROUTER_LAN_IF" && xdp_on "$ROUTER_WAN_IF" && kill -0 "$MAPEX_PID" 2>/dev/null && ok "XDP は載ったまま" || ng "XDP が外れた"
addrs=$(R ip -6 addr show dev "$ROUTER_WAN_IF")
echo "$addrs" | grep -q "$NEW_ADDR/" && ! echo "$addrs" | grep -q "$CE_ADDR/" && R ip -d link show "$ROUTER_TUN_IF" | grep -q "local $NEW_ADDR" &&
    ok "通常経路：CE アドレスとトンネルが新しい値になる" || ng "通常経路" "$addrs"
wait_for 8 grep -q '^dead' "$TMP/hold.txt" && ok "変更前の TCP は続かない（NAT 表を消した）" || ng "変更前の TCP が続いている" "$(cat "$TMP/hold.txt")"
HOLD_PID=
wait_for 15 lan_ping; for _ in 1 2 3; do lan_ping >/dev/null 2>&1; done
before=$(xstat lan_nat)
expect_ok "lan -> inet の ping" lan_ping
[ "$(($(xstat lan_nat) - before))" -ge 1 ] && ok "XDP で転送している" || ng "XDP で転送していない" "$(M stats | awk '$2 > 0' | tr '\n' ' ')"
port=$(seen_port)
[ -n "$port" ] && [ "$(psid_of "$port")" = "$NEW_PSID" ] && ok "外側ポート $port は PSID $NEW_PSID のポート" || ng "外側ポート" "port=$port"
expect_ok "通常経路の通信（ルーター自身 -> inet の ping）" R ping -c 1 -W 2 "$INET_HOST_ADDR"

# ------------------------------------------------------------------------
echo "[5] サーバーが応答しない → 期限切れ → 再取得"
echo "silent=1" >>"$TMP/ctl"
gone() { ! R ip link show "$ROUTER_TUN_IF" >/dev/null 2>&1 && grep -q 'プレフィックスが無くなった' "$TMP/mapex.log"; }
wait_for $((VALID + 10)) gone && ok "期限切れでトンネルを外し、XDP の転送を止める" || ng "期限切れの処理" "$(tail -n 5 "$TMP/mapex.log"; tail -n 5 "$TMP/hook.log")"
[ -z "$(M prefix show --config "$NET_CONFIG" | grep '残り')" ] && ok "有効なプレフィックスは無い" || ng "プレフィックスが残っている" "$(cat "$NET_PREFIX_STATE")"
expect_fail "lan -> inet の ping は通らない" lan_ping
xdp_on "$ROUTER_LAN_IF" && xdp_on "$ROUTER_WAN_IF" && ok "XDP は載ったまま" || ng "XDP が外れた"
sed -i '/^silent/d' "$TMP/ctl"
wait_for 90 state_is "$NEW_PREFIX" && wait_for 20 lan_ping && ok "応答が戻ると再び取得し、通信できる" || ng "再取得できない" "$(tail -n 8 "$TMP/dhcpcd.log")"

# ------------------------------------------------------------------------
echo "[6] dhcpcd が止まったまま期限が切れる"
updates0=$(grep -c 'プレフィックスが無くなった' "$TMP/mapex.log")
stop "$DHCPCD_PID"; DHCPCD_PID=
sleep 1
# dhcpcd の停止ではプレフィックスを消さない（期限までは使い続ける）
state_is "$NEW_PREFIX" && R ip link show "$ROUTER_TUN_IF" >/dev/null 2>&1 && ok "dhcpcd が止まっても、期限まではプレフィックスを使い続ける" || ng "dhcpcd の停止でプレフィックスが消えた" "$(tail -n 5 "$TMP/hook.log")"
# dhcpcd は終了時に自分が入れた既定の経路を消す。期限までの通信の確認のために入れ直す
R ip -6 route replace default via "$NGN_CE_LL" dev "$ROUTER_WAN_IF"
expect_ok "lan -> inet の ping" lan_ping
gone6() { ! R ip link show "$ROUTER_TUN_IF" >/dev/null 2>&1 && [ "$(grep -c 'プレフィックスが無くなった' "$TMP/mapex.log")" -gt "$updates0" ]; }
wait_for $((VALID + 10)) gone6 && ok "期限が切れると、mapex run が転送を止めてトンネルを外す" || ng "期限切れの処理" "$(tail -n 5 "$TMP/mapex.log")"
expect_fail "lan -> inet の ping は通らない" lan_ping
kill -0 "$MAPEX_PID" 2>/dev/null && ok "mapex run は動き続けている" || ng "mapex run が終了した" "$(tail -n 5 "$TMP/mapex.log")"

# ------------------------------------------------------------------------
echo "[7] BR から見た送信元"
bad=$(($(br_counter bad_src) - bad_before))
[ "$bad" = 0 ] && ok "切り替えのあいだも、ポートセット外・NAT されていない送信元のパケットは BR に届いていない" || ng "BR の上り検査" "bad_src +$bad"

echo
echo "結果: PASS $PASS / FAIL $FAIL"
testbed_finish "$PASS" "$FAIL" 47
