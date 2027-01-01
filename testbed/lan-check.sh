#!/usr/bin/env bash
# LAN 側のサービス（dnsmasq：DHCP・DNS の中継・RA、chrony：時刻）の確認。
#
# 前提：MAPEX_NET=1 testbed/up.sh で作った testbed。dnsmasq・chronyd・dhcpcd が要る。
# 構成：router で、mapex が生成した設定で dnsmasq を動かす（unit と同じコマンド。systemd は使わない）。
#       時刻は、実機ではディストリビューションの chrony.service に、mapex net up が設定の断片を足す形。testbed では、
#       断片を testbed 用の場所に置かせ、それを読む確認用の chronyd を router の名前空間で動かす（ホストの chrony と
#       /etc/chrony は変更しない。chrony.service の起動し直しは、ここでは確認できない）。
#       LAN の端末（mx-lan）は、dhcpcd で DHCP と RA を受け取る。上流の DNS は、mx-inet の試験用のサーバー
#       （IPv6。DHCPv6 で受け取った値に当たるものを mapex prefix set --dns で渡す）。
# 確認すること：
#   [1] 既定の設定ではサービスは無効。有効にした設定から、dnsmasq の設定ファイルと chrony の設定の断片を生成する
#   [1b] プレフィックスを受け取る前（再起動の直後に当たる）：DHCP は配る、DNS は拒否をすぐ返す、RA は出ない。
#        受け取ると、dnsmasq を起動し直さずに、DNS の上流と RA が入る
#   [2] 端末が、DHCP でアドレス・既定の経路・DNS・NTP を、RA でアドレス・既定の経路・DNS を受け取る
#   [3] 端末から、IPv4・IPv6 の両方で、名前解決と通信ができる（XDP を載せた状態）
#   [4] 時刻：LAN 側からは NTP の応答がある
#   [5] WAN 側・管理用の側から、DNS・DHCP・NTP に届かない
#   [6] プレフィックスの変更・解放に、RA と DNS の上流が追従する
#   [7] net down で、chrony の設定の断片が消える
# 終了時は、up.sh の直後と同じ状態（net up fallback、端末は固定のアドレス）に戻す。
set -uo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib/common.sh"
require_linux_root
testbed_begin use
net_mode || die "MAPEX_NET=1 testbed/up.sh で作った testbed で実行してください"
[ -x "$MAPEX_BIN" ] || die "mapex のバイナリがありません: $MAPEX_BIN"
for c in dnsmasq chronyd dhcpcd; do command -v "$c" >/dev/null || die "$c がありません"; done
dhcpcd_running && die "dhcpcd が既に動いています（この確認は、ほかの dhcpcd が無い状態で行う）"
eval "$(mapcalc "$CE_PREFIX" CE_)"

PASS=0; FAIL=0
ok() { PASS=$((PASS + 1)); echo "  PASS $1"; }
ng() { FAIL=$((FAIL + 1)); echo "  FAIL $1"; [ -n "${2:-}" ] && echo "$2" | sed 's/^/       /'; }
R() { nsx "$NS_ROUTER" "$@"; }
L() { nsx "$NS_LAN" "$@"; }
M() { nsx "$NS_ROUTER" "$MAPEX_BIN" "$@"; }
PROBE="$TESTBED_DIR/tools/lanprobe.py"
TMP=$(mktemp -d /tmp/mapex-lan-check.XXXX)
chmod 755 "$TMP"
PIDS=()
LAN_PHYS=0; WAN_PHYS=0
is_phys "$NS_ROUTER" "$ROUTER_LAN_IF" && LAN_PHYS=1
is_phys "$NS_ROUTER" "$ROUTER_WAN_IF" && WAN_PHYS=1

v6() { python3 -c 'import ipaddress, sys
n = ipaddress.ip_network(sys.argv[1])
print(ipaddress.ip_address(int(n.network_address) + (int(sys.argv[2]) << 64) + int(sys.argv[3], 16)))' "$@"; }
LAN6_NET=$(v6 "$CE_PREFIX" "$LAN6_SUBNET_ID" 0)
ROUTER6=$(v6 "$CE_PREFIX" "$LAN6_SUBNET_ID" 1)
NEW_PREFIX=${BR_EXTRA_CE_PREFIXES%% *}
NEW_LAN6_NET=$(v6 "$NEW_PREFIX" "$LAN6_SUBNET_ID" 0)
NEW_ROUTER6=$(v6 "$NEW_PREFIX" "$LAN6_SUBNET_ID" 1)
LAN3=${ROUTER_LAN_ADDR%.*}
# 試験用の名前と、上流の DNS サーバー（1 つ目は mx-inet、2 つ目は mx-br。2 つ目は、プレフィックスの変更のときに切り替える先）
NAME=www.mapex-test.example
# 上流がプライベートアドレス（LAN の中のアドレス）を答える名前と、127.0.0.1 を答える名前（DNS リバインディングの対策の確認）
REBIND_NAME=rebind.rebind-test.example
LOCALHOST_NAME=blocked.rebind-test.example
# 例外のドメイン（[dns] rebind_ok）の名前：プライベートアドレスの応答も返す
REBIND_OK_NAME=nas.mapex-test.example
DNS_UP=$INET6_HOST_ADDR
DNS_UP2=$BR_INET6_ADDR
P() { M prefix "$@" --config "$NET_CONFIG" --net-state "$NET_STATE"; }

# サービスのファイルを消す。chronyd のディレクトリを SVC_DIR の外（ホストの chrony と共用の場所）にした場合は、
# このスクリプトが作ったファイルだけを消し、ディレクトリは残す
CHRONY_FILES="mapex-testbed.conf mapex-testbed-fragment.conf mapex-testbed.pid mapex-testbed.sock"
svc_clean() {
    case "$SVC_CHRONY_DIR" in
        "$SVC_DIR"/*) ;;
        *) for f in $CHRONY_FILES; do rm -f "$SVC_CHRONY_DIR/$f"; done ;;
    esac
    case "$SVC_CHRONY_DRIFT" in "$SVC_DIR"/*) ;; *) rm -f "$SVC_CHRONY_DRIFT" ;; esac
    rm -rf "$SVC_DIR"
}
case "$SVC_CHRONY_DIR" in "$SVC_DIR"/*) ;; *)
    for f in $CHRONY_FILES; do
        [ -e "$SVC_CHRONY_DIR/$f" ] && die "$SVC_CHRONY_DIR/$f が既にあります（前回の確認の残り。内容を確認して消してください）"
    done ;;
esac

cleanup() {
    kill "${PIDS[@]}" 2>/dev/null
    wait "${PIDS[@]}" 2>/dev/null
    # 端末を、up.sh の直後の状態（固定のアドレス）に戻す
    L ip addr flush dev "$LAN_HOST_IF" scope global 2>/dev/null
    L ip -6 route flush dev "$LAN_HOST_IF" proto ra 2>/dev/null
    L ip addr add "$LAN_HOST_ADDR/$LAN_PLEN" dev "$LAN_HOST_IF" 2>/dev/null
    L ip route replace default via "$ROUTER_LAN_ADDR" 2>/dev/null
    [ "$LAN_PHYS" = 1 ] || L ethtool -K "$LAN_HOST_IF" tx on >/dev/null 2>&1
    nsx "$NS_INET" ethtool -K "$INET_HOST_IF" tx on >/dev/null 2>&1
    nsx "$NS_NGN" ip -6 route del "$NEW_PREFIX" 2>/dev/null
    net_down >/dev/null 2>&1
    rm -f "$NET_PREFIX_STATE"
    svc_clean
    R ip link del "$ROUTER_SEG_IF" 2>/dev/null
    NET_LAN6=0 NET_SVC=0 NET_PD=0 NET_SEG=0 NET_RESOLVED=0 net_up fallback >/dev/null 2>&1 || echo "警告: net up fallback に失敗しました" >&2
    rm -rf "$TMP"
    testbed_exit_guard
}
trap cleanup EXIT
wait_for() { local n=$(($1 * 5)) i; shift; for ((i = 0; i < n; i++)); do "$@" >/dev/null 2>&1 && return 0; sleep 0.2; done; return 1; }
expect_ok() { local d=$1; shift; if "$@" >"$TMP/cmd.log" 2>&1; then ok "$d"; else ng "$d" "$(tail -3 "$TMP/cmd.log")"; fi; }
expect_fail() { local d=$1; shift; if "$@" >/dev/null 2>&1; then ng "$d（通ってしまった）"; else ok "$d"; fi; }
fw_counter() { R nft list counter inet mapex_fw "$1" 2>/dev/null | awk '/packets/ {print $2}'; }
xstat() { M stats 2>/dev/null | awk -v k="$1" '$1 == k {print $2}'; }
has_line() { grep -qxF -- "$2" "$1"; }
# unit のファイルからコマンドを取り出し、パスを testbed のものに置き換える：unit_cmd <unit> <ExecStartPre|ExecStart|ExecCondition>
UNITS="$TESTBED_DIR/../crates/mapex/systemd"
unit_cmd() {
    sed -n "s/^$2=//p" "$UNITS/$1" | sed -e "s|/usr/local/bin/mapex|$MAPEX_BIN|g" -e "s|/etc/mapex/mapex.toml|$NET_CONFIG|g" \
        -e "s|/run/mapex-dnsmasq|$SVC_DIR/dnsmasq|g"
}

# ------------------------------------------------------------------------
echo "[1] 設定の生成"
# 既定の設定（up.sh の直後）では、サービスは無効
M svc needed all --config "$NET_CONFIG" && ng "既定の設定で、サービスが必要と判定された" || ok "既定の設定では、サービスは無効（svc needed が 1 を返す）"
R $(unit_cmd mapex-dnsmasq.service ExecCondition); rc1=$?
[ "$rc1" = 1 ] && ok "既定の設定では、unit の ExecCondition が 1 を返す（unit は起動しない）" || ng "ExecCondition（既定の設定）" "dnsmasq=$rc1"
M net plan --config "$NET_CONFIG" 2>&1 | grep -q "binddevice\|chrony" && ng "既定の設定の net plan に、chrony の断片がある" || ok "既定の設定では、net up は chrony の設定の断片を置かない"
M svc needed dnsmasq --config /nonexistent.toml 2>/dev/null; [ $? = 255 ] && ok "設定を読めない場合、svc needed は 255 を返す（unit は失敗になる）" || ng "svc needed（設定の誤り）"
M svc plan --config "$NET_CONFIG" 2>&1 | grep -q "すべて無効" && ok "既定の設定では、生成するファイルは無い" || ng "svc plan（既定の設定）" "$(M svc plan --config "$NET_CONFIG" 2>&1 | head -5)"
net_down >"$TMP/down0.log" 2>&1 || ng "最初の net down" "$(cat "$TMP/down0.log")"
rm -f "$NET_PREFIX_STATE"; svc_clean
export NET_LAN6=1 NET_SVC=1 NET_PD=1 NET_RESOLVED=1
# systemd-resolved の断片の置き場所は作らない（Ubuntu 24.04 には、既定では /etc/systemd/resolved.conf.d が無い。net up が作る）
[ ! -e "$(dirname "$SVC_RESOLVED_FRAGMENT")" ] || rmdir "$(dirname "$SVC_RESOLVED_FRAGMENT")"
# 確認用の chronyd のディレクトリ（net up が断片を置く場所）。SVC_DIR の中なら、ここで作る
case "$SVC_CHRONY_DIR" in "$SVC_DIR"/*) mkdir -p "$SVC_CHRONY_DIR"; chown _chrony "$SVC_CHRONY_DIR"; chmod 750 "$SVC_CHRONY_DIR" ;; esac
if net_up xdp >"$TMP/up.log" 2>&1; then ok "net up（[lan_ipv6]・[dhcp]・[dns]・[ntp] を有効にした設定）"; else ng "net up" "$(cat "$TMP/up.log")"; fi
M svc needed dnsmasq --config "$NET_CONFIG" && ok "svc needed dnsmasq が 0 を返す" || ng "svc needed"
frag=$(grep -v '^#' "$SVC_CHRONY_FRAGMENT" 2>&1 | tr '\n' ';')
[ "$frag" = "server $INET_HOST_ADDR iburst;binddevice $ROUTER_LAN_IF;allow $LAN3.0/$LAN_PLEN;allow ::/0;local stratum 10;" ] && ok "net up が chrony の設定の断片を置く（上流の追加、LAN の IF だけの待ち受け、応答する相手は LAN のネットワークと、LAN の IF の IPv6）" || ng "chrony の断片" "$frag"
rfrag=$(grep -v '^#' "$SVC_RESOLVED_FRAGMENT" 2>&1 | tr '\n' ';')
[ "$rfrag" = "[Resolve];DNS=$ROUTER_LAN_ADDR;Domains=~.;" ] && ok "net up が systemd-resolved の設定の断片を置く（置き場所のディレクトリが無ければ作る。[dns] use_for_router。上流は自分の DNS の中継、Domains=~.）" || ng "systemd-resolved の断片" "$rfrag"
M svc plan --config "$NET_CONFIG" >"$TMP/plan.log" 2>&1
[ ! -e "$SVC_DIR/dnsmasq" ] && grep -q "^dhcp-range=$LAN3.100,$LAN3.150,255.255.255.0,600s" "$TMP/plan.log" && ok "svc plan は内容を表示し、何も書かない" || ng "svc plan" "$(head -20 "$TMP/plan.log")"
# 試験用の上流の DNS サーバー（mx-inet と mx-br）
ip netns exec "$NS_INET" python3 "$PROBE" dns-serve "$DNS_UP" "$NAME=A:$INET_HOST_ADDR" "$NAME=AAAA:$INET6_HOST_ADDR" \
    "$REBIND_NAME=A:$LAN3.77" "$LOCALHOST_NAME=A:127.0.0.1" "$REBIND_OK_NAME=A:$LAN3.78" >"$TMP/dns1.log" 2>&1 & PIDS+=($!)
ip netns exec "$NS_BR" python3 "$PROBE" dns-serve "$DNS_UP2" "$NAME=A:$INET_HOST_ADDR" "$NAME=AAAA:$INET6_HOST_ADDR" >"$TMP/dns2.log" 2>&1 & PIDS+=($!)
ip netns exec "$NS_INET" python3 "$TESTBED_DIR/tools/v6probe.py" serve 8090 >"$TMP/srv-inet.log" 2>&1 & PIDS+=($!)
ip netns exec "$NS_INET" python3 -m http.server 8088 --bind "$INET_HOST_ADDR" >/dev/null 2>&1 & PIDS+=($!)
nsx "$NS_NGN" ip -6 route add "$NEW_PREFIX" via "$ROUTER_WAN_LL" dev "$NGN_CE_IF"
# verify.sh --xdp と同じ準備
[ "$LAN_PHYS" = 1 ] || L ethtool -K "$LAN_HOST_IF" tx off >/dev/null
nsx "$NS_INET" ethtool -K "$INET_HOST_IF" tx off >/dev/null
if [ "$LAN_PHYS" != 1 ]; then ip netns exec "$NS_LAN" "$MAPEX_BIN" dummy --iface "$LAN_HOST_IF" >"$TMP/dummy-lan.log" 2>&1 & PIDS+=($!); fi
if [ "$WAN_PHYS" != 1 ]; then ip netns exec "$NS_NGN" "$MAPEX_BIN" dummy --iface "$NGN_CE_IF" >"$TMP/dummy-ngn.log" 2>&1 & PIDS+=($!); fi
ip netns exec "$NS_ROUTER" "$MAPEX_BIN" run --config "$NET_CONFIG" --net-state "$NET_STATE" >"$TMP/mapex.log" 2>&1 & PIDS+=($!)
xdp_on() { R ip -o link show "$1" | grep -q ' xdp'; }
wait_for 15 xdp_on "$ROUTER_LAN_IF" && wait_for 15 xdp_on "$ROUTER_WAN_IF" || die "mapex を起動できません: $(cat "$TMP/mapex.log")"
wait_carrier "$NS_ROUTER" "$ROUTER_LAN_IF" 30; wait_carrier "$NS_ROUTER" "$ROUTER_WAN_IF" 30
# unit（mapex-dnsmasq）の ExecCondition・ExecStartPre・ExecStart のコマンドを、そのまま実行する
if R $(unit_cmd mapex-dnsmasq.service ExecCondition) && R $(unit_cmd mapex-dnsmasq.service ExecStartPre) >"$TMP/gen.log" 2>&1; then
    ok "unit の ExecCondition・ExecStartPre（svc needed・svc gen）"
else ng "svc gen" "$(cat "$TMP/gen.log")"; fi
if R $(unit_cmd mapex-dnsmasq.service ExecStart) --test >"$TMP/dnsmasq-test.log" 2>&1; then ok "dnsmasq が、生成した設定を受け付ける（--test）"; else ng "dnsmasq --test" "$(cat "$TMP/dnsmasq-test.log")"; fi
# ホストの systemd-resolved に当たる待ち受け（ループバックの 53 番。UDP と TCP）を先に置く。dnsmasq が、これと重ならずに起動することを見る
ip netns exec "$NS_ROUTER" python3 -c 'import socket, time
u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); u.bind(("127.0.0.53", 53))
t = socket.socket(); t.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); t.bind(("127.0.0.53", 53)); t.listen(1)
print("ready", flush=True)
time.sleep(3600)' >"$TMP/stub.log" 2>&1 & PIDS+=($!); STUB_PID=$!
wait_for 5 grep -q ready "$TMP/stub.log" || die "ループバックの 53 番の待ち受けを置けない: $(cat "$TMP/stub.log")"
ip netns exec "$NS_ROUTER" $(unit_cmd mapex-dnsmasq.service ExecStart) >"$TMP/dnsmasq.log" 2>&1 & PIDS+=($!); DNSMASQ_PID=$!
# -x：時計を変更しない（testbed は、ホストやコンテナの時計に触れない）
# 確認用の chronyd：testbed 用の最小の設定が、net up の置いた断片を読む（実機では、既定の chrony.conf の confdir が読む）
cat >"$SVC_CHRONY_DIR/mapex-testbed.conf" <<EOF
driftfile $SVC_CHRONY_DRIFT
pidfile $SVC_CHRONY_DIR/mapex-testbed.pid
bindcmdaddress $SVC_CHRONY_DIR/mapex-testbed.sock
cmdport 0
include $SVC_CHRONY_FRAGMENT
EOF
ip netns exec "$NS_ROUTER" chronyd -d -x -f "$SVC_CHRONY_DIR/mapex-testbed.conf" >"$TMP/chrony.log" 2>&1 & PIDS+=($!); CHRONY_PID=$!
wait_for 5 test -s "$SVC_DIR/dnsmasq/dnsmasq.pid"
sleep 1
if kill -0 "$DNSMASQ_PID" 2>/dev/null && kill -0 "$CHRONY_PID" 2>/dev/null; then ok "dnsmasq と chronyd が起動する"; else ng "起動" "$(tail -5 "$TMP/dnsmasq.log" "$TMP/chrony.log")"; fi
[ "$(ps -o user= -p "$DNSMASQ_PID" | tr -d ' ')" = dnsmasq ] && [ "$(ps -o user= -p "$CHRONY_PID" | tr -d ' ')" = _chrony ] && ok "どちらも、起動後は専用のユーザーで動く" || ng "実行ユーザー" "$(ps -o user=,args= -p "$DNSMASQ_PID" -p "$CHRONY_PID")"

# ------------------------------------------------------------------------
echo "[1b] プレフィックスを受け取る前（再起動の直後に当たる。dnsmasq は、プレフィックスより先に起動する）"
# 端末の固定のアドレスを外し、dhcpcd に任せる。resolv.conf は変更させない（名前空間でファイルを共有しているため）
L ip addr flush dev "$LAN_HOST_IF" scope global
cat >"$TMP/lan-hook" <<EOF
#!/bin/sh
env | grep -E '^(reason|interface|new_|nd[0-9])' | sort >"$TMP/lan-env.\$reason.\$\$"
cp "$TMP/lan-env.\$reason.\$\$" "$TMP/lan-env.\$reason"
EOF
chmod 755 "$TMP/lan-hook"
cat >"$TMP/lan-dhcpcd.conf" <<EOF
allowinterfaces $LAN_HOST_IF
nohook resolv.conf, hostname
# DHCP で名前を送る（ルーターの DNS が、LAN の端末の名前を答えることの確認に使う）
hostname lanhost
script $TMP/lan-hook
noipv4ll
slaac hwaddr
option domain_name_servers, domain_name, ntp_servers
interface $LAN_HOST_IF
  ipv6rs
EOF
ip netns exec "$NS_LAN" dhcpcd -B -f "$TMP/lan-dhcpcd.conf" "$LAN_HOST_IF" >"$TMP/lan-dhcpcd.log" 2>&1 & PIDS+=($!)
lan4() { L ip -4 -o addr show dev "$LAN_HOST_IF" scope global | awk '{print $4}' | head -1; }
lan6() { L ip -6 -o addr show dev "$LAN_HOST_IF" scope global | awk '{print $4}' | grep "^${1%::}:" | head -1; }
got4() { [ -n "$(lan4)" ]; }
got6() { [ -n "$(lan6 "$LAN6_NET")" ]; }
! grep -q '^server=' "$SVC_DIR/dnsmasq/servers" && ok "取得の前：DNS の上流の一覧は空" || ng "取得の前の上流" "$(cat "$SVC_DIR/dnsmasq/servers" 2>&1)"
wait_for 20 got4 && ok "取得の前：端末は DHCP でアドレスを受け取る（$(lan4)）" || ng "取得の前の DHCP" "$(tail -5 "$TMP/lan-dhcpcd.log" "$TMP/dnsmasq.log")"
t0=$(date +%s%N)
r=$(L python3 "$PROBE" dns "$ROUTER_LAN_ADDR" "$NAME" A 2>&1); rc=$?
ms=$(( ($(date +%s%N) - t0) / 1000000 ))
[ "$rc" != 0 ] && echo "$r" | grep -q 'rcode=5' && [ "$ms" -lt 1000 ] && ok "取得の前：DNS は、上流が無いので拒否（REFUSED）をすぐに返す（$ms ミリ秒。応答を待たせない）" || ng "取得の前の DNS" "rc=$rc $r（$ms ミリ秒）"
sleep 4 # RA の要求（RS）への応答を待つ時間
no6() { [ -z "$(L ip -6 -o addr show dev "$LAN_HOST_IF" scope global)" ] && [ -z "$(L ip -6 route show default)" ]; }
no6 && ok "取得の前：RA は出ない（端末は IPv6 のアドレスも既定の経路も作らない）" || ng "取得の前の RA" "$(L ip -6 addr show dev "$LAN_HOST_IF" scope global; L ip -6 route show default)"
# プレフィックスの取得に当たる操作（DNS サーバーの値を含む）。dnsmasq は起動し直さない
P set "$CE_PREFIX" --valid-secs 3600 --dns "$DNS_UP" >"$TMP/set1.log" 2>&1 || ng "prefix set" "$(cat "$TMP/set1.log")"
has_line "$SVC_DIR/dnsmasq/servers" "server=$DNS_UP" && kill -0 "$DNSMASQ_PID" 2>/dev/null && ok "取得の後：DNS の上流は、DHCPv6 で受け取った値（$DNS_UP）になる（dnsmasq は起動し直さない）" || ng "DNS の上流" "$(cat "$SVC_DIR/dnsmasq/servers" 2>&1)"

# ------------------------------------------------------------------------
echo "[2] 端末が DHCP と RA で設定を受け取る"
wait_for 20 got4; wait_for 20 got6; sleep 1
a4=$(lan4); last=${a4%/*}; last=${last##*.}
[ "${a4%.*}" = "$LAN3" ] && [ "${a4#*/}" = "$LAN_PLEN" ] && [ "${last:-0}" -ge 100 ] && [ "${last:-0}" -le 150 ] && ok "DHCP：端末のアドレスは範囲の中（$a4）" || ng "DHCP のアドレス" "addr=$a4 $(tail -5 "$TMP/lan-dhcpcd.log")"
L ip route show default | grep -q "via $ROUTER_LAN_ADDR " && ok "DHCP：既定の経路は $ROUTER_LAN_ADDR" || ng "DHCP の既定の経路" "$(L ip route)"
ENV4=$(cat "$TMP"/lan-env.BOUND 2>/dev/null)
echo "$ENV4" | grep -qx "new_domain_name_servers='\?$ROUTER_LAN_ADDR'\?" && ok "DHCP：DNS サーバーは $ROUTER_LAN_ADDR" || ng "DHCP の DNS" "$ENV4"
echo "$ENV4" | grep -qx "new_ntp_servers='\?$ROUTER_LAN_ADDR'\?" && echo "$ENV4" | grep -qx "new_domain_name='\?lan'\?" && echo "$ENV4" | grep -qx "new_dhcp_lease_time='\?600'\?" && ok "DHCP：NTP サーバー、ドメイン名、リース時間（600 秒）" || ng "DHCP のオプション" "$ENV4"
grep -q "${a4%/*}" "$SVC_DIR/dnsmasq/leases" && ok "リースのファイルに記録される" || ng "リースのファイル" "$(cat "$SVC_DIR/dnsmasq/leases" 2>&1)"
a6=$(lan6 "$LAN6_NET")
[ -n "$a6" ] && [ "${a6#*/}" = 64 ] && ok "RA：端末が LAN の /64 のアドレスを作る（$a6）" || ng "RA のアドレス" "$(L ip -6 addr show dev "$LAN_HOST_IF"; tail -5 "$TMP/lan-dhcpcd.log")"
RLL=$(R ip -6 -o addr show dev "$ROUTER_LAN_IF" scope link | awk '{print $4}' | cut -d/ -f1)
L ip -6 route show default | grep -q "via $RLL " && ok "RA：既定の経路は、ルーターのリンクローカルアドレス" || ng "RA の既定の経路" "$(L ip -6 route show default) / router=$RLL"
# RA のフックは、アドレスが付いた少し後に実行される。記録が出るまで待つ
rdnss_first() { grep -q "^nd1_rdnss1_servers='\?$ROUTER6'\?$" "$TMP/lan-env.ROUTERADVERT"; }
wait_for 10 rdnss_first
ENV6=$(cat "$TMP"/lan-env.ROUTERADVERT 2>/dev/null)
echo "$ENV6" | grep -q "^nd1_rdnss1_servers='\?$ROUTER6'\?$" && ok "RA：DNS サーバー（RDNSS）は $ROUTER6" || ng "RA の DNS" "$ENV6"
# 53 番の待ち受け（UDP・TCP）を、プロセスごとに見る。dnsmasq は LAN の IF のアドレスだけ。ループバックは、先に置いた待ち受けのまま
R ss -lntuHp | awk '$5 ~ /:53$/ {print $1, $5, $NF}' | sort >"$TMP/listen53-all.txt"
grep dnsmasq "$TMP/listen53-all.txt" | awk '{print $2}' | sort -u >"$TMP/listen53.txt"
if grep -q "^$ROUTER_LAN_ADDR%$ROUTER_LAN_IF:53\$\|^$ROUTER_LAN_ADDR:53\$" "$TMP/listen53.txt" && ! grep -q "^0.0.0.0\|^\[::\]\|^\*\|127.0.0\|\[::1\]" "$TMP/listen53.txt" &&
    [ "$(grep -c '127.0.0.53:53 .*python' "$TMP/listen53-all.txt")" = 2 ] && [ "$(grep -c '127.0.0' "$TMP/listen53-all.txt")" = 2 ] && kill -0 "$STUB_PID" 2>/dev/null; then
    ok "DNS の待ち受けは、LAN の IF のアドレスだけ（$(tr '\n' ' ' <"$TMP/listen53.txt")）。ループバックの 53 番（systemd-resolved に当たる待ち受け）とは重ならない"
else ng "DNS の待ち受け" "$(cat "$TMP/listen53-all.txt")"; fi

# ------------------------------------------------------------------------
echo "[3] 名前解決と通信（IPv4・IPv6）"
# XDP を載せた直後の学習が済むまで
for _ in 1 2 3 4 5 6; do L ping -c 1 -W 2 "$INET_HOST_ADDR" >/dev/null 2>&1 && L ping -6 -c 1 -W 2 "$INET6_HOST_ADDR" >/dev/null 2>&1 && break; done
r4a=$(L python3 "$PROBE" dns "$ROUTER_LAN_ADDR" "$NAME" A 2>&1)
r4q=$(L python3 "$PROBE" dns "$ROUTER_LAN_ADDR" "$NAME" AAAA 2>&1)
[ "$r4a" = "$INET_HOST_ADDR" ] && [ "$r4q" = "$INET6_HOST_ADDR" ] && ok "IPv4 で受け取った DNS サーバーで、A・AAAA を解決できる" || ng "名前解決（IPv4 のサーバー）" "A=$r4a AAAA=$r4q $(tail -5 "$TMP/dnsmasq.log")"
r6a=$(L python3 "$PROBE" dns "$ROUTER6" "$NAME" A 2>&1)
r6q=$(L python3 "$PROBE" dns "$ROUTER6" "$NAME" AAAA 2>&1)
[ "$r6a" = "$INET_HOST_ADDR" ] && [ "$r6q" = "$INET6_HOST_ADDR" ] && ok "RA で受け取った DNS サーバーで、A・AAAA を解決できる" || ng "名前解決（IPv6 のサーバー）" "A=$r6a AAAA=$r6q"
rr=$(R python3 "$PROBE" dns "$ROUTER_LAN_ADDR" "$NAME" A 2>&1)
[ "$rr" = "$INET_HOST_ADDR" ] && ok "ルーター自身からも、LAN 側のアドレスの DNS で名前解決できる" || ng "ルーター自身からの名前解決" "$rr"
grep -q "query from $CE_ADDR $NAME A" "$TMP/dns1.log" && ok "上流へのクエリの送信元は CE アドレス（$CE_ADDR）" || ng "上流へのクエリ" "$(cat "$TMP/dns1.log")"
expect_fail "知らない名前は解決できない" L python3 "$PROBE" dns "$ROUTER_LAN_ADDR" "nonexistent.example" A
# DNS リバインディングの対策（stop-dns-rebind）：上流が LAN の中のアドレスを答えた応答は、端末に返さない
rb=$(L python3 "$PROBE" dns "$ROUTER_LAN_ADDR" "$REBIND_NAME" A 2>&1); rbrc=$?
[ "$rbrc" != 0 ] && ! echo "$rb" | grep -q "$LAN3.77" && grep -q "query from .* $REBIND_NAME A" "$TMP/dns1.log" &&
    ok "上流がプライベートアドレスを答えた名前は、端末に返さない（上流へのクエリは届いている）" || ng "DNS リバインディングの対策" "rc=$rbrc $rb $(grep -c "$REBIND_NAME" "$TMP/dns1.log")"
rb=$(L python3 "$PROBE" dns "$ROUTER_LAN_ADDR" "$LOCALHOST_NAME" A 2>&1)
[ "$rb" = 127.0.0.1 ] && ok "127.0.0.1 を答える応答は通す（rebind-localhost-ok）" || ng "127.0.0.1 の応答" "$rb"
rb=$(L python3 "$PROBE" dns "$ROUTER_LAN_ADDR" lanhost.lan A 2>&1)
[ -n "$rb" ] && [ "$rb" = "$(lan4 | cut -d/ -f1)" ] && ok "LAN の端末の名前（DHCP で受け取った名前＋ドメイン）は、プライベートアドレスでも答える（lanhost.lan → $rb）" || ng "LAN の端末の名前" "$rb / $(cat "$SVC_DIR/dnsmasq/leases" 2>&1)"
rb=$(L python3 "$PROBE" dns "$ROUTER_LAN_ADDR" "$REBIND_OK_NAME" A 2>&1)
[ "$rb" = "$LAN3.78" ] && ok "例外にしたドメイン（[dns] rebind_ok）は、プライベートアドレスの応答も返す" || ng "rebind_ok" "$rb"
nat=$(xstat lan_nat)
expect_ok "解決した IPv4 アドレスへ ping" L ping -c 2 -W 2 "$r4a"
expect_ok "解決した IPv4 アドレスへ TCP" L python3 -c 'import socket, sys
socket.create_connection((sys.argv[1], 8088), timeout=3).close()' "$r4a"
[ "$(xstat lan_nat)" -gt "$nat" ] && ok "IPv4 は XDP で転送されている（lan_nat が増えた）" || ng "lan_nat が増えない"
expect_ok "解決した IPv6 アドレスへ ping" L ping -6 -c 2 -W 2 "$r6q"
expect_ok "解決した IPv6 アドレスへ TCP・UDP" sh -c "ip netns exec $NS_LAN python3 $TESTBED_DIR/tools/v6probe.py tcp $r6q 8090 && ip netns exec $NS_LAN python3 $TESTBED_DIR/tools/v6probe.py udp $r6q 8090"
[ "$(xstat lan_drop_race)" = 0 ] && [ -z "$(M stats | awk '$1 ~ /^lan_drop/ && $2 > 0')" ] && ok "DHCP・DNS のパケットを XDP が破棄していない（lan_drop_* は 0）" || ng "XDP の破棄" "$(M stats | awk '$1 ~ /drop/ && $2 > 0')"

# ------------------------------------------------------------------------
echo "[4] 時刻"
r=$(L python3 "$PROBE" ntp "$ROUTER_LAN_ADDR" 2>&1) && ok "LAN 側（IPv4）から NTP の応答がある（$r）" || ng "NTP（IPv4）" "$r $(tail -3 "$TMP/chrony.log")"
r=$(L python3 "$PROBE" ntp "$ROUTER6" 2>&1) && ok "LAN 側（IPv6）から NTP の応答がある（$r）" || ng "NTP（IPv6）" "$r"
R ss -lnuH | awk '$4 ~ /:123$/ {print $4}' | sort >"$TMP/listen123.txt"
[ -s "$TMP/listen123.txt" ] && ! grep -qv "%$ROUTER_LAN_IF:123\$" "$TMP/listen123.txt" && ok "NTP の待ち受けは、LAN の IF に限られる（$(tr '\n' ' ' <"$TMP/listen123.txt")）" || ng "NTP の待ち受け" "$(cat "$TMP/listen123.txt")"

# ------------------------------------------------------------------------
echo "[5] WAN 側・管理用の側からは届かない"
w0=$(fw_counter wan_dropped)
expect_fail "WAN 側（mx-inet）から CE アドレスの DNS へ" nsx "$NS_INET" python3 "$PROBE" dns "$CE_ADDR" "$NAME" A
expect_fail "WAN 側（mx-inet）から LAN 側のアドレス（$ROUTER6）の DNS へ" nsx "$NS_INET" python3 "$PROBE" dns "$ROUTER6" "$NAME" A
expect_fail "WAN 側（mx-inet）から CE アドレスの NTP へ" nsx "$NS_INET" python3 "$PROBE" ntp "$CE_ADDR"
expect_fail "WAN 側（mx-ngn）から、リンクローカルアドレスの DNS へ" nsx "$NS_NGN" python3 "$PROBE" dns "$ROUTER_WAN_LL%$NGN_CE_IF" "$NAME" A
w1=$(fw_counter wan_dropped)
[ "$((w1 - w0))" -ge 4 ] && ok "WAN 側で破棄している（wan_dropped +$((w1 - w0))）" || ng "wan_dropped" "$w0 -> $w1"
expect_fail "管理用の側から DNS へ" nsx "$NS_MGMT" python3 "$PROBE" dns "$ROUTER_MGMT_ADDR" "$NAME" A
expect_fail "管理用の側から NTP へ" nsx "$NS_MGMT" python3 "$PROBE" ntp "$ROUTER_MGMT_ADDR"
expect_fail "管理用の側からの DHCP の要求に、応答しない" nsx "$NS_MGMT" python3 "$PROBE" dhcp "$MGMT_HOST_IF"
expect_fail "WAN 側（mx-ngn）からの DHCP の要求に、応答しない" nsx "$NS_NGN" python3 "$PROBE" dhcp "$NGN_CE_IF"
grep -q "DHCPDISCOVER($ROUTER_MGMT_IF)\|DHCPDISCOVER($ROUTER_WAN_IF)" "$TMP/dnsmasq.log" && ng "dnsmasq が LAN 以外の IF の DHCP を扱った" "$(grep DHCPDISCOVER "$TMP/dnsmasq.log")" || ok "dnsmasq は、LAN 以外の IF の DHCP を扱っていない"
expect_ok "同じ確認用のツールで、LAN 側からは DNS の応答がある" L python3 "$PROBE" dns "$ROUTER_LAN_ADDR" "$NAME" A

# ------------------------------------------------------------------------
echo "[6] プレフィックスの変更・解放への追従"
q2=$(grep -c "query from" "$TMP/dns2.log")
P set "$NEW_PREFIX" --valid-secs 3600 --dns "$DNS_UP2" >"$TMP/set2.log" 2>&1 || ng "prefix set（変更）" "$(cat "$TMP/set2.log")"
grep -q "DNS の上流を更新した" "$TMP/set2.log" && has_line "$SVC_DIR/dnsmasq/servers" "server=$DNS_UP2" && ! grep -q "server=$DNS_UP\$" "$SVC_DIR/dnsmasq/servers" && ok "DNS の上流の一覧が、新しい値（$DNS_UP2）になる" || ng "DNS の上流の更新" "$(cat "$TMP/set2.log"; cat "$SVC_DIR/dnsmasq/servers")"
got6new() { [ -n "$(lan6 "$NEW_LAN6_NET")" ]; }
wait_for 30 got6new && ok "RA が追従し、端末が新しい /64 のアドレスを作る（$(lan6 "$NEW_LAN6_NET")）" || ng "新しいプレフィックスの RA" "$(L ip -6 addr show dev "$LAN_HOST_IF"; tail -5 "$TMP/dnsmasq.log")"
old_deprecated() { L ip -6 addr show dev "$LAN_HOST_IF" | grep -A1 " ${LAN6_NET%::}:" | grep -q "preferred_lft 0sec" || [ -z "$(lan6 "$LAN6_NET")" ]; }
old_state() { L ip -6 addr show dev "$LAN_HOST_IF" | grep -A1 " ${1%::}:" | grep -o "preferred_lft [0-9a-z]*" | head -1; }
wait_for 30 old_deprecated && ok "古い /64 のアドレスは、非推奨（preferred 0）になるか、消える（実際：$(s=$(old_state "$LAN6_NET"); echo "${s:-消えた}")）" || ng "古いプレフィックスの扱い" "$(L ip -6 addr show dev "$LAN_HOST_IF")"
rdnss_new() { grep -q "^nd1_rdnss1_servers='\?$NEW_ROUTER6'\?$" "$TMP/lan-env.ROUTERADVERT"; }
wait_for 20 rdnss_new && ok "RA の DNS サーバーも、新しい /64 のアドレス（$NEW_ROUTER6）になる" || ng "RA の DNS（変更後）" "$(grep rdnss "$TMP/lan-env.ROUTERADVERT")"
for _ in 1 2 3 4 5 6; do L ping -6 -c 1 -W 2 "$INET6_HOST_ADDR" >/dev/null 2>&1 && break; done
r=$(L python3 "$PROBE" dns "$NEW_ROUTER6" "$NAME" AAAA 2>&1)
[ "$r" = "$INET6_HOST_ADDR" ] && [ "$(grep -c "query from" "$TMP/dns2.log")" -gt "$q2" ] && ok "変更後も名前解決ができ、クエリは新しい上流へ届く" || ng "変更後の名前解決" "$r / $(tail -2 "$TMP/dns2.log")"
expect_ok "変更後も、IPv4（MAP-E）と IPv6 で通信できる" sh -c "ip netns exec $NS_LAN ping -c 2 -W 2 $INET_HOST_ADDR && ip netns exec $NS_LAN ping -6 -c 2 -W 2 $INET6_HOST_ADDR"
kill -0 "$DNSMASQ_PID" 2>/dev/null && ok "dnsmasq は起動し直していない（設定ファイルは作り直さない）" || ng "dnsmasq が止まった" "$(tail -5 "$TMP/dnsmasq.log")"
P clear >"$TMP/clear.log" 2>&1 || ng "prefix clear" "$(cat "$TMP/clear.log")"
! grep -q "^server=" "$SVC_DIR/dnsmasq/servers" && ok "解放：DNS の上流の一覧が空になる" || ng "解放の後の上流" "$(cat "$SVC_DIR/dnsmasq/servers")"
new_gone() { L ip -6 addr show dev "$LAN_HOST_IF" | grep -A1 " ${NEW_LAN6_NET%::}:" | grep -q "preferred_lft 0sec" || [ -z "$(lan6 "$NEW_LAN6_NET")" ]; }
wait_for 30 new_gone && ok "解放：端末のアドレスは、非推奨になるか、消える（実際：$(s=$(old_state "$NEW_LAN6_NET"); echo "${s:-消えた}")）" || ng "解放の後の端末のアドレス" "$(L ip -6 addr show dev "$LAN_HOST_IF")"
expect_ok "解放の後も、DHCP のアドレスでルーターと通信できる" L ping -c 1 -W 2 "$ROUTER_LAN_ADDR"

# ------------------------------------------------------------------------
echo "[7] net down"
kill "$CHRONY_PID" "$DNSMASQ_PID" 2>/dev/null; wait "$CHRONY_PID" "$DNSMASQ_PID" 2>/dev/null
if net_down >"$TMP/down1.log" 2>&1 && [ ! -e "$SVC_CHRONY_FRAGMENT" ]; then ok "net down で、chrony の設定の断片が消える"; else ng "net down の後の断片" "$(cat "$TMP/down1.log"; ls -l "$SVC_CHRONY_FRAGMENT" 2>&1)"; fi
[ ! -e "$SVC_RESOLVED_FRAGMENT" ] && ok "net down で、systemd-resolved の設定の断片も消える" || ng "net down の後の systemd-resolved の断片" "$(ls -l "$SVC_RESOLVED_FRAGMENT" 2>&1)"

# ------------------------------------------------------------------------
echo "[8] セグメントへ時刻を提供する構成（services = [\"ntp\"]。chrony の断片は待ち受けの IF を固定しない）"
# セグメントの IF は、確認用の dummy（届く範囲の確認には、家の LAN・WAN・管理用の側だけを使う。セグメントの側から
# 届くことは seg-check.sh）。chronyd は、net up が置き直した断片を読んで起動し直す。mapex run は動かしたままにする
R ip link add "$ROUTER_SEG_IF" type dummy
export NET_SEG=1 NET_SEG_XDP=false NET_SEG_SERVICES='"ntp"'
if net_up xdp >"$TMP/up-seg.log" 2>&1 && ! grep -q binddevice "$SVC_CHRONY_FRAGMENT" && ! grep -qx 'allow\|allow .*/0\|allow .*:.*' "$SVC_CHRONY_FRAGMENT" &&
    grep -qx "allow $LAN3.0/$LAN_PLEN" "$SVC_CHRONY_FRAGMENT" && grep -qx "allow ${SEG_ROUTER_ADDR%.*}.0/$SEG_PLEN" "$SVC_CHRONY_FRAGMENT"; then
    ip netns exec "$NS_ROUTER" chronyd -d -x -f "$SVC_CHRONY_DIR/mapex-testbed.conf" >"$TMP/chrony2.log" 2>&1 & PIDS+=($!); CHRONY_PID=$!
    listen_any() { R ss -lnuH | awk '$4 ~ /:123$/ {print $4}' | grep -qx '0.0.0.0:123\|\*:123\|\[::\]:123'; }
    wait_for 5 listen_any && ok "chronyd の待ち受けは、IF を固定しない（$(R ss -lnuH | awk '$4 ~ /:123$/ {print $4}' | tr '\n' ' ')）" || ng "chronyd の待ち受け（IF を固定しない）" "$(R ss -lnu; tail -5 "$TMP/chrony2.log")"
    ok "chrony の断片の allow は、家の LAN・セグメント・その先の静的経路の宛先だけ（$(grep '^allow' "$SVC_CHRONY_FRAGMENT" | tr '\n' ';')）"
    r=$(L python3 "$PROBE" ntp "$ROUTER_LAN_ADDR" 2>&1) && ok "家の LAN からは、NTP の応答がある（$r）" || ng "NTP（家の LAN）" "$r $(tail -3 "$TMP/chrony2.log")"
    # chronyd 自身の制限：nftables の制限を一時的に外しても、allow に無い相手（管理用の側）には応答しない
    R nft list table inet mapex_fw >"$TMP/fw.save"
    R nft flush chain inet mapex_fw input
    expect_fail "ルーター自身宛ての通信の制限が無くても、chronyd は allow に無い相手（管理用の側）に応答しない" nsx "$NS_MGMT" python3 "$PROBE" ntp "$ROUTER_MGMT_ADDR"
    expect_ok "（同じ状態で、家の LAN からは応答がある）" L python3 "$PROBE" ntp "$ROUTER_LAN_ADDR"
    R nft delete table inet mapex_fw; R nft -f "$TMP/fw.save" || ng "nftables の復元"
    m0=$(fw_counter mgmt_dropped); w0=$(fw_counter wan_dropped)
    expect_fail "管理用の側からは、NTP の応答が無い" nsx "$NS_MGMT" python3 "$PROBE" ntp "$ROUTER_MGMT_ADDR"
    expect_fail "WAN 側（mx-ngn）からは、NTP の応答が無い" nsx "$NS_NGN" python3 "$PROBE" ntp "$ROUTER_WAN_LL%$NGN_CE_IF"
    m1=$(fw_counter mgmt_dropped); w1=$(fw_counter wan_dropped)
    [ "$m1" -gt "$m0" ] && [ "$w1" -gt "$w0" ] && ok "どちらも、ルーター自身宛ての通信の制限で破棄している（mgmt_dropped +$((m1 - m0))、wan_dropped +$((w1 - w0))）" || ng "破棄の数" "mgmt $m0 -> $m1 / wan $w0 -> $w1"
    kill "$CHRONY_PID" 2>/dev/null; wait "$CHRONY_PID" 2>/dev/null
else ng "net up（セグメントに ntp）" "$(cat "$TMP/up-seg.log"; cat "$SVC_CHRONY_FRAGMENT" 2>&1)"; fi
net_down >"$TMP/down2.log" 2>&1 || ng "net down（セグメントに ntp）" "$(cat "$TMP/down2.log")"
R ip link del "$ROUTER_SEG_IF" 2>/dev/null
unset NET_SEG NET_SEG_XDP NET_SEG_SERVICES

echo
echo "結果: PASS $PASS / FAIL $FAIL"
testbed_finish "$PASS" "$FAIL" 77
