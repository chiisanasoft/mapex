#!/usr/bin/env bash
# ログの転送（設定の [syslog]。rsyslog）と SNMP（設定の [snmp]。snmpd）の確認。
#
# 前提：MAPEX_NET=1 testbed/up.sh で作った testbed。rsyslogd・snmpd・snmpget・logger が要る。
# 構成：mapex net up に、rsyslog の設定の断片を testbed 用の場所（MON_DIR）へ置かせる（サービスを起動し直すコマンドは空）。
#       その断片を読む確認用の rsyslogd を、router の名前空間で動かす。ログの送り先は、LAN の端末（mx-lan）で動かす受信用のプログラム。
#       snmpd は、unit（mapex-snmpd.service）の ExecCondition・ExecStartPre・ExecStart のコマンドを、パスだけ testbed 用に
#       置き換えて、router の名前空間で実行する（mapex が生成した設定だけを読む。/etc/snmp/snmpd.conf は読まない）。
#       ホストの /etc/rsyslog.d・/etc/snmp と、ホストの rsyslog.service・snmpd.service は変更しない。
# 確認すること：
#   [1] 既定の設定（[syslog]・[snmp] なし）には、断片も SNMP の規則も無い
#   [2] net up が rsyslog の断片を置く。SNMP の設定は net up では置かない（表示に community が出ない）
#   [3] ログの転送：notice 以上だけが送り先に届く。mapex run の記録は、優先度の印で分かれ、
#       契約者固有の値（計算したパラメータ）の行は転送されない
#   [4] SNMP：unit のコマンドで設定を生成して起動する。設定した読み出し元から、設定した community で読める。
#       待ち受けは設定したアドレスだけ。読み出し元の限定、読み出せる範囲、既定の community（public）が効かないこと
#   [5] net down で断片が消え、net up の前の状態に戻る
# 終了時は、up.sh の直後と同じ状態（net up fallback）に戻す。
set -uo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib/common.sh"
require_linux_root
testbed_begin use
net_mode || die "MAPEX_NET=1 testbed/up.sh で作った testbed で実行してください"
[ -x "$MAPEX_BIN" ] || die "mapex のバイナリがありません: $MAPEX_BIN"
for c in rsyslogd snmpd snmpget logger; do command -v "$c" >/dev/null || die "$c がありません"; done
eval "$(mapcalc "$CE_PREFIX" CE_)"

PASS=0; FAIL=0
ok() { PASS=$((PASS + 1)); echo "  PASS $1"; }
ng() { FAIL=$((FAIL + 1)); echo "  FAIL $1"; [ -n "${2:-}" ] && echo "$2" | sed 's/^/       /'; }
R() { nsx "$NS_ROUTER" "$@"; }
L() { nsx "$NS_LAN" "$@"; }
M() { nsx "$NS_ROUTER" "$MAPEX_BIN" "$@"; }
TMP=$(mktemp -d /tmp/mapex-mon-check.XXXX)
PIDS=(); RUN_PID=
SYSLOG_FRAGMENT=$MON_RSYSLOG_DIR/rsyslog.d/60-mapex.conf
LOG_SOCK=$MON_RSYSLOG_DIR/log.sock
# rsyslogd のディレクトリを MON_DIR の外（AppArmor のプロファイルが許す場所）にした場合：名前に mapex-testbed を含む、
# まだ無いディレクトリだけを受け付ける（このスクリプトが作り、終了時に消す）
case "$MON_RSYSLOG_DIR" in
"$MON_DIR"/*) ;;
*mapex-testbed*) [ -e "$MON_RSYSLOG_DIR" ] && die "$MON_RSYSLOG_DIR が既にあります（前回の確認の残り。内容を確認して消してください）" ;;
*) die "MAPEX_MON_RSYSLOG_DIR は、名前に mapex-testbed を含むディレクトリにしてください: $MON_RSYSLOG_DIR" ;;
esac
SNMP_CONF=$MON_DIR/snmpd/snmpd.conf
OID_SYSNAME=.1.3.6.1.2.1.1.5.0   # SNMPv2-MIB::sysName.0
OID_IFNUMBER=.1.3.6.1.2.1.2.1.0  # IF-MIB::ifNumber.0

cleanup() {
    [ -n "$RUN_PID" ] && kill "$RUN_PID" 2>/dev/null && wait "$RUN_PID" 2>/dev/null
    kill "${PIDS[@]}" 2>/dev/null
    wait "${PIDS[@]}" 2>/dev/null
    net_down >/dev/null 2>&1
    rm -rf "$MON_DIR"
    case "$MON_RSYSLOG_DIR" in *mapex-testbed*) rm -rf "$MON_RSYSLOG_DIR" ;; esac
    NET_MON=0 net_up fallback >/dev/null 2>&1 || echo "警告: net up fallback に失敗しました" >&2
    if [ "$FAIL" -gt 0 ]; then
        for f in rsyslog.log snmpd.log rx.log; do echo "-- $f"; grep -v 'Cannot find module\|Did not find\|Unlinked OID\|Undefined identifier\|Cannot adopt\|MIB search' "$TMP/$f" 2>/dev/null | tail -n 15; done
    fi
    rm -rf "$TMP"
    testbed_exit_guard
}
trap cleanup EXIT
wait_for() { local n=$(($1 * 5)) i; shift; for ((i = 0; i < n; i++)); do "$@" >/dev/null 2>&1 && return 0; sleep 0.2; done; return 1; }
snapshot() {
    {
        echo "== addr"; R ip -o addr | awk '{$1 = ""; print}' | sed 's/ valid_lft.*//' | sort
        echo "== route"; R ip route show table all | sort
        echo "== rule"; R ip rule; R ip -6 rule
        echo "== nft"; R nft list ruleset | sed 's/packets [0-9]* bytes [0-9]*/packets N bytes N/'
        echo "== files"; ls "$MON_RSYSLOG_DIR/rsyslog.d" "$MON_DIR/snmpd" 2>&1
    } >"$1"
}
# get <ns> <community> <宛先> <OID> … 値を出す（応答が無ければ失敗）
get() { nsx "$1" snmpget -v2c -c "$2" -t 1 -r 0 -Oqvn "$3" "$4" 2>/dev/null; }

# ------------------------------------------------------------------------
echo "[1] 既定の設定"
M net plan --config "$NET_CONFIG" >"$TMP/plan0.log" 2>&1
if grep -q 'rsyslog\|snmp\|dport 161' "$TMP/plan0.log"; then ng "既定の設定に、ログの転送・SNMP の手順がある" "$(grep -n 'rsyslog\|snmp\|161' "$TMP/plan0.log" | head -5)"
else ok "既定の設定（[syslog]・[snmp] なし）には、断片も SNMP の規則も無い"; fi
net_down >"$TMP/down0.log" 2>&1 || ng "最初の net down" "$(cat "$TMP/down0.log")"
sleep 3 # リンクローカルアドレスの DAD が終わるまで
mkdir -p "$MON_DIR" "$MON_RSYSLOG_DIR/rsyslog.d"
snapshot "$TMP/s0"

# ------------------------------------------------------------------------
echo "[2] net up"
export NET_MON=1
if net_up xdp >"$TMP/up.log" 2>&1; then ok "net up（[syslog]・[snmp]）"; else ng "net up" "$(cat "$TMP/up.log")"; fi
grep -q "^\*\.notice action(type=\"omfwd\" target=\"$LAN_HOST_ADDR\" port=\"514\" protocol=\"udp\")$" "$SYSLOG_FRAGMENT" 2>/dev/null &&
    ok "rsyslog の断片：notice 以上を、送り先へ UDP で送る" || ng "rsyslog の断片" "$(cat "$SYSLOG_FRAGMENT" 2>&1)"
M net plan --config "$NET_CONFIG" >"$TMP/plan1.log" 2>&1
[ ! -e "$MON_DIR/snmpd" ] && ! grep -q "snmpd.conf\|$MON_COMMUNITY" "$TMP/plan1.log" "$TMP/up.log" &&
    ok "net up は SNMP の設定を置かない。net plan・net up の表示に、community は出ない" || ng "net up と SNMP の設定" "$(ls "$MON_DIR"; grep -n "snmpd.conf\|$MON_COMMUNITY" "$TMP/plan1.log" "$TMP/up.log" | head -3)"
R nft list chain inet mapex_fw in_mgmt | grep -q 'udp dport 161 accept' && ok "nftables：管理用の IF で SNMP（UDP 161）を通す" || ng "in_mgmt" "$(R nft list chain inet mapex_fw in_mgmt 2>&1)"

# ------------------------------------------------------------------------
echo "[3] ログの転送"
# 受信用のプログラム（LAN の端末）。届いた内容を 1 行ずつ記録する
ip netns exec "$NS_LAN" python3 -u -c 'import socket
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.bind(("0.0.0.0", 514))
while True: print(s.recvfrom(4096)[0].decode(errors="replace"), flush=True)' >"$TMP/rx.log" 2>&1 &
PIDS+=($!)
# 確認用の rsyslogd：入力は専用のソケットだけ。出力は、mapex が置いた断片だけ
cat >"$MON_RSYSLOG_DIR/rsyslog.conf" <<CONF
module(load="imuxsock" SysSock.Use="off")
input(type="imuxsock" Socket="$LOG_SOCK")
\$IncludeConfig $MON_RSYSLOG_DIR/rsyslog.d/*.conf
CONF
ip netns exec "$NS_ROUTER" rsyslogd -n -iNONE -f "$MON_RSYSLOG_DIR/rsyslog.conf" >"$TMP/rsyslog.log" 2>&1 &
PIDS+=($!)
# 名前解決ができない環境では、rsyslogd の起動に数秒かかる
wait_for 40 test -S "$LOG_SOCK" || ng "rsyslogd が起動しない" "$(cat "$TMP/rsyslog.log")"
logger -u "$LOG_SOCK" -p daemon.info -t mon-check "level-info"
logger -u "$LOG_SOCK" -p daemon.notice -t mon-check "level-notice"
logger -u "$LOG_SOCK" -p daemon.warning -t mon-check "level-warning"
logger -u "$LOG_SOCK" -p daemon.err -t mon-check "level-err"
wait_for 10 grep -q 'level-err' "$TMP/rx.log"
grep -q 'level-notice' "$TMP/rx.log" && grep -q 'level-warning' "$TMP/rx.log" && grep -q 'level-err' "$TMP/rx.log" &&
    ok "notice・warning・err の記録が、送り先に届く" || ng "届かない" "$(cat "$TMP/rx.log")"
! grep -q 'level-info' "$TMP/rx.log" && ok "info の記録は送らない" || ng "info が届いた" "$(cat "$TMP/rx.log")"
# mapex run の記録：journald の下では、行の先頭に優先度の印が付く（印の無い行は info）。
# testbed には journald が無いので、印を読んで同じ優先度で rsyslogd に渡す
ip netns exec "$NS_ROUTER" env JOURNAL_STREAM=8:1 "$MAPEX_BIN" run --config "$NET_CONFIG" --net-state "$NET_STATE" >"$TMP/mapex.log" 2>&1 &
RUN_PID=$!
wait_for 15 grep -q '載せました' "$TMP/mapex.log" || ng "mapex run が起動しない" "$(cat "$TMP/mapex.log")"
sleep 1
kill "$RUN_PID" 2>/dev/null; wait "$RUN_PID" 2>/dev/null; RUN_PID=
testbed_settle # 物理ポートは、XDP を外すとリンクが数秒落ちる。戻ってから、LAN 側へ送る
while IFS= read -r line; do
    case "$line" in
    "<5>"*) logger -u "$LOG_SOCK" -p daemon.notice -t mapex -- "${line#<5>}" ;;
    "<4>"*) logger -u "$LOG_SOCK" -p daemon.warning -t mapex -- "${line#<4>}" ;;
    *) logger -u "$LOG_SOCK" -p daemon.info -t mapex -- "$line" ;;
    esac
done <"$TMP/mapex.log"
logger -u "$LOG_SOCK" -p daemon.notice -t mon-check "end-of-mapex"
wait_for 10 grep -q 'end-of-mapex' "$TMP/rx.log"
grep -q '^<5>lan_ingress を .* に載せました' "$TMP/mapex.log" && grep -q "^設定: ipv4=$CE_IPV4 " "$TMP/mapex.log" &&
    ok "mapex run：起動の行は notice、計算したパラメータの行は info（印なし）" || ng "mapex run の記録の優先度" "$(cat "$TMP/mapex.log")"
grep -q 'mapex: lan_ingress を .* に載せました' "$TMP/rx.log" && ok "mapex run の notice の行が、送り先に届く" || ng "notice の行が届かない" "$(cat "$TMP/rx.log")"
! grep -q "$CE_IPV4\|$CE_ADDR\|ipv4=" "$TMP/rx.log" && ok "転送された記録に、契約者固有の値（共有 IPv4 アドレス、CE アドレス）は無い" || ng "契約者固有の値が転送された" "$(grep "$CE_IPV4\|$CE_ADDR\|ipv4=" "$TMP/rx.log")"
# 印は、journald の下でだけ付ける
ip netns exec "$NS_ROUTER" "$MAPEX_BIN" run --config "$NET_CONFIG" --net-state "$NET_STATE" >"$TMP/mapex2.log" 2>&1 &
RUN_PID=$!
wait_for 15 grep -q '載せました' "$TMP/mapex2.log"
kill "$RUN_PID" 2>/dev/null; wait "$RUN_PID" 2>/dev/null; RUN_PID=
testbed_settle # 物理ポートは、XDP を外すとリンクが数秒落ちる。戻ってから、LAN 側へ送る
grep -q '^lan_ingress を .* に載せました' "$TMP/mapex2.log" && ! grep -q '^<[0-9]>' "$TMP/mapex2.log" && ok "journald の下でなければ、印を付けない" || ng "印が付いた" "$(cat "$TMP/mapex2.log")"

# ------------------------------------------------------------------------
echo "[4] SNMP"
# unit のファイルからコマンドを取り出し、パスを testbed のものに置き換える
UNITS="$TESTBED_DIR/../crates/mapex/systemd"
unit_cmd() {
    sed -n "s/^$1=//p" "$UNITS/mapex-snmpd.service" | sed -e "s|/usr/local/bin/mapex|$MAPEX_BIN|g" -e "s|/etc/mapex/mapex.toml|$NET_CONFIG|g" \
        -e "s|/run/mapex-snmpd|$MON_DIR/snmpd|g"
}
unit_cmd ExecStart | grep -q -- "-C -c $SNMP_CONF " || die "unit の ExecStart を読めない: $(unit_cmd ExecStart)"
# 既定の設定では起動しない／読み出し元（allow_from）の無い設定は誤り
grep -v '^allow_from' "$NET_CONFIG" >"$TMP/noallow.toml"
sed '/^\[snmp\]/,$d' "$NET_CONFIG" >"$TMP/nosnmp.toml"
M svc needed snmpd --config "$TMP/nosnmp.toml" >/dev/null 2>&1; rc0=$?
M svc needed snmpd --config "$TMP/noallow.toml" >"$TMP/noallow.log" 2>&1; rc1=$?
[ "$rc0" = 1 ] && [ "$rc1" = 255 ] && grep -q 'allow_from' "$TMP/noallow.log" &&
    ok "[snmp] が無ければ unit は起動しない（終了コード 1）。allow_from が無い設定は誤り（255）" || ng "svc needed snmpd" "rc=$rc0,$rc1 $(cat "$TMP/noallow.log")"
if R $(unit_cmd ExecCondition) && R $(unit_cmd ExecStartPre) >"$TMP/gen.log" 2>&1; then
    [ "$(stat -c '%a %U' "$SNMP_CONF" 2>/dev/null)" = "600 root" ] && grep -q "^agentaddress udp:$ROUTER_LAN_ADDR:161,udp:$ROUTER_MGMT_ADDR:161$" "$SNMP_CONF" &&
        grep -q "^rocommunity $MON_COMMUNITY $LAN_HOST_ADDR/32 -V mapex$" "$SNMP_CONF" && ! grep -q "$MON_COMMUNITY" "$TMP/gen.log" &&
        ok "unit の ExecCondition・ExecStartPre：設定を生成する（権限 600、待ち受けるアドレス、読み出し元ごとの community）" ||
        ng "生成した設定" "$(stat -c '%a %U' "$SNMP_CONF" 2>&1; sed "s/$MON_COMMUNITY/<community>/" "$SNMP_CONF" 2>&1)"
else ng "svc gen snmpd" "$(cat "$TMP/gen.log")"; fi
M svc plan --config "$NET_CONFIG" >"$TMP/svcplan.log" 2>&1
grep -q "rocommunity <community> $LAN_HOST_ADDR/32 -V mapex" "$TMP/svcplan.log" && ! grep -q "$MON_COMMUNITY" "$TMP/svcplan.log" &&
    ok "svc plan は、community を伏せて表示する" || ng "svc plan" "$(grep -n community "$TMP/svcplan.log" | sed "s/$MON_COMMUNITY/<実際の値>/")"
ip netns exec "$NS_ROUTER" $(unit_cmd ExecStart) >"$TMP/snmpd.log" 2>&1 &
PIDS+=($!); SNMPD_PID=$!
listening() { R ss -Hlun | awk '$4 ~ /:161$/ {print $4}' | sort | tr '\n' ' '; }
wait_for 10 sh -c "ip netns exec $NS_ROUTER ss -Hlun | grep -q '$ROUTER_LAN_ADDR:161'" || ng "snmpd が起動しない" "$(grep -v 'Cannot find\|Did not find' "$TMP/snmpd.log" | tail -5)"
grep -q 'snmpd.conf: line .*Error' "$TMP/snmpd.log" && ng "snmpd が、生成した設定をエラーにした" "$(grep 'Error' "$TMP/snmpd.log" | head -5)"
want="$ROUTER_LAN_ADDR:161 $ROUTER_MGMT_ADDR:161 "
[ "$(listening)" = "$want" ] && [ "$(ps -o user= -p "$SNMPD_PID" | tr -d ' ')" = Debian-snmp ] &&
    ok "待ち受けは、設定した 2 つのアドレスだけ（ループバックも無い）。起動後は専用のユーザーで動く" || ng "待ち受け・実行ユーザー" "$(listening) / $(ps -o user=,args= -p "$SNMPD_PID")"
n=$(get "$NS_LAN" "$MON_COMMUNITY" "$ROUTER_LAN_ADDR" "$OID_IFNUMBER")
name=$(get "$NS_LAN" "$MON_COMMUNITY" "$ROUTER_LAN_ADDR" "$OID_SYSNAME")
[ "${n:-0}" -ge 3 ] 2>/dev/null && [ -n "$name" ] && ok "LAN 側の読み出し元から、設定した community で読める（ifNumber=$n）" || ng "LAN 側からのクエリ" "ifNumber=$n sysName=$name / $(nsx "$NS_LAN" snmpget -v2c -c "$MON_COMMUNITY" -t 1 -r 0 -On "$ROUTER_LAN_ADDR" "$OID_IFNUMBER" "$OID_SYSNAME" 2>&1 | sed "s/$MON_COMMUNITY/<community>/" | tail -3)"
out=$(nsx "$NS_LAN" snmpwalk -v2c -c "$MON_COMMUNITY" -t 1 -r 0 -Oqn "$ROUTER_LAN_ADDR" .1.3.6.1.2.1.2.2.1.2 2>&1)
echo "$out" | grep -q "$ROUTER_LAN_IF" && echo "$out" | grep -q "$ROUTER_WAN_IF" && ok "IF-MIB の ifDescr に、LAN・WAN の IF がある" || ng "ifDescr" "$out"
! get "$NS_LAN" wrong-community "$ROUTER_LAN_ADDR" "$OID_SYSNAME" >/dev/null && ! get "$NS_LAN" public "$ROUTER_LAN_ADDR" "$OID_SYSNAME" >/dev/null &&
    ok "違う community と、パッケージの既定の community（public）には応答しない" || ng "違う community に応答した"
n=$(get "$NS_MGMT" "$MON_COMMUNITY" "$ROUTER_MGMT_ADDR" "$OID_IFNUMBER")
[ "${n:-0}" -ge 3 ] 2>/dev/null && ok "管理用の側の読み出し元から、設定した community で読める" || ng "管理用の側からのクエリ" "ifNumber=$n / $(R nft list counter inet mapex_fw mgmt_dropped 2>&1 | grep packets)"
# 読み出し元の限定：LAN の端末に 2 つ目のアドレスを付け、そのアドレスから同じ community で読む
OTHER_SRC="${LAN_HOST_ADDR%.*}.77"
L ip addr add "$OTHER_SRC/$LAN_PLEN" dev "$LAN_HOST_IF"
other=$(nsx "$NS_LAN" snmpget -v2c -c "$MON_COMMUNITY" -t 1 -r 0 -Oqvn --clientaddr="$OTHER_SRC" "$ROUTER_LAN_ADDR" "$OID_SYSNAME" 2>/dev/null); rc_other=$?
same=$(nsx "$NS_LAN" snmpget -v2c -c "$MON_COMMUNITY" -t 1 -r 0 -Oqvn --clientaddr="$LAN_HOST_ADDR" "$ROUTER_LAN_ADDR" "$OID_SYSNAME" 2>/dev/null)
L ip addr del "$OTHER_SRC/$LAN_PLEN" dev "$LAN_HOST_IF"
[ "$rc_other" != 0 ] && [ -z "$other" ] && [ -n "$same" ] && ok "読み出し元に無いアドレス（$OTHER_SRC）からは、community が合っていても応答しない" || ng "読み出し元の限定" "other=$other same=$same"
# 読み出せる範囲：アドレスの表（IP-MIB の ipAdEntAddr）は読めない
ipmib=$(nsx "$NS_LAN" snmpgetnext -v2c -c "$MON_COMMUNITY" -t 1 -r 0 -On "$ROUTER_LAN_ADDR" .1.3.6.1.2.1.4.20.1.1 2>&1)
echo "$ipmib" | grep -q '^\.1\.3\.6\.1\.2\.1\.4\.' && ng "IP-MIB を読めた" "$ipmib" || ok "アドレスの表（IP-MIB）は、読み出せる範囲に無い"
d0=$(R nft list counter inet mapex_fw wan_dropped | awk '/packets/ {print $2}')
! nsx "$NS_NGN" snmpget -v2c -c "$MON_COMMUNITY" -t 1 -r 0 "udp6:[$CE_ADDR]:161" "$OID_SYSNAME" >/dev/null 2>&1 &&
    [ "$(R nft list counter inet mapex_fw wan_dropped | awk '/packets/ {print $2}')" -gt "$d0" ] &&
    ok "WAN 側からの SNMP は破棄する（wan_dropped）" || ng "WAN 側からのクエリ"

# ------------------------------------------------------------------------
echo "[5] net down"
kill "$SNMPD_PID" 2>/dev/null; wait "$SNMPD_PID" 2>/dev/null
rm -rf "$MON_DIR/snmpd" # unit では RuntimeDirectory が消す
if net_down >"$TMP/down1.log" 2>&1; then
    [ ! -e "$SYSLOG_FRAGMENT" ] && ok "net down で、rsyslog の断片が消える" || ng "断片が残った" "$(ls -R "$MON_DIR" "$MON_RSYSLOG_DIR")"
    sleep 1
    snapshot "$TMP/s1"
    if diff "$TMP/s0" "$TMP/s1" >"$TMP/diff.log"; then ok "net down で、net up の前の状態に戻る"; else ng "net down の後の状態が違う" "$(head -20 "$TMP/diff.log")"; fi
else ng "net down" "$(cat "$TMP/down1.log")"; fi

echo
echo "結果: PASS $PASS / FAIL $FAIL"
testbed_finish "$PASS" "$FAIL" 24
