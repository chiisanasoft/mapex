#!/usr/bin/env bash
# 複数の LAN の IF（2 つ目のセグメント）、セグメント間の転送とフィルター、静的経路の確認
# （設定の [[segments]]・[[routes]]・[[forward_rules]]）。
#
# 前提：MAPEX_NET=1 testbed/up.sh で作った testbed。
# 構成：このスクリプトが、名前空間 mx-seg（別のルーターに当たる）と、router との間の veth（router 側は lan1）を作る。
#       mx-seg は、/30 のアドレスのほかに、その先のネットワーク 2 つのアドレスを持つ（静的経路の宛先）。
#
#   [mx-lan] 192.168.1.10 ── lan0 [mx-router] lan1 ── 192.168.2.2 [mx-seg] 192.168.3.10・10.9.1.10
#
# 確認すること：
#   [1] 既定の設定（[[segments]] なし）には、セグメントの規則・経路が無い
#   [2] net up の内容（アドレス、経路、ip rule、nftables）と、lan_ingress が 2 つの IF に載ること
#   [3] 先のネットワークの端末から、XDP の NAT でインターネットへ出られる（家の LAN と同時に）
#   [4] セグメント間：許可した通信だけ通り、ほかは破棄して数える。静的経路の宛先が BR へ送られない
#   [5] セグメントからのルーター自身宛ては、ping だけ通る
#   [6] xdp = false：セグメントの通信は通常経路（残したポート）で転送する
#   [7] internet = false：セグメントからインターネットへは出られない。セグメント間の許可は変わらない
#   [8] net down で、net up の前の状態に戻る
# 終了時は、up.sh の直後と同じ状態（net up fallback）に戻し、mx-seg を消す。
set -uo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib/common.sh"
require_linux_root
testbed_begin use
net_mode || die "MAPEX_NET=1 testbed/up.sh で作った testbed で実行してください"
[ -x "$MAPEX_BIN" ] || die "mapex のバイナリがありません: $MAPEX_BIN"
ns_exists "$NS_SEG" && die "名前空間 $NS_SEG が既にあります（前回の確認の残り。testbed/down.sh で消してください）"
eval "$(mapcalc "$CE_PREFIX" CE_)"

PASS=0; FAIL=0
ok() { PASS=$((PASS + 1)); echo "  PASS $1"; }
ng() { FAIL=$((FAIL + 1)); echo "  FAIL $1"; [ -n "${2:-}" ] && echo "$2" | sed 's/^/       /'; }
R() { nsx "$NS_ROUTER" "$@"; }
L() { nsx "$NS_LAN" "$@"; }
S() { nsx "$NS_SEG" "$@"; }
M() { nsx "$NS_ROUTER" "$MAPEX_BIN" "$@"; }
TMP=$(mktemp -d /tmp/mapex-seg-check.XXXX)
PIDS=(); RUN_PID=
LAN_PHYS=0; WAN_PHYS=0
is_phys "$NS_ROUTER" "$ROUTER_LAN_IF" && LAN_PHYS=1
is_phys "$NS_ROUTER" "$ROUTER_WAN_IF" && WAN_PHYS=1
FAR_DROP=${SEG_FAR_ADDR2%.*}.99

# 確認用の chronyd のファイル（chronyd のディレクトリを SVC_DIR の外にした場合は、このスクリプトが作ったファイルだけを消す）
CHRONY_FILES="mapex-testbed.conf mapex-testbed-fragment.conf mapex-testbed.pid mapex-testbed.sock"
# chronyd の allow に無い送信元として使うアドレス（設定のどのネットワークにも入らないもの）
NTP_OTHER_ADDR=172.16.99.9
case "$SVC_CHRONY_DIR" in "$SVC_DIR"/*) ;; *)
    for f in $CHRONY_FILES; do
        [ -e "$SVC_CHRONY_DIR/$f" ] && die "$SVC_CHRONY_DIR/$f が既にあります（前回の確認の残り。内容を確認して消してください）"
    done ;;
esac
stop_run() {
    [ -n "$RUN_PID" ] || return 0
    kill "$RUN_PID" 2>/dev/null; wait "$RUN_PID" 2>/dev/null; RUN_PID=
}
cleanup() {
    stop_run
    kill "${PIDS[@]}" 2>/dev/null
    wait "${PIDS[@]}" 2>/dev/null
    [ "$LAN_PHYS" = 1 ] || L ethtool -K "$LAN_HOST_IF" tx on >/dev/null 2>&1
    nsx "$NS_INET" ethtool -K "$INET_HOST_IF" tx on >/dev/null 2>&1
    net_down >/dev/null 2>&1
    # mx-seg を消すと、router 側の veth（lan1）も消える
    ip netns pids "$NS_SEG" 2>/dev/null | xargs -r kill 2>/dev/null
    ip netns del "$NS_SEG" 2>/dev/null
    rm -rf "$SVC_DIR"
    case "$SVC_CHRONY_DIR" in "$SVC_DIR"/*) ;; *) for f in $CHRONY_FILES; do rm -f "${SVC_CHRONY_DIR:?}/${f:?}"; done ;; esac
    case "$SVC_CHRONY_DRIFT" in "$SVC_DIR"/*) ;; *) rm -f "${SVC_CHRONY_DRIFT:?}" ;; esac
    NET_SEG=0 NET_SVC=0 NET_SEG_SERVICES= net_up fallback >/dev/null 2>&1 || echo "警告: net up fallback に失敗しました" >&2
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
        echo "== sysctl"; R sysctl net.ipv4.ip_forward net.ipv6.conf.all.forwarding
    } >"$1"
}
# tcp <ns> <送信元（- は指定なし）> <宛先> <ポート> … 接続できれば成功（2 秒で打ち切る）
tcp() {
    nsx "$1" python3 -c 'import socket, sys
s = socket.socket(); s.settimeout(2)
if sys.argv[1] != "-": s.bind((sys.argv[1], 0))
s.connect((sys.argv[2], int(sys.argv[3]))); s.close()' "$2" "$3" "$4" 2>/dev/null
}
# udp <ns> <送信元> <宛先> <ポート> … 応答が届けば成功し、応答の内容を出す
udp() {
    nsx "$1" python3 -c 'import socket, sys
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.settimeout(2)
if sys.argv[1] != "-": s.bind((sys.argv[1], 0))
s.sendto(b"x", (sys.argv[2], int(sys.argv[3]))); print(s.recvfrom(64)[0].decode())' "$2" "$3" "$4" 2>/dev/null
}
# サーバー：TCP は接続を受けるだけ、UDP は送信元の「アドレス:ポート」を返す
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
start_run() {
    ip netns exec "$NS_ROUTER" "$MAPEX_BIN" run --config "$NET_CONFIG" --net-state "$NET_STATE" >"$TMP/mapex.log" 2>&1 &
    RUN_PID=$!
    wait_for 15 xdp_on "$ROUTER_LAN_IF" && wait_for 15 xdp_on "$ROUTER_WAN_IF" || die "mapex を起動できません: $(cat "$TMP/mapex.log")"
    wait_carrier "$NS_ROUTER" "$ROUTER_LAN_IF" 30; wait_carrier "$NS_ROUTER" "$ROUTER_WAN_IF" 30
    # WAN 側の MAC アドレスの学習が済むまで（最初の通信は通常経路を通る）
    for _ in 1 2 3 4 5 6; do L ping -c 1 -W 2 "$INET_HOST_ADDR" >/dev/null 2>&1 && break; done
}

# ---- mx-seg と veth を作る ----------------------------------------------
ip netns add "$NS_SEG"
ip link add "$SEG_HOST_IF" netns "$NS_SEG" type veth peer name "$ROUTER_SEG_IF" netns "$NS_ROUTER"
S ip link set lo up
S ip link set "$SEG_HOST_IF" up
S ip addr add "$SEG_PEER_ADDR/$SEG_PLEN" dev "$SEG_HOST_IF"
# 先のネットワークの端末のアドレス（別のルーターが中継する通信の送信元・宛先）
S ip link add far0 type dummy
S ip link set far0 up
S ip addr add "$SEG_FAR_ADDR/24" dev far0
S ip addr add "$SEG_FAR_ADDR2/16" dev far0
S ip addr add "$FAR_DROP/16" dev far0
S ip route add default via "$SEG_ROUTER_ADDR"
S ethtool -K "$SEG_HOST_IF" tx off >/dev/null
# verify.sh --xdp と同じ準備（veth では、REDIRECT を受け取る側に XDP プログラムが要る）
ip netns exec "$NS_SEG" "$MAPEX_BIN" dummy --iface "$SEG_HOST_IF" >"$TMP/dummy-seg.log" 2>&1 & PIDS+=($!)
[ "$LAN_PHYS" = 1 ] || L ethtool -K "$LAN_HOST_IF" tx off >/dev/null
nsx "$NS_INET" ethtool -K "$INET_HOST_IF" tx off >/dev/null
if [ "$LAN_PHYS" != 1 ]; then ip netns exec "$NS_LAN" "$MAPEX_BIN" dummy --iface "$LAN_HOST_IF" >"$TMP/dummy-lan.log" 2>&1 & PIDS+=($!); fi
if [ "$WAN_PHYS" != 1 ]; then ip netns exec "$NS_NGN" "$MAPEX_BIN" dummy --iface "$NGN_CE_IF" >"$TMP/dummy-ngn.log" 2>&1 & PIDS+=($!); fi
serve "$NS_INET" "$INET_HOST_ADDR" tcp 8088
serve "$NS_INET" "$INET_HOST_ADDR" udp 7077
serve "$NS_LAN" 0.0.0.0 tcp 8091
serve "$NS_LAN" 0.0.0.0 tcp 8092
# 応答の送信元が宛先のアドレスになるよう、アドレスごとに待ち受ける
serve "$NS_SEG" "$SEG_FAR_ADDR2" udp 7090
serve "$NS_SEG" "$FAR_DROP" udp 7090
serve "$NS_SEG" "$SEG_FAR_ADDR" tcp 8091
serve "$NS_ROUTER" 0.0.0.0 tcp 8093

# ------------------------------------------------------------------------
echo "[1] 既定の設定"
M net plan --config "$NET_CONFIG" >"$TMP/plan0.log" 2>&1
if grep -q "segment\|$ROUTER_SEG_IF" "$TMP/plan0.log" || R nft list table inet mapex_fw 2>/dev/null | grep -q segment; then
    ng "既定の設定に、セグメントの規則がある" "$(grep -n "segment\|$ROUTER_SEG_IF" "$TMP/plan0.log" | head -5)"
else ok "既定の設定（[[segments]] なし）には、セグメントの規則・経路が無い"; fi
net_down >"$TMP/down0.log" 2>&1 || ng "最初の net down" "$(cat "$TMP/down0.log")"
sleep 3 # up.sh の直後は、リンクローカルアドレスの DAD が終わっていない
snapshot "$TMP/s0"

# ------------------------------------------------------------------------
echo "[2] net up（セグメントあり）"
export NET_SEG=1
# 管理用の IF のサブネットに含まれる宛先の静的経路：net up はエラーにして、何も入れない
MGMT_SUB="${ROUTER_MGMT_ADDR%.*}.128/25"
NET_SEG_EXTRA_ROUTE=$MGMT_SUB net_up xdp >"$TMP/up-mgmt.log" 2>&1; rc=$?
snapshot "$TMP/s-mgmt"
if [ "$rc" != 0 ] && grep -q "静的経路の宛先 $MGMT_SUB が、管理用の IF $ROUTER_MGMT_IF のサブネット" "$TMP/up-mgmt.log" && [ ! -e "$NET_STATE" ] && diff "$TMP/s0" "$TMP/s-mgmt" >"$TMP/diff-mgmt.log"; then
    ok "管理用のネットワークと重なる静的経路は、net up がエラーにして何も入れない"
else ng "管理用のネットワークとの重なりの検査" "rc=$rc $(cat "$TMP/up-mgmt.log"; head -10 "$TMP/diff-mgmt.log" 2>/dev/null)"; fi
# net plan も同じ検査の結果を表示する。管理用の IF にアドレスが無いときは検査できないので、警告を出す
NET_SEG_EXTRA_ROUTE=$MGMT_SUB net_write_config xdp
M net plan --config "$NET_CONFIG" >"$TMP/plan-mgmt.log" 2>&1
R ip addr del "$ROUTER_MGMT_ADDR/$MGMT_PLEN" dev "$ROUTER_MGMT_IF"
M net plan --config "$NET_CONFIG" >"$TMP/plan-noaddr.log" 2>&1
R ip addr add "$ROUTER_MGMT_ADDR/$MGMT_PLEN" dev "$ROUTER_MGMT_IF"
grep -q "^# エラー.*静的経路の宛先 $MGMT_SUB が、管理用の IF $ROUTER_MGMT_IF のサブネット" "$TMP/plan-mgmt.log" && ! grep -q "^# 警告：管理用の IF" "$TMP/plan-mgmt.log" &&
    ok "net plan も、管理用のネットワークとの重なりを表示する" || ng "net plan の検査の表示" "$(head -5 "$TMP/plan-mgmt.log")"
grep -q "^# 警告：管理用の IF $ROUTER_MGMT_IF に IPv4 アドレスが無いので" "$TMP/plan-noaddr.log" && ! grep -q "^# エラー" "$TMP/plan-noaddr.log" &&
    ok "管理用の IF にアドレスが無いときは、検査できない旨の警告を出す（エラーにはしない）" || ng "アドレスが無いときの警告" "$(head -5 "$TMP/plan-noaddr.log")"
if net_up xdp >"$TMP/up.log" 2>&1; then ok "net up（[[segments]]・[[routes]]・[[forward_rules]]）"; else ng "net up" "$(cat "$TMP/up.log")"; fi
R ip -4 -o addr show dev "$ROUTER_SEG_IF" | grep -q " $SEG_ROUTER_ADDR/$SEG_PLEN " && ok "セグメントの IF にアドレスが付く" || ng "セグメントのアドレス" "$(R ip addr show dev "$ROUTER_SEG_IF")"
t100=$(R ip route show table 100)
m=$(R ip route show)
if echo "$t100" | grep -q "^${LAN_NET} dev $ROUTER_LAN_IF" && echo "$t100" | grep -q "^192.168.2.0/30 dev $ROUTER_SEG_IF" &&
    echo "$t100" | grep -q "^$SEG_FAR_NET via $SEG_PEER_ADDR dev $ROUTER_SEG_IF" && echo "$t100" | grep -q "^$SEG_FAR_NET2 via $SEG_PEER_ADDR" &&
    echo "$m" | grep -q "^$SEG_FAR_NET via $SEG_PEER_ADDR dev $ROUTER_SEG_IF" && echo "$m" | grep -q "^$SEG_FAR_NET2 via $SEG_PEER_ADDR"; then
    ok "接続経路と静的経路が、main とトンネルの経路表の両方に入る"
else ng "経路" "main: $m / table 100: $t100"; fi
R ip rule | grep -q "iif $ROUTER_SEG_IF lookup 100" && ok "セグメントから来た通信も、トンネルの経路表を引く（ip rule）" || ng "ip rule" "$(R ip rule)"
R nft list chain inet mapex_fw forward_segment >"$TMP/chain.log" 2>&1
grep -q "tcp dport 8091 accept\|tcp dport { 8091 } accept" "$TMP/chain.log" && tail -3 "$TMP/chain.log" | grep -q 'counter name "segment_dropped" drop' && ok "nftables：許可の規則の後に、破棄の規則がある" || ng "forward_segment" "$(cat "$TMP/chain.log")"
start_run
xdp_on "$ROUTER_SEG_IF" && grep -q "lan_ingress を $ROUTER_LAN_IF・$ROUTER_SEG_IF" "$TMP/mapex.log" && ok "lan_ingress が、家の LAN とセグメントの IF の両方に載る" || ng "XDP の載せ先" "$(cat "$TMP/mapex.log"; R ip -o link show "$ROUTER_SEG_IF")"

# ------------------------------------------------------------------------
echo "[3] セグメントからインターネットへ（XDP の NAT）"
nat0=$(xstat lan_nat); wnat0=$(xstat wan_nat)
expect_ok "別のルーター自身（$SEG_PEER_ADDR）から ping" S ping -c 2 -W 2 "$INET_HOST_ADDR"
expect_ok "先のネットワークの端末（$SEG_FAR_ADDR）から ping" S ping -c 2 -W 2 -I "$SEG_FAR_ADDR" "$INET_HOST_ADDR"
expect_ok "先のネットワークの端末から TCP" tcp "$NS_SEG" "$SEG_FAR_ADDR" "$INET_HOST_ADDR" 8088
seen=$(udp "$NS_SEG" "$SEG_FAR_ADDR2" "$INET_HOST_ADDR" 7077)
port=${seen##*:}
[ "${seen%%:*}" = "$CE_IPV4" ] && [ $(((port >> 4) & 0xff)) = "$CE_PSID" ] && ok "2 つ目の先のネットワークの端末から UDP：相手から見た送信元は、共有 IPv4 アドレスと自分のポート（$seen）" || ng "UDP の送信元" "seen=$seen ipv4=$CE_IPV4 psid=$CE_PSID"
nat1=$(xstat lan_nat); wnat1=$(xstat wan_nat)
[ "$((nat1 - nat0))" -ge 5 ] && [ "$((wnat1 - wnat0))" -ge 5 ] && ok "XDP で転送されている（lan_nat +$((nat1 - nat0))、wan_nat +$((wnat1 - wnat0))）" || ng "XDP の統計" "lan_nat $nat0 -> $nat1 / wan_nat $wnat0 -> $wnat1"
expect_ok "同時に、家の LAN の端末からも通信できる" sh -c "ip netns exec $NS_LAN ping -c 1 -W 2 $INET_HOST_ADDR && ip netns exec $NS_SEG ping -c 1 -W 2 -I $SEG_FAR_ADDR $INET_HOST_ADDR"
[ -z "$(M stats | awk '$1 ~ /^lan_drop/ && $2 > 0')" ] && ok "lan_drop_* は 0" || ng "XDP の破棄" "$(M stats | awk '$1 ~ /drop/ && $2 > 0')"

# ------------------------------------------------------------------------
echo "[4] セグメント間の転送とフィルター"
# NAT の割り当ての数（lan_new_*）で判定する。lan_nat は、[3] の通信の送り直しなど、この節と関係のないパケットでも増える
new_nat() { M stats 2>/dev/null | awk '$1 ~ /^lan_new_/ {n += $2} END {print n + 0}'; }
d0=$(fw_counter segment_dropped); nat0=$(new_nat); loc0=$(xstat lan_pass_local)
expect_ok "許可：先のネットワークの端末 → 家の LAN の端末の TCP 8091" tcp "$NS_SEG" "$SEG_FAR_ADDR" "$LAN_HOST_ADDR" 8091
expect_fail "破棄：同じ端末から、許可していないポート（8092）" tcp "$NS_SEG" "$SEG_FAR_ADDR" "$LAN_HOST_ADDR" 8092
expect_fail "破棄：許可していない送信元（$SEG_PEER_ADDR）から 8091" tcp "$NS_SEG" "$SEG_PEER_ADDR" "$LAN_HOST_ADDR" 8091
expect_fail "破棄：セグメント → 家の LAN の ping（許可は逆方向だけ）" S ping -c 1 -W 1 -I "$SEG_FAR_ADDR" "$LAN_HOST_ADDR"
expect_ok "許可：家の LAN → 先のネットワークの端末の ping（応答は established で戻る）" L ping -c 2 -W 2 "$SEG_FAR_ADDR"
seen=$(udp "$NS_LAN" - "$SEG_FAR_ADDR2" 7090)
[ "${seen%%:*}" = "$LAN_HOST_ADDR" ] && ok "許可：家の LAN → 2 つ目の先のネットワークの UDP 7090（送信元は変換されない：$seen）" || ng "UDP 7090" "seen=$seen"
expect_fail "破棄：先に書いた drop の規則が優先する（$FAR_DROP の UDP 7090）" udp "$NS_LAN" - "$FAR_DROP" 7090
expect_fail "破棄：家の LAN → 先のネットワークの TCP（許可なし）" tcp "$NS_LAN" - "$SEG_FAR_ADDR" 8091
d1=$(fw_counter segment_dropped); nat1=$(new_nat); loc1=$(xstat lan_pass_local)
[ "$((d1 - d0))" -ge 5 ] && ok "破棄を数えている（segment_dropped +$((d1 - d0))）" || ng "segment_dropped" "$d0 -> $d1"
[ "$nat1" = "$nat0" ] && [ "$((loc1 - loc0))" -ge 8 ] && ok "セグメント間の通信を、XDP は NAT せず通常経路へ渡す（NAT の割り当て +0、lan_pass_local +$((loc1 - loc0))）" || ng "XDP の扱い" "lan_new_* $nat0 -> $nat1 / lan_pass_local $loc0 -> $loc1 / $(M stats | awk '$2 > 0' | tr '\n' ' ')"

# ------------------------------------------------------------------------
echo "[5] セグメントからのルーター自身宛て"
i0=$(fw_counter segment_input_dropped)
expect_ok "ping は通る" S ping -c 1 -W 2 "$SEG_ROUTER_ADDR"
expect_fail "TCP（8093）は破棄" tcp "$NS_SEG" - "$SEG_ROUTER_ADDR" 8093
expect_fail "家の LAN 側のアドレス宛ての TCP も破棄" tcp "$NS_SEG" "$SEG_FAR_ADDR" "$ROUTER_LAN_ADDR" 8093
i1=$(fw_counter segment_input_dropped)
[ "$((i1 - i0))" -ge 2 ] && ok "破棄を数えている（segment_input_dropped +$((i1 - i0))）" || ng "segment_input_dropped" "$i0 -> $i1"
expect_ok "家の LAN からのルーター自身宛ての TCP は、従来どおり通る" tcp "$NS_LAN" - "$ROUTER_LAN_ADDR" 8093

# ------------------------------------------------------------------------
echo "[5b] セグメントへ提供するサービス（services = [\"dns\", \"ntp\"]）"
stop_run
net_down >"$TMP/down-svc.log" 2>&1 || ng "net down" "$(cat "$TMP/down-svc.log")"
export NET_SVC=1 NET_SEG_SERVICES='"dns", "ntp"'
mkdir -p "$SVC_CHRONY_DIR"
if net_up xdp >"$TMP/up-svc.log" 2>&1 && M svc gen dnsmasq --config "$NET_CONFIG" >"$TMP/gen.log" 2>&1; then
    grep -qx "interface=$ROUTER_SEG_IF" "$SVC_DIR/dnsmasq/dnsmasq.conf" && grep -qx "no-dhcp-interface=$ROUTER_SEG_IF" "$SVC_DIR/dnsmasq/dnsmasq.conf" &&
        ! grep -q binddevice "$SVC_CHRONY_FRAGMENT" && ! grep -qx 'allow\|allow .*/0\|allow .*:.*' "$SVC_CHRONY_FRAGMENT" &&
        [ "$(grep '^allow' "$SVC_CHRONY_FRAGMENT" | tr '\n' ';')" = "allow ${ROUTER_LAN_ADDR%.*}.0/$LAN_PLEN;allow ${SEG_ROUTER_ADDR%.*}.0/$SEG_PLEN;allow $SEG_FAR_NET;allow $SEG_FAR_NET2;" ] &&
        ok "dnsmasq の設定にセグメントの IF が入り（DHCP は除く）、chrony の断片は待ち受けの IF を固定せず、allow は家の LAN・セグメント・その先の静的経路の宛先だけ" ||
        ng "生成した設定" "$(grep -n interface "$SVC_DIR/dnsmasq/dnsmasq.conf"; cat "$SVC_CHRONY_FRAGMENT")"
else ng "net up・svc gen（services）" "$(cat "$TMP/up-svc.log" "$TMP/gen.log" 2>/dev/null | tail -5)"; fi
start_run
ip netns exec "$NS_ROUTER" dnsmasq -k --conf-file="$SVC_DIR/dnsmasq/dnsmasq.conf" >"$TMP/dnsmasq.log" 2>&1 &
DNSMASQ_PID=$!; PIDS+=($!)
wait_for 5 test -s "$SVC_DIR/dnsmasq/dnsmasq.pid" || ng "dnsmasq が起動しない" "$(tail -5 "$TMP/dnsmasq.log")"
# 確認用の chronyd（-x：時計を変更しない）。testbed 用の最小の設定が、net up の置いた断片を読む（lan-check.sh と同じ）
case "$SVC_CHRONY_DIR" in "$SVC_DIR"/*) chown _chrony "$SVC_CHRONY_DIR"; chmod 750 "$SVC_CHRONY_DIR" ;; esac
cat >"$SVC_CHRONY_DIR/mapex-testbed.conf" <<EOF
driftfile $SVC_CHRONY_DRIFT
pidfile $SVC_CHRONY_DIR/mapex-testbed.pid
bindcmdaddress $SVC_CHRONY_DIR/mapex-testbed.sock
cmdport 0
include $SVC_CHRONY_FRAGMENT
EOF
ip netns exec "$NS_ROUTER" chronyd -d -x -f "$SVC_CHRONY_DIR/mapex-testbed.conf" >"$TMP/chrony.log" 2>&1 &
CHRONY_PID=$!; PIDS+=($!)
ntp_listen() { R ss -lnuH | awk '$4 ~ /:123$/' | grep -q .; }
wait_for 5 ntp_listen || ng "chronyd が起動しない" "$(tail -5 "$TMP/chrony.log")"
ntp_from() { # <送信元のアドレス>：mx-seg から、ルーターのセグメント側のアドレスの NTP へ
    S python3 -c 'import socket, sys
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.settimeout(2); s.bind((sys.argv[1], 0))
s.sendto(bytes([0x23]) + bytes(47), (sys.argv[2], 123))
d, _ = s.recvfrom(256)
sys.exit(0 if len(d) >= 48 and d[0] & 7 == 4 else 1)' "$1" "$SEG_ROUTER_ADDR" 2>/dev/null
}
# 上流の無い設定なので、DNS の応答は拒否（rcode=5）。応答が返ること（届いていること）を見る
r=$(S python3 "$TESTBED_DIR/tools/lanprobe.py" dns "$SEG_ROUTER_ADDR" seg.example.test A 2>&1)
echo "$r" | grep -q 'rcode=5' && tcp "$NS_SEG" "$SEG_FAR_ADDR" "$SEG_ROUTER_ADDR" 53 && ok "セグメントから、ルーターの DNS に届く（UDP・TCP の 53 番。先のネットワークの端末からも）" || ng "セグメントからの DNS" "$r / $(tail -3 "$TMP/dnsmasq.log")"
ntp_from "$SEG_PEER_ADDR" && ntp_from "$SEG_FAR_ADDR" && ntp_from "$SEG_FAR_ADDR2" &&
    ok "セグメントから、chronyd の NTP の応答がある（セグメントの機器と、先のネットワーク＝静的経路の宛先の端末から）" || ng "セグメントからの NTP" "$(tail -3 "$TMP/chrony.log")"
# allow に無い送信元：設定に無いネットワークのアドレスを mx-seg に足し、ルーターには戻りの経路だけ入れる
# （nftables は、セグメントの IF からの NTP を送信元に関係なく通す。応答しないのは chronyd の allow による）
S ip addr add "$NTP_OTHER_ADDR/32" dev lo
R ip route add "$NTP_OTHER_ADDR/32" via "$SEG_PEER_ADDR" dev "$ROUTER_SEG_IF"
d0=$(fw_counter segment_input_dropped)
if S ping -c 1 -W 2 -I "$NTP_OTHER_ADDR" "$SEG_ROUTER_ADDR" >/dev/null 2>&1 && ! ntp_from "$NTP_OTHER_ADDR" && [ "$(fw_counter segment_input_dropped)" = "$d0" ]; then
    ok "allow に無い送信元（経路はあり、ping は通る）には、chronyd は応答しない（nftables では破棄していない）"
else ng "allow に無い送信元" "segment_input_dropped $d0 -> $(fw_counter segment_input_dropped)"; fi
R ip route del "$NTP_OTHER_ADDR/32" 2>/dev/null; S ip addr del "$NTP_OTHER_ADDR/32" dev lo 2>/dev/null
kill "$CHRONY_PID" 2>/dev/null; wait "$CHRONY_PID" 2>/dev/null
expect_fail "セグメントからの DHCP の要求には、応答しない" S python3 "$TESTBED_DIR/tools/lanprobe.py" dhcp "$SEG_HOST_IF"
expect_fail "サービス以外（TCP 8093）は、破棄のまま" tcp "$NS_SEG" - "$SEG_ROUTER_ADDR" 8093
kill "$DNSMASQ_PID" 2>/dev/null; wait "$DNSMASQ_PID" 2>/dev/null
unset NET_SVC NET_SEG_SERVICES

# ------------------------------------------------------------------------
echo "[6] xdp = false（セグメントは通常経路）"
stop_run
net_down >"$TMP/down1.log" 2>&1 || ng "net down" "$(cat "$TMP/down1.log")"
export NET_SEG_XDP=false
net_up xdp >"$TMP/up2.log" 2>&1 || ng "net up（xdp = false）" "$(cat "$TMP/up2.log")"
start_run
! xdp_on "$ROUTER_SEG_IF" && xdp_on "$ROUTER_LAN_IF" && ok "lan_ingress は家の LAN の IF だけに載る" || ng "XDP の載せ先" "$(R ip -o link show "$ROUTER_SEG_IF")"
nat0=$(xstat lan_nat)
seen=$(udp "$NS_SEG" "$SEG_FAR_ADDR" "$INET_HOST_ADDR" 7077)
port=${seen##*:}
[ "${seen%%:*}" = "$CE_IPV4" ] && [ "$(xstat lan_nat)" = "$nat0" ] && [ "$port" -ge "$((15 * 4096 + CE_PSID * 16))" ] && ok "セグメントの通信は通常経路で出る（送信元 $seen は残したポート、lan_nat +0）" || ng "通常経路での転送" "seen=$seen lan_nat $nat0 -> $(xstat lan_nat)"
expect_ok "TCP・ping も通る" sh -c "ip netns exec $NS_SEG ping -c 1 -W 2 -I $SEG_FAR_ADDR $INET_HOST_ADDR"
expect_ok "家の LAN の端末は、XDP で通信できる" L ping -c 1 -W 2 "$INET_HOST_ADDR"
[ "$(xstat lan_nat)" -gt "$nat0" ] && ok "家の LAN の通信は XDP で転送されている" || ng "lan_nat が増えない"

# ------------------------------------------------------------------------
echo "[7] internet = false"
stop_run
net_down >"$TMP/down2.log" 2>&1 || ng "net down" "$(cat "$TMP/down2.log")"
unset NET_SEG_XDP; export NET_SEG_INTERNET=false
net_up xdp >"$TMP/up3.log" 2>&1 || ng "net up（internet = false）" "$(cat "$TMP/up3.log")"
start_run
! xdp_on "$ROUTER_SEG_IF" && ! R ip rule | grep -q "iif $ROUTER_SEG_IF" && ok "セグメントの IF には、XDP も ip rule も入らない" || ng "internet = false の設定" "$(R ip rule)"
expect_fail "セグメントからインターネットへは出られない（ping）" S ping -c 1 -W 1 -I "$SEG_FAR_ADDR" "$INET_HOST_ADDR"
expect_fail "セグメントからインターネットへは出られない（TCP）" tcp "$NS_SEG" "$SEG_FAR_ADDR" "$INET_HOST_ADDR" 8088
expect_ok "セグメント間の許可は変わらない（TCP 8091）" tcp "$NS_SEG" "$SEG_FAR_ADDR" "$LAN_HOST_ADDR" 8091
expect_ok "家の LAN の端末は、インターネットへ出られる" L ping -c 1 -W 2 "$INET_HOST_ADDR"

# ------------------------------------------------------------------------
echo "[8] net down"
stop_run
if net_down >"$TMP/down3.log" 2>&1; then
    testbed_settle # 比較の前に、リンクの復帰を待つ
    snapshot "$TMP/s1"
    if diff "$TMP/s0" "$TMP/s1" >"$TMP/diff.log"; then ok "net down で、net up の前の状態に戻る"; else ng "net down の後の状態が違う" "$(head -20 "$TMP/diff.log")"; fi
else ng "net down" "$(cat "$TMP/down3.log")"; fi

echo
echo "結果: PASS $PASS / FAIL $FAIL"
testbed_finish "$PASS" "$FAIL" 49
