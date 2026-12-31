#!/usr/bin/env bash
# systemd の unit（crates/mapex/systemd/）の起動・停止の順序と、異常終了時の動作の確認。
#
# 前提：MAPEX_NET=1 testbed/up.sh で作った testbed（物理ポートの構成とも組み合わせられる）。dhcpcd が要る。
# systemd は使わない（ホストには何も導入しない）。unit のファイルから ExecStart・ExecStop のコマンドを取り出し、
# パスを testbed のものに置き換えて、unit の依存の順序（net → run → dhcpcd、停止は逆順）で router の名前空間の中で実行する。
# systemd 自身の動作（Restart=、StartLimit、RuntimeDirectory、起動時の順序の解決）は、この確認の対象外。
# 確認すること：
#   [1] unit の依存の指定
#   [2] 起動：net up → mapex run（起動の完了の通知）→ dhcpcd。プレフィックスを取得して XDP で通信できる
#   [3] mapex run の異常終了（SIGKILL）：XDP が外れ、通常経路で通信が続く。起動し直すと、状態ファイルの
#       プレフィックスですぐに設定が入る
#   [4] dhcpcd の異常終了（SIGKILL）：プレフィックスは残り、通信が続く。起動し直すと更新が続く
#   [5] 停止：dhcpcd → mapex run → net down で、起動の前の状態に戻る
# 終了時は、up.sh の直後と同じ状態（固定のプレフィックスで net up fallback）に戻す。
set -uo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib/common.sh"
require_linux_root
testbed_begin use
net_mode || die "MAPEX_NET=1 testbed/up.sh で作った testbed で実行してください"
[ -x "$MAPEX_BIN" ] || die "mapex のバイナリがありません: $MAPEX_BIN"
command -v dhcpcd >/dev/null || die "dhcpcd がありません"
dhcpcd_running && die "dhcpcd が既に動いています（この確認は、ほかの dhcpcd が無い状態で行う）"
UNITS="$TESTBED_DIR/../crates/mapex/systemd"
eval "$(mapcalc "$CE_PREFIX" CE_)"
kernel_first=$(mapcalc_ports "$CE_PREFIX" | sort -n | tail -n 16 | head -1)
kernel_last=$(mapcalc_ports "$CE_PREFIX" | sort -n | tail -n 1)
T1=5; T2=8; VALID=40

PASS=0; FAIL=0
ok() { PASS=$((PASS + 1)); echo "  PASS $1"; }
ng() { FAIL=$((FAIL + 1)); echo "  FAIL $1"; [ -n "${2:-}" ] && echo "$2" | sed 's/^/       /'; }
info() { echo "       $1"; }
R() { nsx "$NS_ROUTER" "$@"; }
M() { R "$MAPEX_BIN" "$@"; }
TMP=$(mktemp -d /tmp/mapex-svc-check.XXXX)
SERVER_PID=; DHCPCD_PID=; MAPEX_PID=; ECHO_PID=; NOTIFY_PID=; HOLD_PID=; DUMMY_PIDS=()
MADE_RUN_DIR=0
stop() { [ -n "$1" ] && kill "$1" 2>/dev/null && wait "$1" 2>/dev/null; }
cleanup() {
    stop "$HOLD_PID"; stop "$ECHO_PID"; stop "$NOTIFY_PID"; stop "$DHCPCD_PID"; stop "$SERVER_PID"; stop "$MAPEX_PID"
    for pid in "${DUMMY_PIDS[@]}"; do stop "$pid"; done
    is_phys "$NS_ROUTER" "$ROUTER_LAN_IF" || nsx "$NS_LAN" ethtool -K "$LAN_HOST_IF" tx on >/dev/null 2>&1
    nsx "$NS_INET" ethtool -K "$INET_HOST_IF" tx on >/dev/null 2>&1
    net_down >/dev/null 2>&1
    rm -f "$NET_PREFIX_STATE"
    R ip -6 route replace default via "$NGN_CE_LL" dev "$ROUTER_WAN_IF"
    NET_PD=0 net_up fallback >/dev/null 2>&1 || echo "警告: net up fallback に失敗しました" >&2
    [ "$MADE_RUN_DIR" = 1 ] && rmdir /run/dhcpcd 2>/dev/null
    if [ "$FAIL" -gt 0 ]; then
        for f in mapex.log dhcpcd.log server.log hook.log; do
            echo "-- $f"; grep -v 'ROUTERADVERT\|Router Advertisement' "$TMP/$f" 2>/dev/null | tail -n 30
        done
    fi
    rm -rf "$TMP"
    testbed_exit_guard
}
trap cleanup EXIT

# unit のファイルのパスを、testbed のものに置き換える
rewrite() {
    sed -e "s|/usr/local/bin/mapex|$MAPEX_BIN|g" -e "s|/etc/mapex/mapex.toml|$NET_CONFIG|g" \
        -e "s|/run/mapex/net.state|$NET_STATE|g" -e "s|/etc/mapex/dhcpcd.conf|$TMP/dhcpcd.conf|g" \
        -e "s|/etc/mapex/dhcpcd-hook|$TMP/hook|g" -e "s|%[iI]|$ROUTER_WAN_IF|g" -e "s|@WAN@|$ROUTER_WAN_IF|g"
}
# unit_cmd <unit のファイル> <ExecStart|ExecStop> … 置き換えたコマンド
unit_cmd() { sed -n "s/^$2=//p" "$UNITS/$1" | rewrite; }
unit_has() { grep -qx "$2" "$UNITS/$1"; }
xstat() { M stats 2>/dev/null | awk -v k="$1" '$1 == k {print $2}'; }
xdp_on() { R ip link show "$1" | grep -q 'prog/xdp'; }
xdp_both() { xdp_on "$ROUTER_LAN_IF" && xdp_on "$ROUTER_WAN_IF"; }
xdp_none() { ! xdp_on "$ROUTER_LAN_IF" && ! xdp_on "$ROUTER_WAN_IF"; }
wait_for() { local n=$(($1 * 5)) i; shift; for ((i = 0; i < n; i++)); do "$@" >/dev/null 2>&1 && return 0; sleep 0.2; done; return 1; }
state_prefix() { sed -n 's/^prefix=//p' "$NET_PREFIX_STATE" 2>/dev/null; }
state_expires() { sed -n 's/^expires=//p' "$NET_PREFIX_STATE" 2>/dev/null; }
state_is() { [ "$(state_prefix)" = "$1" ]; }
lan_ping() { nsx "$NS_LAN" ping -c 1 -W 1 "$INET_HOST_ADDR"; }
expect_ok() { local d=$1; shift; if "$@" >/dev/null 2>&1; then ok "$d"; else ng "$d"; fi; }
seen_port() {
    nsx "$NS_LAN" python3 -c 'import socket, sys
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.settimeout(2)
s.sendto(b"x", (sys.argv[1], 7077)); print(s.recv(64).decode())' "$INET_HOST_ADDR" 2>/dev/null
}
carrier() { R cat "/sys/class/net/$1/carrier_changes" 2>/dev/null; }
# 物理ポートでは、XDP を載せる・外すとリンクが数秒落ちる
wait_links() {
    wait_for 20 nsx "$NS_ROUTER" ping -6 -c 1 -W 1 "$NGN_CE_LL%$ROUTER_WAN_IF"
    wait_for 20 nsx "$NS_LAN" ping -c 1 -W 1 "$ROUTER_LAN_ADDR"
}
snapshot() {
    {
        echo "== addr"; R ip -o addr | awk '{$1 = ""; print}' | sed 's/ valid_lft.*//' | sort
        echo "== link"; R ip -o link | awk '{print $2, $3}' | sort
        echo "== route"; R ip route show table all | sort
        echo "== route6"; R ip -6 route show table all | sed 's/ expires [0-9]*sec//' | sort
        echo "== rule"; R ip rule; R ip -6 rule
        echo "== nft"; R nft list ruleset | sed 's/packets [0-9]* bytes [0-9]*/packets N bytes N/'
        echo "== sysctl"; R sysctl net.ipv4.ip_forward net.ipv6.conf.all.forwarding
        echo "== rss"; R ethtool -n "$ROUTER_LAN_IF" rx-flow-hash udp4 2>&1
    } >"$1"
}

# ---- 準備（pd-check.sh と同じ） ------------------------------------------
net_down >/dev/null 2>&1
rm -f "$NET_PREFIX_STATE"
R ip -6 route del default 2>/dev/null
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
# 実回線のサーバーと同じく、vendor-class 付きの Solicit には応答させない
printf 'prefix=%s\nno_vendor_class=1\n' "$CE_PREFIX" >"$TMP/ctl"
ip netns exec "$NS_NGN" python3 "$TESTBED_DIR/tools/dhcp6pd.py" "$NGN_CE_IF" "$TMP/ctl" "$TMP/server.log" \
    --t1 "$T1" --t2 "$T2" --valid "$VALID" >"$TMP/server.out" 2>&1 &
SERVER_PID=$!
export NET_PD=1
net_write_config xdp
# dhcpcd の設定とフックは、unit と一緒に置いてあるファイルから作る
rewrite <"$UNITS/dhcpcd.conf.in" >"$TMP/dhcpcd.conf"
{ rewrite <"$UNITS/dhcpcd-hook" | sed 's|^exec ||'; } >"$TMP/hook.body"
{ echo '#!/bin/sh'; echo "echo \"\$reason\" >>\"$TMP/hook.log\""; grep -v '^#' "$TMP/hook.body" | sed "s|\$| >>\"$TMP/hook.log\" 2>\&1|"; } >"$TMP/hook"
chmod 700 "$TMP/hook"
[ -d /run/dhcpcd ] || { mkdir /run/dhcpcd && MADE_RUN_DIR=1; }
cat >"$TMP/wrap" <<'WRAP'
#!/bin/sh
mkdir -p /var/lib/dhcpcd
mount -t tmpfs tmpfs /var/lib/dhcpcd && mount -t tmpfs tmpfs /run/dhcpcd || exit 1
exec "$@"
WRAP
chmod 700 "$TMP/wrap"
# 起動の完了の通知（systemd の Type=notify）を受け取るソケット
python3 -c 'import socket, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM); s.bind(sys.argv[1])
while True: open(sys.argv[2], "a").write(s.recv(256).decode() + "\n")' "$TMP/notify.sock" "$TMP/notify.log" &
NOTIFY_PID=$!
wait_for 5 test -S "$TMP/notify.sock"
start_run() {
    # shellcheck disable=SC2046
    NOTIFY_SOCKET="$TMP/notify.sock" ip netns exec "$NS_ROUTER" $(unit_cmd mapex-run.service ExecStart) >>"$TMP/mapex.log" 2>&1 &
    MAPEX_PID=$!
}
start_dhcpcd() {
    # shellcheck disable=SC2046
    ip netns exec "$NS_ROUTER" "$TMP/wrap" $(unit_cmd 'mapex-dhcpcd@.service' ExecStart) >>"$TMP/dhcpcd.log" 2>&1 &
    DHCPCD_PID=$!
}
# リンクローカルアドレスの重複検出が終わってから、起動の前の状態を記録する
sleep 2.5
snapshot "$TMP/s0"

# ------------------------------------------------------------------------
echo "[1] unit の依存の指定"
unit_has mapex-run.service 'Requires=mapex-net.service' && unit_has mapex-run.service 'After=mapex-net.service' && unit_has mapex-run.service 'PartOf=mapex-net.service' &&
    ok "mapex-run は mapex-net の後に起動し、mapex-net の停止・再起動に合わせて止まる" || ng "mapex-run の依存"
unit_has 'mapex-dhcpcd@.service' 'Requires=mapex-net.service' && unit_has 'mapex-dhcpcd@.service' 'After=mapex-net.service' && unit_has 'mapex-dhcpcd@.service' 'After=mapex-run.service' &&
    ok "mapex-dhcpcd@ は mapex-net と mapex-run の後に起動する" || ng "mapex-dhcpcd@ の依存"
unit_cmd 'mapex-dhcpcd@.service' ExecStart | grep -q " $ROUTER_WAN_IF\$" && grep -qx "allowinterfaces $ROUTER_WAN_IF" "$TMP/dhcpcd.conf" &&
    ok "dhcpcd は、引数と設定の両方で WAN の IF だけを対象にする" || ng "dhcpcd の対象の IF" "$(unit_cmd 'mapex-dhcpcd@.service' ExecStart)"
for u in mapex-dnsmasq.service mapex-snmpd.service; do
    unit_has "$u" 'Requires=mapex-net.service' && unit_has "$u" 'After=mapex-net.service' && unit_has "$u" 'PartOf=mapex-net.service' || ng "$u の依存（mapex-net）"
done
unit_has mapex-dnsmasq.service 'After=mapex-run.service' && ! unit_has mapex-dnsmasq.service 'Requires=mapex-run.service' && ! grep -q 'mapex-dhcpcd' "$UNITS/mapex-dnsmasq.service" &&
    ok "mapex-dnsmasq・mapex-snmpd は mapex-net の後。mapex-dnsmasq は mapex-run の後に起動する（順序だけ。mapex-run・mapex-dhcpcd@ が無くても起動する）" || ng "mapex-dnsmasq の依存"
if command -v systemd-analyze >/dev/null; then
    info "systemd-analyze verify（参考。導入先のパスに実行ファイルが無いという指摘は除く）: $(systemd-analyze verify "$UNITS"/mapex-net.service "$UNITS"/mapex-run.service "$UNITS/mapex-dhcpcd@$ROUTER_WAN_IF.service" 2>&1 | grep -v 'is not executable\|No such file' | tr '\n' ' ' | cut -c1-300)"
fi

# ------------------------------------------------------------------------
echo "[2] 起動（net → run → dhcpcd）"
# shellcheck disable=SC2046
out=$(R $(unit_cmd mapex-net.service ExecStart) 2>&1) && ok "mapex-net の ExecStart（プレフィックスによらない設定）" || ng "mapex-net の ExecStart" "$out"
c0=$(carrier "$ROUTER_WAN_IF")
start_run
wait_for 30 grep -q 'READY=1' "$TMP/notify.log" && xdp_both && ok "mapex-run の ExecStart：XDP を載せ終えてから、起動の完了を通知する" || ng "mapex-run の起動" "$(cat "$TMP/mapex.log" "$TMP/notify.log" 2>&1)"
wait_links
info "起動での WAN の IF のリンクの変化（carrier_changes）: +$(($(carrier "$ROUTER_WAN_IF") - c0))"
start_dhcpcd
wait_for 30 state_is "$CE_PREFIX" && wait_for 10 R ip link show "$ROUTER_TUN_IF" && ok "mapex-dhcpcd@ の ExecStart：プレフィックスを取得し、フックが通常経路を設定する" || ng "プレフィックスの取得" "$(cat "$TMP/hook"; grep -v ROUTERADVERT "$TMP/hook.log" 2>&1 | tail -n 8)"
# mapex run は、片付けの周期（既定 1 秒）ごとに状態ファイルを読む
wait_for 10 grep -q "プレフィックスを受け取ったので設定を更新" "$TMP/mapex.log"
wait_for 15 lan_ping; for _ in 1 2 3; do lan_ping >/dev/null 2>&1; done
before=$(xstat lan_nat)
lan_ping >/dev/null 2>&1 && [ "$(($(xstat lan_nat) - before))" -ge 1 ] && ok "lan -> inet の ping（XDP で転送）" || ng "XDP で転送していない" "$(M stats | awk '$2 > 0' | tr '\n' ' ')"

# ------------------------------------------------------------------------
echo "[3] mapex run の異常終了（SIGKILL）と起動し直し"
c0=$(carrier "$ROUTER_WAN_IF")
kill -9 "$MAPEX_PID"; wait "$MAPEX_PID" 2>/dev/null; MAPEX_PID=
wait_for 10 xdp_none && ok "異常終了で XDP が外れる（LAN・WAN とも）" || ng "XDP が残っている" "$(R ip link show "$ROUTER_LAN_IF"; R ip link show "$ROUTER_WAN_IF")"
wait_links
wait_for 15 lan_ping && ok "通常経路で通信が続く（lan -> inet の ping）" || ng "通常経路で通信できない"
port=$(seen_port)
[ -n "$port" ] && [ "$port" -ge "$kernel_first" ] && [ "$port" -le "$kernel_last" ] && ok "外側ポート $port は、通常経路に残したポート（$kernel_first-$kernel_last）" || ng "外側ポート" "port=$port"
state_is "$CE_PREFIX" && R ip link show "$ROUTER_TUN_IF" >/dev/null 2>&1 && ok "プレフィックスと通常経路の設定は残る" || ng "設定が消えた"
# 通常経路で始めた TCP が、XDP を載せ直した後も続くか（参考）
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
: >"$TMP/notify.log"; : >"$TMP/mapex.log"
start_run
wait_for 30 grep -q 'READY=1' "$TMP/notify.log" && xdp_both && grep -q "^設定: ipv4=$CE_IPV4 psid=$CE_PSID " "$TMP/mapex.log" &&
    ok "起動し直すと、状態ファイルのプレフィックスですぐに設定が入る" || ng "起動し直し" "$(cat "$TMP/mapex.log")"
wait_links
wait_for 15 lan_ping; for _ in 1 2 3; do lan_ping >/dev/null 2>&1; done
before=$(xstat lan_nat)
lan_ping >/dev/null 2>&1 && [ "$(($(xstat lan_nat) - before))" -ge 1 ] && ok "lan -> inet の ping（XDP で転送）" || ng "XDP で転送していない" "$(M stats | awk '$2 > 0' | tr '\n' ' ')"
info "異常終了 → 起動し直しでの WAN の IF のリンクの変化（carrier_changes）: +$(($(carrier "$ROUTER_WAN_IF") - c0))"
h0=$(cat "$TMP/hold.txt" 2>/dev/null); sleep 5
info "通常経路で始めた TCP の、XDP を載せ直した後の状態（参考。1 秒ごとに 1 往復、5 秒の前後）: $h0 → $(cat "$TMP/hold.txt" 2>/dev/null)"
stop "$HOLD_PID"; HOLD_PID=

# ------------------------------------------------------------------------
echo "[4] dhcpcd の異常終了（SIGKILL）と起動し直し"
updates0=$(grep -c '設定を更新\|無くなった' "$TMP/mapex.log")
kill -9 "$DHCPCD_PID"; wait "$DHCPCD_PID" 2>/dev/null; DHCPCD_PID=
# 特権を分けた dhcpcd のプロセスが残っていれば止める（この名前空間の中のものだけ）
for pid in $(ip netns pids "$NS_ROUTER"); do [ "$(cat "/proc/$pid/comm" 2>/dev/null)" = dhcpcd ] && kill -9 "$pid" 2>/dev/null; done
sleep 1
state_is "$CE_PREFIX" && lan_ping >/dev/null 2>&1 && ok "プレフィックスは残り、通信が続く" || ng "dhcpcd の異常終了で通信が止まった" "$(cat "$NET_PREFIX_STATE" 2>&1)"
exp0=$(state_expires); rx0=$(grep -c '^rx ' "$TMP/server.log")
start_dhcpcd
renewed() { [ "$(grep -c '^rx ' "$TMP/server.log")" -gt "$rx0" ] && [ "$(state_expires)" -gt "$exp0" ]; }
wait_for 30 renewed && ok "起動し直すと、同じプレフィックスを取得し直し、期限が延びる" || ng "取得し直せない" "$(tail -n 5 "$TMP/server.log"; grep -v ROUTERADVERT "$TMP/hook.log" | tail -n 5)"
sleep 1.5
state_is "$CE_PREFIX" && [ "$(grep -c '設定を更新\|無くなった' "$TMP/mapex.log")" = "$updates0" ] && lan_ping >/dev/null 2>&1 &&
    ok "mapex run の設定は変わらず、通信が続く" || ng "設定が作り直された" "$(cat "$TMP/mapex.log")"

# ------------------------------------------------------------------------
echo "[5] 停止（dhcpcd → run → net）"
stop "$DHCPCD_PID"; DHCPCD_PID=
state_is "$CE_PREFIX" && ok "dhcpcd の停止では、プレフィックスを消さない" || ng "dhcpcd の停止でプレフィックスが消えた"
stop "$MAPEX_PID"; MAPEX_PID=
wait_for 10 xdp_none && ok "mapex run の停止で XDP が外れる" || ng "XDP が残っている"
wait_links
# shellcheck disable=SC2046
out=$(R $(unit_cmd mapex-net.service ExecStop) 2>&1) && [ ! -e "$NET_STATE" ] && [ ! -e "$NET_STATE.map" ] && ok "mapex-net の ExecStop" || ng "mapex-net の ExecStop" "$out"
# 近隣探索の状態や、消える途中のアドレスが落ち着くのを待つ
sleep 2
snapshot "$TMP/s1"
diff "$TMP/s0" "$TMP/s1" >"$TMP/s.diff" && ok "起動の前の状態に戻る（アドレス・経路・ip rule・nftables・sysctl・RSS）" || ng "起動の前と違う" "$(cat "$TMP/s.diff")"

echo
echo "結果: PASS $PASS / FAIL $FAIL"
testbed_finish "$PASS" "$FAIL" 21
