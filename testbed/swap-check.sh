#!/usr/bin/env bash
# 入れ替えの構成の確認：X540 だけ（WAN・家の LAN）で動かし、管理用のポートのケーブルを抜いた状態。
#
# 前提：MAPEX_NET=1 testbed/up.sh で作った testbed。dnsmasq・snmpd が要る（snmpget などのクライアントは使わない）。
# 構成：入れ替え用の設定の形（[lan_ipv6]・[dhcp]・[dns]（use_for_router）・[ntp]・[syslog]・[snmp]（待ち受けは LAN 側の
#       アドレスだけ））で net up をやり直す。chrony・rsyslog・systemd-resolved の断片は testbed 用の場所に置かせ、
#       起動し直すコマンドは空にする（ホストのサービスは変更しない）。dnsmasq・snmpd は、unit のコマンドを名前空間の中で実行する。
#       「ケーブルを抜いた状態」は、管理用の IF の相手（mx-mgmt の側）を down にして作る（router の側はリンクなしになる）。
# 確認すること：
#   [1] 管理用の IF がリンクなし・既定の経路なし（アドレスは固定で付いたまま）：net up、mapex run、dnsmasq・snmpd の unit の
#       コマンドが動く。LAN の端末は XDP でインターネットへ出られる。家の LAN の側から、ルーターの SSH（TCP 22）に
#       IPv4・IPv6 でつながる（XDP を載せた状態で）。ルーター自身の通信はトンネルを通る。WAN 側からの SSH は破棄
#   [2] 管理用の IF にアドレスも無い状態（リンクが無いとアドレスを付けない設定の場合）：同じく動く
#   [3] 管理用のポートを、家の LAN と同じスイッチにつないだ状態（mx-lan の中のブリッジで作る）
#       - 管理用の IF のサブネットが家の LAN と同じで、IF が有効：net up はエラーにして何も入れない
#       - 管理用の IF を無効（down）にすると net up が通り、管理用のアドレス宛ての SSH も LAN の IF 経由でつながる
#       - 管理用の IF が別のサブネットで有効：net up が管理用の IF の ARP の設定を入れ、ルーターの LAN 側のアドレスへの
#         ARP に応答するのは LAN の IF だけになる（端末の通信が管理用の IF へ向かわない）
#   [4] gratuitous ARP：端末が、ルーターのアドレスに対して前のルーターの MAC アドレスを覚えている状態から
#       - net up が、LAN の IF のアドレスの gratuitous ARP を送り、端末の覚えている MAC アドレスが置き換わる
#       - mapex run が、XDP を載せてリンクが戻った後にもう一度送る
#   [5] net down
# 終了時は、up.sh の直後と同じ状態（管理用の IF はリンクあり・アドレスあり、net up fallback）に戻す。
set -uo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib/common.sh"
require_linux_root
testbed_begin use
net_mode || die "MAPEX_NET=1 testbed/up.sh で作った testbed で実行してください"
[ -x "$MAPEX_BIN" ] || die "mapex のバイナリがありません: $MAPEX_BIN"
for c in dnsmasq snmpd; do command -v "$c" >/dev/null || die "$c がありません"; done
eval "$(mapcalc "$CE_PREFIX" CE_)"

PASS=0; FAIL=0
ok() { PASS=$((PASS + 1)); echo "  PASS $1"; }
ng() { FAIL=$((FAIL + 1)); echo "  FAIL $1"; [ -n "${2:-}" ] && echo "$2" | sed 's/^/       /'; }
R() { nsx "$NS_ROUTER" "$@"; }
L() { nsx "$NS_LAN" "$@"; }
M() { nsx "$NS_ROUTER" "$MAPEX_BIN" "$@"; }
PROBE="$TESTBED_DIR/tools/lanprobe.py"
TMP=$(mktemp -d /tmp/mapex-swap-check.XXXX)
chmod 755 "$TMP"
PIDS=(); RUN_PID=; DNSMASQ_PID=; SNMPD_PID=
LAN_PHYS=0; WAN_PHYS=0
is_phys "$NS_ROUTER" "$ROUTER_LAN_IF" && LAN_PHYS=1
is_phys "$NS_ROUTER" "$ROUTER_WAN_IF" && WAN_PHYS=1
v6() { python3 -c 'import ipaddress, sys
n = ipaddress.ip_network(sys.argv[1])
print(ipaddress.ip_address(int(n.network_address) + (int(sys.argv[2]) << 64) + int(sys.argv[3], 16)))' "$@"; }
ROUTER6=$(v6 "$CE_PREFIX" "$LAN6_SUBNET_ID" 1)
LAN_HOST6=$(v6 "$CE_PREFIX" "$LAN6_SUBNET_ID" 10)
case "$SVC_CHRONY_DIR" in "$SVC_DIR"/*) ;; *) die "この確認では、MAPEX_SVC_CHRONY_DIR を指定しないでください（chronyd は動かさない）" ;; esac
case "$MON_RSYSLOG_DIR" in "$MON_DIR"/*) ;; *) die "この確認では、MAPEX_MON_RSYSLOG_DIR を指定しないでください（rsyslogd は動かさない）" ;; esac

stop() { [ -n "$1" ] && kill "$1" 2>/dev/null && wait "$1" 2>/dev/null; }
stop_all() { stop "$SNMPD_PID"; SNMPD_PID=; stop "$DNSMASQ_PID"; DNSMASQ_PID=; stop "$RUN_PID"; RUN_PID=; }
cleanup() {
    stop_all
    kill "${PIDS[@]}" 2>/dev/null
    wait "${PIDS[@]}" 2>/dev/null
    [ "$LAN_PHYS" = 1 ] || L ethtool -K "$LAN_HOST_IF" tx on >/dev/null 2>&1
    nsx "$NS_INET" ethtool -K "$INET_HOST_IF" tx on >/dev/null 2>&1
    L ip -6 addr del "$LAN_HOST6/64" dev "$LAN_HOST_IF" 2>/dev/null
    [ -n "${ACCEPT0:-}" ] && L sysctl -qw "net.ipv4.conf.$LAN_HOST_IF.arp_accept=$ACCEPT0"
    net_down >/dev/null 2>&1
    unbridge
    rm -rf "$SVC_DIR" "$MON_DIR"
    # 管理用の IF を、up.sh の直後の状態に戻す
    nsx "$NS_MGMT" ip link set "$MGMT_HOST_IF" up
    R ip link set "$ROUTER_MGMT_IF" up
    R ip addr flush dev "$ROUTER_MGMT_IF" scope global 2>/dev/null
    R ip addr replace "$ROUTER_MGMT_ADDR/$MGMT_PLEN" dev "$ROUTER_MGMT_IF"
    wait_carrier "$NS_ROUTER" "$ROUTER_MGMT_IF" 10
    nsx "$NS_MGMT" ip route replace default via "$ROUTER_MGMT_ADDR" # リンクを落とすと、端末の側の既定の経路が消える
    NET_LAN6=0 NET_SVC=0 NET_RESOLVED=0 NET_MON=0 net_up fallback >/dev/null 2>&1 || echo "警告: net up fallback に失敗しました" >&2
    if [ "$FAIL" -gt 0 ]; then
        for f in mapex.log dnsmasq.log snmpd.log; do echo "-- $f"; grep -v 'Cannot find module\|Did not find\|Unlinked OID\|Undefined identifier\|Cannot adopt\|MIB search' "$TMP/$f" 2>/dev/null | tail -n 15; done
    fi
    rm -rf "$TMP"
    testbed_exit_guard
}
trap cleanup EXIT
wait_for() { local n=$(($1 * 5)) i; shift; for ((i = 0; i < n; i++)); do "$@" >/dev/null 2>&1 && return 0; sleep 0.2; done; return 1; }
expect_ok() { local d=$1; shift; if "$@" >"$TMP/cmd.log" 2>&1; then ok "$d"; else ng "$d" "$(tail -3 "$TMP/cmd.log")"; fi; }
expect_fail() { local d=$1; shift; if "$@" >/dev/null 2>&1; then ng "$d（通ってしまった）"; else ok "$d"; fi; }
tcp() {
    nsx "$1" python3 -c 'import socket, sys
socket.create_connection((sys.argv[1], int(sys.argv[2])), timeout=2).close()' "$2" "$3" 2>/dev/null
}
xstat() { M stats 2>/dev/null | awk -v k="$1" '$1 == k {print $2}'; }
fw_counter() { R nft list counter inet mapex_fw "$1" 2>/dev/null | awk '/packets/ {print $2}'; }
xdp_on() { R ip -o link show "$1" | grep -q ' xdp'; }
UNITS="$TESTBED_DIR/../crates/mapex/systemd"
unit_cmd() {
    sed -n "s/^$2=//p" "$UNITS/$1" | sed -e "s|/usr/local/bin/mapex|$MAPEX_BIN|g" -e "s|/etc/mapex/mapex.toml|$NET_CONFIG|g" \
        -e "s|/run/mapex-dnsmasq|$SVC_DIR/dnsmasq|g" -e "s|/run/mapex-snmpd|$MON_DIR/snmpd|g"
}
# 管理用のポートを家の LAN と同じスイッチにつなぐ：管理用の IF の相手を mx-lan へ移し、LAN の端末の IF とブリッジにまとめる。
# 端末のアドレスはブリッジに付ける
BRIDGED=0
bridge_up() {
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
}
unbridge() {
    [ "$BRIDGED" = 1 ] || return 0
    L ip link set mgsw nomaster 2>/dev/null
    ip -n "$NS_LAN" link set mgsw netns "$NS_MGMT" name "$MGMT_HOST_IF" 2>/dev/null
    L ip link del br-sw 2>/dev/null
    L ip addr replace "$LAN_HOST_ADDR/$LAN_PLEN" dev "$LAN_HOST_IF"
    L ip route replace default via "$ROUTER_LAN_ADDR"
    nsx "$NS_MGMT" ip addr replace "$MGMT_HOST_ADDR/$MGMT_PLEN" dev "$MGMT_HOST_IF"
    BRIDGED=0
}
mac_of() { R cat "/sys/class/net/$1/address"; }
# 端末が ARP で覚えた MAC アドレス（覚え直させてから見る）：learned <アドレス>
learned() { L ip neigh flush dev br-sw; L ping -c 1 -W 1 "$1" >/dev/null 2>&1; sleep 0.3; L ip neigh show "$1" dev br-sw | awk '{print $3}'; }
no_carrier() { R ip -o link show "$ROUTER_MGMT_IF" | grep -q 'NO-CARRIER'; }
# 入れ替え用の設定の形で net up し、mapex run と、dnsmasq・snmpd の unit のコマンドを起動する
bring_up() {
    mkdir -p "$SVC_CHRONY_DIR" "$MON_RSYSLOG_DIR/rsyslog.d"
    net_up xdp >"$TMP/up.log" 2>&1 || return 1
    ip netns exec "$NS_ROUTER" "$MAPEX_BIN" run --config "$NET_CONFIG" --net-state "$NET_STATE" >"$TMP/mapex.log" 2>&1 &
    RUN_PID=$!
    wait_for 15 xdp_on "$ROUTER_LAN_IF" && wait_for 15 xdp_on "$ROUTER_WAN_IF" || return 2
    wait_carrier "$NS_ROUTER" "$ROUTER_LAN_IF" 30; wait_carrier "$NS_ROUTER" "$ROUTER_WAN_IF" 30
    R $(unit_cmd mapex-dnsmasq.service ExecCondition) && R $(unit_cmd mapex-dnsmasq.service ExecStartPre) >"$TMP/gen.log" 2>&1 || return 3
    ip netns exec "$NS_ROUTER" $(unit_cmd mapex-dnsmasq.service ExecStart) >"$TMP/dnsmasq.log" 2>&1 &
    DNSMASQ_PID=$!
    wait_for 5 test -s "$SVC_DIR/dnsmasq/dnsmasq.pid" || return 4
    R $(unit_cmd mapex-snmpd.service ExecCondition) && R $(unit_cmd mapex-snmpd.service ExecStartPre) >"$TMP/gen-snmp.log" 2>&1 || return 5
    ip netns exec "$NS_ROUTER" $(unit_cmd mapex-snmpd.service ExecStart) >"$TMP/snmpd.log" 2>&1 &
    SNMPD_PID=$!
    wait_for 10 sh -c "ip netns exec $NS_ROUTER ss -Hlun | grep -q '$ROUTER_LAN_ADDR:161'" || return 6
    # IPv6 の重複検出と、WAN 側の MAC アドレスの学習が済むまで（最初の通信は通常経路を通る）
    testbed_settle
    for _ in 1 2 3 4 5 6; do L ping -c 1 -W 2 "$INET_HOST_ADDR" >/dev/null 2>&1 && break; done
}

# ------------------------------------------------------------------------
echo "[1] 管理用の IF がリンクなし・既定の経路なし（固定のアドレスは付いたまま）"
net_down >"$TMP/down0.log" 2>&1 || ng "最初の net down" "$(cat "$TMP/down0.log")"
nsx "$NS_MGMT" ip link set "$MGMT_HOST_IF" down
wait_for 5 no_carrier
[ "$LAN_PHYS" = 1 ] || L ethtool -K "$LAN_HOST_IF" tx off >/dev/null
nsx "$NS_INET" ethtool -K "$INET_HOST_IF" tx off >/dev/null
if [ "$LAN_PHYS" != 1 ]; then ip netns exec "$NS_LAN" "$MAPEX_BIN" dummy --iface "$LAN_HOST_IF" >"$TMP/dummy-lan.log" 2>&1 & PIDS+=($!); fi
if [ "$WAN_PHYS" != 1 ]; then ip netns exec "$NS_NGN" "$MAPEX_BIN" dummy --iface "$NGN_CE_IF" >"$TMP/dummy-ngn.log" 2>&1 & PIDS+=($!); fi
ip netns exec "$NS_INET" python3 -m http.server 8088 --bind "$INET_HOST_ADDR" >/dev/null 2>&1 & PIDS+=($!)
# SSH に当たる待ち受け（router の全アドレスの TCP 22）
ip netns exec "$NS_ROUTER" python3 -c 'import socket
s = socket.socket(socket.AF_INET6); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0); s.bind(("::", 22)); s.listen(16)
while True: s.accept()[0].close()' >/dev/null 2>&1 & PIDS+=($!)
no_carrier && R ip -4 -o addr show dev "$ROUTER_MGMT_IF" | grep -q " $ROUTER_MGMT_ADDR/" && [ -z "$(R ip route show default)" ] &&
    ok "前提：管理用の IF はリンクなし、アドレスは付いたまま、main の経路表に既定の経路は無い" || ng "前提" "$(R ip -o link show "$ROUTER_MGMT_IF"; R ip route show default)"
export NET_LAN6=1 NET_SVC=1 NET_RESOLVED=1 NET_MON=1 NET_MON_LISTEN="\"$ROUTER_LAN_ADDR\""
bring_up; rc=$?
[ "$rc" = 0 ] && ok "net up、mapex run（XDP を LAN・WAN に載せる）、dnsmasq・snmpd の unit のコマンドが動く" ||
    ng "起動（段階 $rc：1 net up、2 mapex run、3〜4 dnsmasq、5〜6 snmpd）" "$(tail -5 "$TMP/up.log" "$TMP/mapex.log" "$TMP/dnsmasq.log" "$TMP/gen-snmp.log" 2>/dev/null)"
[ -s "$SVC_RESOLVED_FRAGMENT" ] && [ -s "$SVC_CHRONY_FRAGMENT" ] && [ -s "$MON_RSYSLOG_DIR/rsyslog.d/60-mapex.conf" ] &&
    ok "net up が、systemd-resolved・chrony・rsyslog の設定の断片を置く" || ng "設定の断片" "$(ls -l "$SVC_RESOLVED_FRAGMENT" "$SVC_CHRONY_FRAGMENT" "$MON_RSYSLOG_DIR/rsyslog.d" 2>&1)"
nat0=$(xstat lan_nat)
expect_ok "LAN の端末からインターネットへ（ping・TCP）" sh -c "ip netns exec $NS_LAN ping -c 2 -W 2 $INET_HOST_ADDR && ip netns exec $NS_LAN python3 -c 'import socket; socket.create_connection((\"$INET_HOST_ADDR\", 8088), timeout=3).close()'"
[ "$(xstat lan_nat)" -gt "$nat0" ] && ok "XDP で転送されている（lan_nat が増えた）" || ng "lan_nat が増えない" "$nat0 -> $(xstat lan_nat)"
expect_ok "家の LAN の側から、ルーターの SSH（TCP 22）につながる（IPv4。XDP を載せた状態）" tcp "$NS_LAN" "$ROUTER_LAN_ADDR" 22
L ip -6 addr add "$LAN_HOST6/64" dev "$LAN_HOST_IF" nodad
expect_ok "家の LAN の側から、ルーターの SSH につながる（IPv6。LAN 側の /64 のアドレス）" tcp "$NS_LAN" "$ROUTER6" 22
expect_ok "家の LAN の側から、ルーターへ ping" L ping -c 1 -W 2 "$ROUTER_LAN_ADDR"
r=$(L python3 "$PROBE" dns "$ROUTER_LAN_ADDR" www.example.test A 2>&1)
echo "$r" | grep -q 'rcode=' && ok "家の LAN の側から、DNS の中継に届く（上流の無い testbed の設定なので、応答は拒否：$r）" || ng "DNS の中継" "$r / $(tail -3 "$TMP/dnsmasq.log")"
listen161=$(R ss -Hlun | awk '$4 ~ /:161$/ {print $4}' | sort | tr '\n' ' ')
[ "$listen161" = "$ROUTER_LAN_ADDR:161 " ] && ok "snmpd の待ち受けは、LAN 側のアドレスだけ（管理用のアドレスに依存しない）" || ng "snmpd の待ち受け" "$listen161"
R ip route get "$INET_HOST_ADDR" 2>/dev/null | grep -q " dev $ROUTER_TUN_IF " && R ping -c 2 -W 2 "$INET_HOST_ADDR" >/dev/null 2>&1 &&
    ok "ルーター自身の通信は、トンネルを通る（管理用の既定の経路が無い状態）" || ng "ルーター自身の通信" "$(R ip route get "$INET_HOST_ADDR" 2>&1)"
w0=$(fw_counter wan_dropped)
expect_fail "WAN 側（mx-ngn）から CE アドレスの SSH は破棄" tcp "$NS_NGN" "$CE_ADDR" 22
[ "$(fw_counter wan_dropped)" -gt "$w0" ] && ok "WAN 側の破棄を数えている（wan_dropped）" || ng "wan_dropped が増えない" "$w0 -> $(fw_counter wan_dropped)"

# ------------------------------------------------------------------------
echo "[2] 管理用の IF にアドレスも無い状態"
stop_all
net_down >"$TMP/down1.log" 2>&1 || ng "net down" "$(cat "$TMP/down1.log")"
testbed_settle
R ip addr del "$ROUTER_MGMT_ADDR/$MGMT_PLEN" dev "$ROUTER_MGMT_IF"
bring_up; rc=$?
[ "$rc" = 0 ] && ok "net up、mapex run、dnsmasq・snmpd の unit のコマンドが動く" ||
    ng "起動（段階 $rc）" "$(tail -5 "$TMP/up.log" "$TMP/mapex.log" "$TMP/dnsmasq.log" "$TMP/gen-snmp.log" 2>/dev/null)"
expect_ok "LAN の端末からインターネットへ（ping）" L ping -c 2 -W 2 "$INET_HOST_ADDR"
expect_ok "家の LAN の側から、ルーターの SSH につながる（IPv4・IPv6）" sh -c "ip netns exec $NS_LAN python3 -c 'import socket
for a in (\"$ROUTER_LAN_ADDR\", \"$ROUTER6\"): socket.create_connection((a, 22), timeout=2).close()'"

# ------------------------------------------------------------------------
echo "[3] 管理用のポートを、家の LAN と同じスイッチにつないだ状態"
stop_all
net_down >"$TMP/down2.log" 2>&1 || ng "net down" "$(cat "$TMP/down2.log")"
testbed_settle
L ip -6 addr del "$LAN_HOST6/64" dev "$LAN_HOST_IF" 2>/dev/null
bridge_up
SAME_ADDR="${ROUTER_LAN_ADDR%.*}.2"
R ip addr add "$SAME_ADDR/$LAN_PLEN" dev "$ROUTER_MGMT_IF"
wait_carrier "$NS_ROUTER" "$ROUTER_MGMT_IF" 10
# (a) 同じサブネットで、管理用の IF が有効
mkdir -p "$SVC_CHRONY_DIR" "$MON_RSYSLOG_DIR/rsyslog.d"
net_up xdp >"$TMP/up-same.log" 2>&1; rc=$?
[ "$rc" != 0 ] && grep -q "家の LAN のサブネット .* が、管理用の IF $ROUTER_MGMT_IF（有効）のサブネット" "$TMP/up-same.log" && [ ! -e "$NET_STATE" ] &&
    ok "同じサブネットで管理用の IF が有効：net up はエラーにして、何も入れない" || ng "同じサブネットの検査" "rc=$rc $(cat "$TMP/up-same.log")"
M net plan --config "$NET_CONFIG" 2>&1 | grep -q "^# エラー.*家の LAN のサブネット" && ok "net plan も、同じ検査の結果を表示する" || ng "net plan の表示" "$(M net plan --config "$NET_CONFIG" 2>&1 | head -3)"
# (b) 管理用の IF を無効にする（アドレスは付いたまま）
R ip link set "$ROUTER_MGMT_IF" down
bring_up; rc=$?
[ "$rc" = 0 ] && ok "管理用の IF を無効（down）にすると、net up・mapex run・unit のコマンドが動く" || ng "起動（段階 $rc）" "$(tail -5 "$TMP/up.log" "$TMP/mapex.log" 2>/dev/null)"
m0=$(fw_counter mgmt_dropped); f0=$(fw_counter forward_dropped); nat0=$(xstat lan_nat)
expect_ok "端末から、ルーターの LAN 側のアドレスへ SSH・DNS、インターネットへ ping" sh -c "ip netns exec $NS_LAN python3 -c 'import socket; socket.create_connection((\"$ROUTER_LAN_ADDR\", 22), timeout=2).close()' && ip netns exec $NS_LAN python3 $PROBE dns $ROUTER_LAN_ADDR www.example.test A 2>&1 | grep -q rcode= && ip netns exec $NS_LAN ping -c 2 -W 2 $INET_HOST_ADDR"
[ "$(learned "$SAME_ADDR")" = "$(mac_of "$ROUTER_LAN_IF")" ] && tcp "$NS_LAN" "$SAME_ADDR" 22 &&
    ok "管理用のアドレス宛ての SSH も、LAN の IF 経由でつながる（ARP に LAN の IF が応答する）" || ng "管理用のアドレス宛て" "learned=$(learned "$SAME_ADDR") lan=$(mac_of "$ROUTER_LAN_IF")"
[ "$(fw_counter mgmt_dropped)" = "$m0" ] && [ "$(fw_counter forward_dropped)" = "$f0" ] && [ "$(xstat lan_nat)" -gt "$nat0" ] &&
    ok "管理用の IF の制限で破棄された通信は無い。端末の通信は XDP で転送" || ng "破棄の数" "mgmt $m0 -> $(fw_counter mgmt_dropped) forward $f0 -> $(fw_counter forward_dropped) lan_nat $nat0 -> $(xstat lan_nat)"
# (c) 管理用の IF を別のサブネットにして有効にする（同じスイッチにつないだまま）
stop_all
net_down >"$TMP/down3.log" 2>&1 || ng "net down" "$(cat "$TMP/down3.log")"
testbed_settle
R ip addr del "$SAME_ADDR/$LAN_PLEN" dev "$ROUTER_MGMT_IF"
R ip link set "$ROUTER_MGMT_IF" up
R ip addr add "$ROUTER_MGMT_ADDR/$MGMT_PLEN" dev "$ROUTER_MGMT_IF"
L ip addr add "$MGMT_HOST_ADDR/$MGMT_PLEN" dev br-sw
wait_carrier "$NS_ROUTER" "$ROUTER_MGMT_IF" 10
a0=$(R sysctl -n "net.ipv4.conf.$ROUTER_MGMT_IF.arp_ignore")
bring_up; rc=$?
[ "$rc" = 0 ] && [ "$(R sysctl -n "net.ipv4.conf.$ROUTER_MGMT_IF.arp_ignore")" = 1 ] && [ "$(R sysctl -n "net.ipv4.conf.$ROUTER_MGMT_IF.arp_announce")" = 2 ] &&
    ok "別のサブネットで有効：net up が通り、管理用の IF の ARP の設定（arp_ignore=1・arp_announce=2）を入れる" || ng "起動（段階 $rc）・ARP の設定" "$(R sysctl "net.ipv4.conf.$ROUTER_MGMT_IF.arp_ignore" 2>&1; tail -3 "$TMP/up.log")"
bad=0
for _ in 1 2 3 4 5 6; do [ "$(learned "$ROUTER_LAN_ADDR")" = "$(mac_of "$ROUTER_LAN_IF")" ] || bad=$((bad + 1)); done
[ "$bad" = 0 ] && ok "ルーターの LAN 側のアドレスへの ARP に応答するのは、LAN の IF だけ（6 回とも）" || ng "ARP の応答" "管理用の IF の MAC を覚えた回数: $bad / 6"
[ "$(learned "$ROUTER_MGMT_ADDR")" = "$(mac_of "$ROUTER_MGMT_IF")" ] && tcp "$NS_LAN" "$ROUTER_MGMT_ADDR" 22 &&
    ok "管理用のアドレスへの ARP には管理用の IF が応答し、SSH がつながる" || ng "管理用のアドレス" "learned=$(learned "$ROUTER_MGMT_ADDR")"
m0=$(fw_counter mgmt_dropped); f0=$(fw_counter forward_dropped); nat0=$(xstat lan_nat)
expect_ok "端末から、ルーターの LAN 側のアドレスへ SSH・DNS、インターネットへ ping" sh -c "ip netns exec $NS_LAN python3 -c 'import socket; socket.create_connection((\"$ROUTER_LAN_ADDR\", 22), timeout=2).close()' && ip netns exec $NS_LAN python3 $PROBE dns $ROUTER_LAN_ADDR www.example.test A 2>&1 | grep -q rcode= && ip netns exec $NS_LAN ping -c 2 -W 2 $INET_HOST_ADDR"
[ "$(fw_counter mgmt_dropped)" = "$m0" ] && [ "$(fw_counter forward_dropped)" = "$f0" ] && [ "$(xstat lan_nat)" -gt "$nat0" ] &&
    ok "管理用の IF の制限で破棄された通信は無い。端末の通信は XDP で転送" || ng "破棄の数" "mgmt $m0 -> $(fw_counter mgmt_dropped) forward $f0 -> $(fw_counter forward_dropped) lan_nat $nat0 -> $(xstat lan_nat)"

# ------------------------------------------------------------------------
echo "[4] gratuitous ARP（端末が、前のルーターの MAC アドレスを覚えている状態から）"
stop_all
net_down >"$TMP/down4.log" 2>&1 || ng "net down" "$(cat "$TMP/down4.log")"
L ip addr del "$MGMT_HOST_ADDR/$MGMT_PLEN" dev br-sw 2>/dev/null
unbridge
testbed_settle
OLD_MAC=02:00:00:00:00:99
# 端末に、前のルーターの MAC アドレスを覚えさせる。端末からは何も送らずに、置き換わるのを待つ
stale() { L ip neigh replace "$ROUTER_LAN_ADDR" lladdr "$OLD_MAC" dev "$LAN_HOST_IF" nud reachable; }
host_mac() { L ip neigh show "$ROUTER_LAN_ADDR" dev "$LAN_HOST_IF" | awk '{print $3}'; }
replaced() { [ "$(host_mac)" = "$(mac_of "$ROUTER_LAN_IF")" ]; }
stale
net_up xdp >"$TMP/up-garp.log" 2>&1 || ng "net up" "$(tail -5 "$TMP/up-garp.log")"
if grep -q "gratuitous ARP：$ROUTER_LAN_IF から $ROUTER_LAN_ADDR を 3 回送った" "$TMP/up-garp.log"; then
    wait_for 2 replaced && ok "net up が gratuitous ARP を送り、端末の覚えている MAC アドレスが置き換わる（端末からは何も送っていない）" ||
        ng "net up の gratuitous ARP" "端末: $(host_mac) LAN の IF: $(mac_of "$ROUTER_LAN_IF")"
elif [ "$LAN_PHYS" = 1 ] && grep -q "gratuitous ARP：$ROUTER_LAN_IF のリンクが上がらないので送れなかった" "$TMP/up-garp.log"; then
    ok "net up の時点では、LAN の IF（物理ポート）のリンクが上がっておらず、gratuitous ARP は送れなかったと表示する"
else ng "net up の gratuitous ARP の表示" "$(grep -i "gratuitous" "$TMP/up-garp.log")"; fi
wait_carrier "$NS_ROUTER" "$ROUTER_LAN_IF" 30
stale
# 直結した物理ポートでは、XDP を載せるときのリンク断で端末の側のリンクも落ち、端末が覚えていた項目は消える
# （スイッチを挟む構成では消えない）。gratuitous ARP が届いたことを見るために、端末が gratuitous ARP から
# 新しい項目を作る設定にする
ACCEPT0=$(L sysctl -n "net.ipv4.conf.$LAN_HOST_IF.arp_accept")
[ "$LAN_PHYS" = 1 ] && L sysctl -qw "net.ipv4.conf.$LAN_HOST_IF.arp_accept=1"
t0=$(date +%s.%N)
ip netns exec "$NS_ROUTER" "$MAPEX_BIN" run --config "$NET_CONFIG" --net-state "$NET_STATE" >"$TMP/mapex.log" 2>&1 &
RUN_PID=$!
if wait_for 40 replaced; then
    ok "mapex run が、XDP を載せた後に gratuitous ARP を送り、MAC アドレスが置き換わる（起動から $(echo "$(date +%s.%N) $t0" | awk '{printf "%.1f", $1 - $2}') 秒）"
else ng "mapex run の gratuitous ARP" "端末: $(host_mac) $(grep -i gratuitous "$TMP/mapex.log")"; fi
wait_for 35 grep -q "gratuitous ARP：$ROUTER_LAN_IF から $ROUTER_LAN_ADDR を 3 回送った" "$TMP/mapex.log" &&
    ok "mapex run の記録に、送ったアドレスと回数が出る" || ng "mapex run の記録" "$(grep -i gratuitous "$TMP/mapex.log")"
L sysctl -qw "net.ipv4.conf.$LAN_HOST_IF.arp_accept=$ACCEPT0"
testbed_settle
expect_ok "置き換わった後、端末からルーターへ ping が通る" ip netns exec "$NS_LAN" ping -c 2 -W 2 "$ROUTER_LAN_ADDR"

# ------------------------------------------------------------------------
echo "[5] net down"
stop_all
if net_down >"$TMP/down5.log" 2>&1 && [ ! -e "$SVC_RESOLVED_FRAGMENT" ] && [ ! -e "$SVC_CHRONY_FRAGMENT" ] && [ ! -e "$MON_RSYSLOG_DIR/rsyslog.d/60-mapex.conf" ]; then
    ok "net down で、設定の断片がすべて消える"
else ng "net down" "$(cat "$TMP/down5.log"; ls "$SVC_DIR" "$MON_RSYSLOG_DIR/rsyslog.d" 2>&1)"; fi
[ "$(R sysctl -n "net.ipv4.conf.$ROUTER_MGMT_IF.arp_ignore")" = "$a0" ] && ok "net down で、管理用の IF の ARP の設定が元の値（$a0）に戻る" || ng "ARP の設定が戻らない" "$(R sysctl "net.ipv4.conf.$ROUTER_MGMT_IF.arp_ignore")"

echo
echo "結果: PASS $PASS / FAIL $FAIL"
testbed_finish "$PASS" "$FAIL" 33
