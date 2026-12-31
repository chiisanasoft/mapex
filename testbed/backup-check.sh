#!/usr/bin/env bash
# 予備の回線への切り替え（設定の [backup]）の確認。
#
# 前提：MAPEX_NET=1 testbed/up.sh で作った testbed。dhcpcd・dnsmasq が要る。
# 構成：このスクリプトが、名前空間 mx-bk（予備の回線のルーターに当たる。DHCP サーバーと masquerade）と、
#       router との間の veth（router 側は bk0）、mx-inet との間の veth を作る。
#
#   [mx-lan] ── lan0 [mx-router] wan0 ── [mx-ngn] ── [mx-br] ── [mx-inet] 203.0.113.10
#                         bk0 ── 192.168.100.1 [mx-bk] 10.200.0.1 ──────────┘
#
#   主回線の断は、mx-ngn（IPv6 網）で転送を破棄して作る。相手（mx-inet）から見た送信元が、
#   主回線では共有 IPv4 アドレス、予備の回線では mx-bk のアドレス（10.200.0.1）になることで、経路を見分ける。
#
# 確認すること：
#   [1] 既定の設定（[backup] なし）には、予備の回線の規則・経路が無い
#   [2] net up の内容、DHCP での取得（フック → 状態ファイル → 予備の回線の経路表）
#   [3] 主回線が使えるあいだは切り替わらない（XDP で転送）
#   [4] 主回線の断で予備の回線へ切り替わる（通常経路で転送。XDP は載ったまま。通常経路の通信も続く）
#   [5] 予備の回線の IF からの通信の制限
#   [6] 切り替わった状態で mapex run を起動し直しても、予備の回線のまま
#   [7] 主回線の復旧で切り戻す
#   [8] 予備の回線が既定の経路を受け取っていないときは、切り替えない
#   [9] net down で、net up の前の状態に戻る
# 終了時は、up.sh の直後と同じ状態（net up fallback）に戻し、mx-bk を消す。
set -uo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib/common.sh"
require_linux_root
testbed_begin use
net_mode || die "MAPEX_NET=1 testbed/up.sh で作った testbed で実行してください"
[ -x "$MAPEX_BIN" ] || die "mapex のバイナリがありません: $MAPEX_BIN"
command -v dhcpcd >/dev/null || die "dhcpcd がありません"
command -v dnsmasq >/dev/null || die "dnsmasq がありません"
dhcpcd_running && die "dhcpcd が既に動いています（この確認は、ほかの dhcpcd が無い状態で行う）"
ns_exists "$NS_BK" && die "名前空間 $NS_BK が既にあります（前回の確認の残り。testbed/down.sh で消してください）"
eval "$(mapcalc "$CE_PREFIX" CE_)"

PASS=0; FAIL=0
ok() { PASS=$((PASS + 1)); echo "  PASS $1"; }
ng() { FAIL=$((FAIL + 1)); echo "  FAIL $1"; [ -n "${2:-}" ] && echo "$2" | sed 's/^/       /'; }
R() { nsx "$NS_ROUTER" "$@"; }
L() { nsx "$NS_LAN" "$@"; }
B() { nsx "$NS_BK" "$@"; }
M() { nsx "$NS_ROUTER" "$MAPEX_BIN" "$@"; }
TMP=$(mktemp -d /tmp/mapex-backup-check.XXXX)
PIDS=(); RUN_PID=; DHCPCD_PID=; MADE_RUN_DIR=0
LAN_PHYS=0; WAN_PHYS=0
is_phys "$NS_ROUTER" "$ROUTER_LAN_IF" && LAN_PHYS=1
is_phys "$NS_ROUTER" "$ROUTER_WAN_IF" && WAN_PHYS=1
BK_NET=${BK_GW_ADDR%.*}.0/$BK_PLEN
export NET_DNS_DIR=$TMP/dnsmasq

stop() { [ -n "$1" ] && kill "$1" 2>/dev/null && wait "$1" 2>/dev/null; }
stop_run() { stop "$RUN_PID"; RUN_PID=; }
stop_dhcpcd() { stop "$DHCPCD_PID"; DHCPCD_PID=; }
cleanup() {
    stop_dhcpcd
    stop_run
    kill "${PIDS[@]}" 2>/dev/null
    wait "${PIDS[@]}" 2>/dev/null
    nsx "$NS_NGN" nft delete table inet mapex_blk 2>/dev/null
    [ "$LAN_PHYS" = 1 ] || L ethtool -K "$LAN_HOST_IF" tx on >/dev/null 2>&1
    nsx "$NS_INET" ethtool -K "$INET_HOST_IF" tx on >/dev/null 2>&1
    net_down >/dev/null 2>&1
    rm -f "$NET_BACKUP_STATE"
    # mx-bk を消すと、router 側と mx-inet 側の veth も消える
    ip netns pids "$NS_BK" 2>/dev/null | xargs -r kill 2>/dev/null
    ip netns del "$NS_BK" 2>/dev/null
    NET_BACKUP=0 NET_DNS_DIR='' net_up fallback >/dev/null 2>&1 || echo "警告: net up fallback に失敗しました" >&2
    [ "$MADE_RUN_DIR" = 1 ] && rmdir /run/dhcpcd 2>/dev/null
    if [ "$FAIL" -gt 0 ]; then
        for f in mapex.log dhcpcd.log hook.log; do echo "-- $f"; tail -n 30 "$TMP/$f" 2>/dev/null; done
    fi
    rm -rf "$TMP"
    testbed_exit_guard
}
trap cleanup EXIT
wait_for() { local n=$(($1 * 5)) i; shift; for ((i = 0; i < n; i++)); do "$@" >/dev/null 2>&1 && return 0; sleep 0.2; done; return 1; }
expect_ok() { local d=$1; shift; if "$@" >"$TMP/cmd.log" 2>&1; then ok "$d"; else ng "$d" "$(tail -3 "$TMP/cmd.log")"; fi; }
expect_fail() { local d=$1; shift; if "$@" >/dev/null 2>&1; then ng "$d（通ってしまった）"; else ok "$d"; fi; }
fw_counter() { R nft list counter inet mapex_fw "$1" 2>/dev/null | awk '/packets/ {print $2}'; }
xstat() { M stats 2>/dev/null | awk -v k="$1" '$1 == k {print $2}'; }
snapshot() {
    {
        echo "== addr"; R ip -o addr | awk '{$1 = ""; print}' | sed 's/ valid_lft.*//' | sort
        echo "== link"; R ip -o link | awk '{print $2, $3}' | sort
        echo "== route"; R ip route show table all | sort
        echo "== route6"; R ip -6 route show table all | sed 's/ expires [0-9]*sec//' | sort
        echo "== rule"; R ip rule; R ip -6 rule
        echo "== nft"; R nft list ruleset | sed 's/packets [0-9]* bytes [0-9]*/packets N bytes N/'
        echo "== sysctl"; R sysctl net.ipv4.ip_forward net.ipv6.conf.all.forwarding "net.ipv6.conf.$ROUTER_BK_IF.disable_ipv6"
    } >"$1"
}
tcp() { # <ns> <宛先> <ポート>
    nsx "$1" python3 -c 'import socket, sys
socket.create_connection((sys.argv[1], int(sys.argv[2])), timeout=2).close()' "$2" "$3" 2>/dev/null
}
# seen … LAN の端末から UDP を送り、相手から見た送信元のアドレスを出す
seen() {
    L python3 -c 'import socket, sys
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.settimeout(2)
s.sendto(b"x", (sys.argv[1], 7077)); print(s.recvfrom(64)[0].decode().rsplit(":", 1)[0])' "$INET_HOST_ADDR" 2>/dev/null
}
seen_is() { [ "$(seen)" = "$1" ]; }
serve() { # <ns> <アドレス> <tcp|udp> <ポート>
    ip netns exec "$1" python3 -c 'import socket, sys
a, kind, port = sys.argv[1], sys.argv[2], int(sys.argv[3])
if kind == "udp":
    u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); u.bind((a, port))
    while True:
        d, p = u.recvfrom(64); u.sendto(f"{p[0]}:{p[1]}".encode(), p)
t = socket.socket(); t.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); t.bind((a, port)); t.listen(16)
while True: t.accept()[0].close()' "$2" "$3" "$4" >/dev/null 2>&1 &
    PIDS+=($!)
}
xdp_on() { R ip -o link show "$1" | grep -q ' xdp'; }
line_is() { M backup show --config "$NET_CONFIG" --net-state "$NET_STATE" 2>/dev/null | grep -qx "line=$1"; }
start_run() {
    ip netns exec "$NS_ROUTER" "$MAPEX_BIN" run --config "$NET_CONFIG" --net-state "$NET_STATE" >>"$TMP/mapex.log" 2>&1 &
    RUN_PID=$!
    wait_for 15 xdp_on "$ROUTER_LAN_IF" && wait_for 15 xdp_on "$ROUTER_WAN_IF" || die "mapex を起動できません: $(cat "$TMP/mapex.log")"
    wait_carrier "$NS_ROUTER" "$ROUTER_LAN_IF" 30; wait_carrier "$NS_ROUTER" "$ROUTER_WAN_IF" 30
}
# 主回線の断：mx-ngn（IPv6 網）で、転送をすべて破棄する（IF を DOWN にすると経路が消えて戻らないので、使わない）
main_down() { nsx "$NS_NGN" nft 'add table inet mapex_blk; add chain inet mapex_blk forward { type filter hook forward priority filter; policy drop; }'; }
main_up() { nsx "$NS_NGN" nft delete table inet mapex_blk; }

# ---- mx-bk と veth を作る -----------------------------------------------
ip netns add "$NS_BK"
ip link add "$BK_LAN_IF" netns "$NS_BK" type veth peer name "$ROUTER_BK_IF" netns "$NS_ROUTER"
ip link add "$BK_UP_IF" netns "$NS_BK" type veth peer name "$INET_BK_IF" netns "$NS_INET"
B ip link set lo up
B ip link set "$BK_LAN_IF" up
B ip link set "$BK_UP_IF" up
B ip addr add "$BK_GW_ADDR/$BK_PLEN" dev "$BK_LAN_IF"
B ip addr add "$BK_UP_ADDR/$BK_UP_PLEN" dev "$BK_UP_IF"
B ip route add default via "$BK_UP_PEER"
B sysctl -qw net.ipv4.ip_forward=1
# 予備の回線のルーター：自分の配下のアドレスからの通信だけを masquerade で出す（ほかの送信元は破棄。
# 切り替えの後に、前の回線の NAT のままの通信が出ていないことを確認するため）
B nft -f - <<NFT
table ip bk {
    chain forward {
        type filter hook forward priority filter; policy accept;
        iifname "$BK_LAN_IF" ip saddr != $BK_NET drop
    }
    chain postrouting {
        type nat hook postrouting priority srcnat; policy accept;
        oifname "$BK_UP_IF" masquerade
    }
}
NFT
nsx "$NS_INET" ip link set "$INET_BK_IF" up
nsx "$NS_INET" ip addr add "$BK_UP_PEER/$BK_UP_PLEN" dev "$INET_BK_IF"
B ethtool -K "$BK_LAN_IF" tx off >/dev/null
B ethtool -K "$BK_UP_IF" tx off >/dev/null
nsx "$NS_INET" ethtool -K "$INET_BK_IF" tx off >/dev/null
ip netns exec "$NS_BK" dnsmasq -k --conf-file=/dev/null --user=root --port=0 --interface="$BK_LAN_IF" --bind-interfaces \
    --dhcp-range="${BK_GW_ADDR%.*}.100,${BK_GW_ADDR%.*}.150,120" --dhcp-option=6,"$BK_GW_ADDR" \
    --dhcp-leasefile="$TMP/bk.leases" --pid-file="$TMP/bk.pid" >"$TMP/bk-dnsmasq.log" 2>&1 &
PIDS+=($!)
# verify.sh --xdp と同じ準備
[ "$LAN_PHYS" = 1 ] || L ethtool -K "$LAN_HOST_IF" tx off >/dev/null
nsx "$NS_INET" ethtool -K "$INET_HOST_IF" tx off >/dev/null
if [ "$LAN_PHYS" != 1 ]; then ip netns exec "$NS_LAN" "$MAPEX_BIN" dummy --iface "$LAN_HOST_IF" >"$TMP/dummy-lan.log" 2>&1 & PIDS+=($!); fi
if [ "$WAN_PHYS" != 1 ]; then ip netns exec "$NS_NGN" "$MAPEX_BIN" dummy --iface "$NGN_CE_IF" >"$TMP/dummy-ngn.log" 2>&1 & PIDS+=($!); fi
serve "$NS_INET" "$INET_HOST_ADDR" tcp 8088
serve "$NS_INET" "$INET_HOST_ADDR" udp 7077
serve "$NS_ROUTER" 0.0.0.0 tcp 8093
serve "$NS_LAN" 0.0.0.0 tcp 8091

# ------------------------------------------------------------------------
echo "[1] 既定の設定"
M net plan --config "$NET_CONFIG" >"$TMP/plan0.log" 2>&1
if grep -q "backup\|$ROUTER_BK_IF\|table 101" "$TMP/plan0.log" || R nft list ruleset | grep -q backup; then
    ng "既定の設定に、予備の回線の規則がある" "$(grep -n "backup\|$ROUTER_BK_IF\|table 101" "$TMP/plan0.log" | head -5)"
else ok "既定の設定（[backup] なし）には、予備の回線の規則・経路が無い"; fi
net_down >"$TMP/down0.log" 2>&1 || ng "最初の net down" "$(cat "$TMP/down0.log")"
sleep 3 # リンクローカルアドレスの DAD が終わるまで
snapshot "$TMP/s0"

# ------------------------------------------------------------------------
echo "[2] net up と、DHCP での取得"
export NET_BACKUP=1
if net_up xdp >"$TMP/up.log" 2>&1; then ok "net up（[backup]）"; else ng "net up" "$(cat "$TMP/up.log")"; fi
R ip route show table 101 | grep -q '^unreachable default' && ! R ip route show table 101 | grep -q 'default via' &&
    ok "予備の回線の経路表には、unreachable の既定の経路だけがある（DHCP で受け取る前）" || ng "経路表 101" "$(R ip route show table 101 2>&1)"
R nft list table ip mapex_backup 2>/dev/null | grep -q "oifname \"$ROUTER_BK_IF\" masquerade" && R nft list chain inet mapex_fw in_backup >/dev/null 2>&1 &&
    ok "nftables：masquerade と、予備の回線の IF の制限が入る" || ng "nftables" "$(R nft list table ip mapex_backup 2>&1)"
mkdir -p "$NET_DNS_DIR"
M svc gen dnsmasq --config "$NET_CONFIG" >"$TMP/gen.log" 2>&1 || ng "svc gen" "$(cat "$TMP/gen.log")"
start_run
# dhcpcd：実機に導入する設定（crates/mapex/systemd/dhcpcd-backup.conf.in）から作る。置き換えるのは IF 名とフックの場所だけ
cat >"$TMP/hook" <<HOOK
#!/bin/sh
echo "\$reason \$interface routers=\$new_routers dns=\$new_domain_name_servers" >>"$TMP/hook.log"
exec "$MAPEX_BIN" backup hook --config "$NET_CONFIG" --net-state "$NET_STATE" >>"$TMP/hook.log" 2>&1
HOOK
chmod 700 "$TMP/hook"
sed -e "s|@BACKUP@|$ROUTER_BK_IF|g" -e "s|^script .*|script $TMP/hook|" \
    "$TESTBED_DIR/../crates/mapex/systemd/dhcpcd-backup.conf.in" >"$TMP/dhcpcd.conf"
grep -qx "script $TMP/hook" "$TMP/dhcpcd.conf" && grep -qx "allowinterfaces $ROUTER_BK_IF" "$TMP/dhcpcd.conf" || die "dhcpcd の設定を作れない"
[ -d /run/dhcpcd ] || { mkdir /run/dhcpcd && MADE_RUN_DIR=1; }
cat >"$TMP/wrap" <<'WRAP'
#!/bin/sh
mkdir -p /var/lib/dhcpcd
mount -t tmpfs tmpfs /var/lib/dhcpcd && mount -t tmpfs tmpfs /run/dhcpcd || exit 1
exec "$@"
WRAP
chmod 700 "$TMP/wrap"
dhcpcd_start() {
    ip netns exec "$NS_ROUTER" "$TMP/wrap" dhcpcd -B -d -f "$TMP/dhcpcd.conf" "$ROUTER_BK_IF" >>"$TMP/dhcpcd.log" 2>&1 &
    DHCPCD_PID=$!
}
main_routes() { R ip route show table main; }
main_routes >"$TMP/main.before"
dhcpcd_start
wait_for 30 test -s "$NET_BACKUP_STATE" && grep -qx "gateway=$BK_GW_ADDR" "$NET_BACKUP_STATE" && grep -qx "dns=$BK_GW_ADDR" "$NET_BACKUP_STATE" &&
    ok "DHCP で受け取った既定の経路と DNS が、状態ファイルに入る" || ng "状態ファイル" "$(cat "$NET_BACKUP_STATE" 2>&1; tail -5 "$TMP/hook.log")"
R ip -4 -o addr show dev "$ROUTER_BK_IF" | grep -q " ${BK_GW_ADDR%.*}\.1[0-5][0-9]/$BK_PLEN " &&
    R ip route show table 101 | grep -q "^default via $BK_GW_ADDR dev $ROUTER_BK_IF metric 10" &&
    ok "予備の回線の IF にアドレスが付き、既定の経路が予備の回線の経路表に入る" || ng "アドレスと経路" "$(R ip -4 addr show dev "$ROUTER_BK_IF"; R ip route show table 101)"
! main_routes | grep -q '^default' && [ "$(main_routes | grep -vc "dev $ROUTER_BK_IF ")" = "$(wc -l <"$TMP/main.before")" ] &&
    ok "main の経路表には、既定の経路を入れない（増えるのは、予備の回線の IF の接続経路だけ）" || ng "main の経路表" "$(main_routes)"
M backup show --config "$NET_CONFIG" --net-state "$NET_STATE" >"$TMP/show.log" 2>&1
grep -qx 'line=main' "$TMP/show.log" && grep -q "gateway=$BK_GW_ADDR dns=$BK_GW_ADDR" "$TMP/show.log" && ok "mapex backup show：主回線、受け取った内容" || ng "backup show" "$(cat "$TMP/show.log")"

# ------------------------------------------------------------------------
echo "[3] 主回線が使えるあいだ"
for _ in 1 2 3 4 5 6; do L ping -c 1 -W 2 "$INET_HOST_ADDR" >/dev/null 2>&1 && break; done
sleep 6 # 監視 6 回分
line_is main && ! R ip rule | grep -q 'lookup 101' && ok "監視が成功しているあいだは、切り替わらない" || ng "切り替わった" "$(tail -5 "$TMP/mapex.log"; R ip rule)"
# 監視の ICMP は ID を固定して送るので、conntrack の項目は 1 つで済む（毎回 ID が変わると、通常経路に残したポートを使い切る）
mon=$(R conntrack -L -p icmp --orig-src "$CE_IPV4" --orig-dst "$INET_HOST_ADDR" 2>/dev/null)
[ "$(echo "$mon" | grep -c 'type=8')" = 1 ] && ok "監視を繰り返した後、監視の宛先への conntrack の ICMP の項目は 1 つ" || ng "監視の conntrack の項目" "$mon / $(R conntrack -L -p icmp 2>&1 | tail -5)"
nat0=$(xstat lan_nat)
seen_is "$CE_IPV4" && expect_ok "LAN の端末の TCP" tcp "$NS_LAN" "$INET_HOST_ADDR" 8088
[ "$(xstat lan_nat)" -gt "$nat0" ] && ok "主回線：相手から見た送信元は共有 IPv4 アドレス。XDP で転送" || ng "主回線での通信" "seen=$(seen) lan_nat $nat0 -> $(xstat lan_nat)"

# ------------------------------------------------------------------------
echo "[4] 主回線の断"
# 通常経路で転送される通信（IP オプション付きの ping。XDP は通常経路へ渡す。同じ ID で送り続ける）。切り替えをまたいで続ける
# 関数（L）を経由すると $! がサブシェルの番号になり、ping を止められずに残るので、ip netns exec を直接使う
ip netns exec "$NS_LAN" ping -R -i 0.5 -c 120 "$INET_HOST_ADDR" >"$TMP/frag.log" 2>&1 &
PIDS+=($!)
sleep 3
f0=$(grep -c 'bytes from\|icmp_seq=.*time=' "$TMP/frag.log")
[ "$f0" -ge 2 ] && ok "断の前：IP オプション付きの ping は、通常経路（主回線）で通っている" || ng "IP オプション付きの ping" "$(cat "$TMP/frag.log")"
t0=$(date +%s%N)
main_down
wait_for 15 line_is backup && ok "主回線の断で、予備の回線へ切り替わる（$(( ($(date +%s%N) - t0) / 1000000 )) ミリ秒。監視は 1 秒ごと、失敗 3 回で切り替える設定）" || ng "切り替わらない" "$(tail -5 "$TMP/mapex.log")"
wait_for 5 grep -q '予備の回線へ切り替えた' "$TMP/mapex.log" && R ip rule | grep -q "^999:.*iif $ROUTER_LAN_IF lookup 101" && R ip rule | grep -q '^32799:.*lookup 101' &&
    ok "切り替えの ip rule が入り、記録が出る" || ng "ip rule" "$(R ip rule; tail -3 "$TMP/mapex.log")"
# 予備の回線の DNS サーバー宛てのルーター自身の通信：main の経路表に別の経路があっても、予備の回線の IF から出る。
# 管理用のネットワークの既定の経路に当たるものとして、main にその宛先の経路（管理用の IF 向き）を置いて見る
R ip route add "$BK_GW_ADDR/32" via "$MGMT_HOST_ADDR" dev "$ROUTER_MGMT_IF"
rg=$(R ip route get "$BK_GW_ADDR")
R ip route del "$BK_GW_ADDR/32" via "$MGMT_HOST_ADDR" dev "$ROUTER_MGMT_IF"
R ip rule | grep -q "^997:.*to $BK_GW_ADDR lookup 101" && echo "$rg" | grep -q "dev $ROUTER_BK_IF " &&
    ok "予備の回線の DNS サーバー宛てのルーター自身の通信は、予備の回線の IF から出る（main に別の経路があっても）" || ng "DNS サーバー宛ての経路" "$rg / $(R ip rule | grep '^99')"
nat0=$(xstat lan_nat)
wait_for 5 seen_is "$BK_UP_ADDR" && ok "予備の回線：相手から見た送信元は、予備の回線のルーターのアドレス（$BK_UP_ADDR）" || ng "予備の回線での通信" "seen=$(seen)"
expect_ok "予備の回線：TCP・ping" sh -c "ip netns exec $NS_LAN ping -c 1 -W 2 $INET_HOST_ADDR && ip netns exec $NS_LAN python3 -c 'import socket; socket.create_connection((\"$INET_HOST_ADDR\", 8088), timeout=2).close()'"
[ "$(xstat lan_nat)" = "$nat0" ] && xdp_on "$ROUTER_LAN_IF" && xdp_on "$ROUTER_WAN_IF" && ok "XDP は載ったままで、転送は止まっている（lan_nat +0）" || ng "XDP の状態" "lan_nat $nat0 -> $(xstat lan_nat)"
f1=$(grep -c 'bytes from\|icmp_seq=.*time=' "$TMP/frag.log"); sleep 3; f2=$(grep -c 'bytes from\|icmp_seq=.*time=' "$TMP/frag.log")
[ "$f2" -gt "$f1" ] && ok "切り替えの前から続く通常経路の通信も、予備の回線で通る（conntrack を消している。応答 +$((f2 - f1))）" || ng "切り替えの前から続く通信が通らない" "$f1 -> $f2 / $(tail -2 "$TMP/frag.log")"
grep -qx "server=$BK_GW_ADDR" "$NET_DNS_DIR/servers" 2>/dev/null && ok "DNS の中継の上流が、予備の回線の DNS サーバーになる" || ng "DNS の上流" "$(ls "$NET_DNS_DIR"; cat "$NET_DNS_DIR"/servers* 2>&1)"

# ------------------------------------------------------------------------
echo "[5] 予備の回線の IF からの通信の制限"
bk_addr=$(R ip -4 -o addr show dev "$ROUTER_BK_IF" | awk '{print $4}' | cut -d/ -f1)
i0=$(fw_counter backup_input_dropped); d0=$(fw_counter backup_dropped)
expect_fail "予備の回線の側からルーター自身への TCP は破棄" tcp "$NS_BK" "$bk_addr" 8093
expect_fail "予備の回線の側からルーター自身への ping は破棄" B ping -c 1 -W 1 "$bk_addr"
B ip route add "$LAN_NET" via "$bk_addr"
expect_fail "予備の回線の側から始まる LAN への通信は破棄" tcp "$NS_BK" "$LAN_HOST_ADDR" 8091
B ip route del "$LAN_NET" via "$bk_addr"
i1=$(fw_counter backup_input_dropped); d1=$(fw_counter backup_dropped)
[ "$((i1 - i0))" -ge 2 ] && [ "$((d1 - d0))" -ge 1 ] && ok "破棄を数えている（backup_input_dropped +$((i1 - i0))、backup_dropped +$((d1 - d0))）" || ng "カウンター" "input $i0 -> $i1 / forward $d0 -> $d1"

# ------------------------------------------------------------------------
echo "[6] 切り替わった状態での mapex run の起動し直し"
stop_run
testbed_settle # 物理ポートは、XDP を外すとリンクが数秒落ちる。リンクが戻ってから確認する
seen_is "$BK_UP_ADDR" && ok "mapex run が止まっても、予備の回線での転送は続く" || ng "mapex run の停止で通信が止まった" "seen=$(seen)"
start_run
grep -q '現在は予備の回線' "$TMP/mapex.log" && line_is backup && ok "起動し直しても、予備の回線のまま" || ng "起動し直しの後の状態" "$(tail -4 "$TMP/mapex.log")"
nat0=$(xstat lan_nat)
seen_is "$BK_UP_ADDR" && [ "$(xstat lan_nat)" = "$nat0" ] && ok "起動し直した後も、XDP は転送しない（予備の回線で通る）" || ng "起動し直しの後の通信" "seen=$(seen) lan_nat $nat0 -> $(xstat lan_nat)"

# ------------------------------------------------------------------------
echo "[7] 主回線の復旧"
t0=$(date +%s%N)
main_up
wait_for 20 line_is main && ok "主回線の復旧で、切り戻す（$(( ($(date +%s%N) - t0) / 1000000 )) ミリ秒。成功 2 回で切り戻す設定）" || ng "切り戻さない" "$(tail -5 "$TMP/mapex.log")"
wait_for 5 grep -q '主回線へ切り戻した' "$TMP/mapex.log" && ! R ip rule | grep -q 'lookup 101' && ok "切り替えの ip rule が消え、記録が出る" || ng "ip rule" "$(R ip rule)"
nat0=$(xstat lan_nat)
# 起動し直した mapex run は、WAN 側の MAC アドレスを学習するまでの最初の通信を通常経路へ渡す
wait_for 5 seen_is "$CE_IPV4" && seen_is "$CE_IPV4" && seen_is "$CE_IPV4" && [ "$(xstat lan_nat)" -gt "$nat0" ] && ok "主回線：相手から見た送信元は共有 IPv4 アドレス。XDP で転送" || ng "切り戻しの後の通信" "seen=$(seen) lan_nat $nat0 -> $(xstat lan_nat)"
expect_ok "切り戻しの後の TCP" tcp "$NS_LAN" "$INET_HOST_ADDR" 8088
f1=$(grep -c 'bytes from\|icmp_seq=.*time=' "$TMP/frag.log"); sleep 3; f2=$(grep -c 'bytes from\|icmp_seq=.*time=' "$TMP/frag.log")
[ "$f2" -gt "$f1" ] && ok "切り替えの前から続く通常経路の通信も、主回線で通る（応答 +$((f2 - f1))）" || ng "切り戻しの後、続いていた通信が通らない" "$f1 -> $f2 / $(tail -2 "$TMP/frag.log")"
! grep -q "server=$BK_GW_ADDR" "$NET_DNS_DIR/servers" 2>/dev/null && ok "DNS の中継の上流が、主回線の値に戻る" || ng "DNS の上流" "$(cat "$NET_DNS_DIR/servers" 2>&1)"
[ -z "$(M stats | awk '$1 ~ /^lan_drop/ && $2 > 0')" ] && ok "lan_drop_* は 0" || ng "XDP の破棄" "$(M stats | awk '$1 ~ /drop/ && $2 > 0')"

# ------------------------------------------------------------------------
echo "[8] 予備の回線が既定の経路を受け取っていないとき"
stop_dhcpcd
wait_for 10 test ! -e "$NET_BACKUP_STATE" && ! R ip route show table 101 | grep -q 'default via' &&
    ok "dhcpcd の停止で、状態ファイルと既定の経路が消える" || ng "dhcpcd の停止の後" "$(cat "$NET_BACKUP_STATE" 2>&1; R ip route show table 101; tail -3 "$TMP/hook.log")"
main_down
# 断の判定までの時間は、最大で（監視の間隔＋応答待ち）× 失敗の回数
wait_for 15 grep -q '予備の回線は既定の経路を受け取っていない' "$TMP/mapex.log" && sleep 2 && line_is main && ok "主回線が断でも、切り替えない（警告を出す）" || ng "警告が出ない、または切り替えた" "$(tail -4 "$TMP/mapex.log")"
main_up
wait_for 10 seen_is "$CE_IPV4" && ok "主回線の復旧で、通信が戻る" || ng "復旧の後の通信" "seen=$(seen)"

# ------------------------------------------------------------------------
echo "[9] net down"
stop_run
if net_down >"$TMP/down1.log" 2>&1; then
    sleep 3 # 予備の回線の IF の IPv6 を有効に戻した後、リンクローカルアドレスの DAD が終わるまで
    testbed_settle # 比較の前に、リンクの復帰を待つ
    snapshot "$TMP/s1"
    if diff "$TMP/s0" "$TMP/s1" >"$TMP/diff.log"; then ok "net down で、net up の前の状態に戻る"; else ng "net down の後の状態が違う" "$(head -20 "$TMP/diff.log")"; fi
else ng "net down" "$(cat "$TMP/down1.log")"; fi

echo
echo "結果: PASS $PASS / FAIL $FAIL"
testbed_finish "$PASS" "$FAIL" 39
