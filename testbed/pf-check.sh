#!/usr/bin/env bash
# ポート開放（静的 NAPT。設定の [[port_forwards]]）の確認。
#
# 前提：MAPEX_NET=1 testbed/up.sh で作った testbed。プレフィックスは固定せず、状態ファイル（mapex prefix set）で渡す。
#
# 確認すること：
#   [1] 設定の検査（mapex config validate）と、差分の影響（mapex config diff の impact.reload）
#   [2] 外（mx-inet）から外側ポートへの TCP・UDP が端末のサービスに届き、応答が同じ外側ポートから出る。
#       端末が同じ (IP, ポート) から外へ出ると、同じ外側ポートになる。ICMP エラーの往復
#   [3] 設定の読み直し（SIGHUP）：追加・削除が、XDP を載せ直さずに反映される。開放する外側ポートを使っていた通信だけが
#       切れ、ほかの通信は同じ外側ポートのまま続く。読めない設定では、現在の開放のまま続ける
#   [4] 端末の MAC アドレスが未解決のあいだは破棄して数え、解決すると届く
#   [5] NAT 表が満杯のときも、固定の slot は通常の割り当て・使い回しに使われない。片付けの対象にもならない
#   [6] プレフィックスの変更：ポートセットから外れた開放は入れずに警告し、戻ると入れ直す
#   [7] 通知するイベントの記録（mapex run の記録の行）：使い回しの開始、割り当てできずに破棄、LAN のリンクダウンと復旧
#   [8] 検証器が調べた命令数（表示だけ）
# 終了時は、up.sh の直後と同じ状態（net up fallback、固定のプレフィックス）に戻す。
set -uo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib/common.sh"
require_linux_root
testbed_begin use
net_mode || die "MAPEX_NET=1 testbed/up.sh で作った testbed で実行してください"
[ -x "$MAPEX_BIN" ] || die "mapex のバイナリがありません: $MAPEX_BIN"
eval "$(mapcalc "$CE_PREFIX" CE_)"
NEW_PREFIX=${BR_EXTRA_CE_PREFIXES%% *}
eval "$(mapcalc "$NEW_PREFIX" NEW_)"

PASS=0; FAIL=0
ok() { PASS=$((PASS + 1)); echo "  PASS $1"; }
ng() { FAIL=$((FAIL + 1)); echo "  FAIL $1"; [ -n "${2:-}" ] && echo "$2" | sed 's/^/       /'; }
R() { nsx "$NS_ROUTER" "$@"; }
L() { nsx "$NS_LAN" "$@"; }
I() { nsx "$NS_INET" "$@"; }
M() { nsx "$NS_ROUTER" "$MAPEX_BIN" "$@"; }
P() { M prefix "$@" --config "$NET_CONFIG" --net-state "$NET_STATE"; }
TMP=$(mktemp -d /tmp/mapex-pf-check.XXXX)
PIDS=(); RUN_PID=
LAN_PHYS=0; WAN_PHYS=0
is_phys "$NS_ROUTER" "$ROUTER_LAN_IF" && LAN_PHYS=1
is_phys "$NS_ROUTER" "$ROUTER_WAN_IF" && WAN_PHYS=1
# 外側ポート：slot から計算する（slot = ブロックの番号 × 16 + ブロックの中の位置）
port_of() { echo $((($1 / 16 + 1) * 4096 + CE_PSID * 16 + $1 % 16)); }
EXT_T=$(port_of 2)      # TCP → 端末:8080
EXT_U=$(port_of 3)      # UDP → 端末:5353
EXT_M=$(port_of 40)     # UDP → 未使用のアドレス:5355（MAC アドレスの解決の確認）
RESERVED=$(port_of 224) # 通常経路に残したポート
OTHER_PSID=$((4096 + NEW_PSID * 16 + 2))
SPARE_ADDR=${LAN_HOST_ADDR%.*}.77
THIRD=${INET_HOST_ADDR%.*}.99

stop_run() {
    [ -n "$RUN_PID" ] || return 0
    kill "$RUN_PID" 2>/dev/null; wait "$RUN_PID" 2>/dev/null; RUN_PID=
}
cleanup() {
    stop_run
    kill "${PIDS[@]}" 2>/dev/null
    wait "${PIDS[@]}" 2>/dev/null
    [ "$LAN_PHYS" = 1 ] || L ethtool -K "$LAN_HOST_IF" tx on >/dev/null 2>&1
    I ethtool -K "$INET_HOST_IF" tx on >/dev/null 2>&1
    L ip addr del "$SPARE_ADDR/$LAN_PLEN" dev "$LAN_HOST_IF" 2>/dev/null
    I ip addr del "$THIRD/$INET_PLEN" dev "$INET_HOST_IF" 2>/dev/null
    net_down >/dev/null 2>&1
    rm -f "$NET_PREFIX_STATE"
    NET_PD=0 net_up fallback >/dev/null 2>&1 || echo "警告: net up fallback に失敗しました" >&2
    if [ "$FAIL" -gt 0 ]; then echo "-- mapex.log"; tail -n 40 "$TMP/mapex.log" 2>/dev/null; fi
    rm -rf "$TMP"
    testbed_exit_guard
}
trap cleanup EXIT
wait_for() { local n=$(($1 * 5)) i; shift; for ((i = 0; i < n; i++)); do "$@" >/dev/null 2>&1 && return 0; sleep 0.2; done; return 1; }
xstat() { M stats 2>/dev/null | awk -v k="$1" '$1 == k {print $2}'; }
xdp_on() { R ip -o link show "$1" | grep -q ' xdp'; }
prog_id() { R ip -o link show "$1" | sed -n 's/.*prog\/xdp id \([0-9]*\).*/\1/p'; }
logged() { grep -q "$1" "$TMP/mapex.log"; }

# 設定の [[port_forwards]] を書き直す（引数：「proto 外側ポート 内側IP 内側ポート [enabled]」を 1 件ずつ）
BASE_CONFIG=$TMP/base.toml
set_forwards() {
    cp "$BASE_CONFIG" "$NET_CONFIG"
    local f
    for f in "$@"; do
        # shellcheck disable=SC2086
        set -- $f
        printf '\n[[port_forwards]]\nname = "pf-%s-%s"\nproto = "%s"\nexternal_port = %s\ninternal_ip = "%s"\ninternal_port = %s\n' \
            "$1" "$2" "$1" "$2" "$3" "$4" >>"$NET_CONFIG"
        [ -n "${5:-}" ] && echo "enabled = $5" >>"$NET_CONFIG"
    done
    chmod 600 "$NET_CONFIG"
}
# pf <proto> <外側ポート> <キー> … mapex port-forwards --json の、その行の値
pf() {
    M port-forwards --config "$NET_CONFIG" --json 2>/dev/null | python3 -c 'import json, sys
d = json.load(sys.stdin)
for f in d["forwards"]:
    if f["proto"] == sys.argv[1] and f["external_port"] == int(sys.argv[2]):
        print(f[sys.argv[3]])' "$1" "$2" "$3"
}
pf_is() { [ "$(pf "$1" "$2" state)" = "$3" ]; }
reload() {
    local n; n=$(grep -c '設定を読み直' "$TMP/mapex.log")
    kill -HUP "$RUN_PID"
    wait_for 5 test "$(grep -c '設定を読み直' "$TMP/mapex.log")" -gt "$n"
    sleep 0.8
}
# 端末のサービス。UDP：届いた相手の「アドレス:ポート」を返す。内容が「fwd:<アドレス>:<ポート>」なら、同じソケットから
# そこへ 1 個送り、届いた応答を依頼元へ返す（開放した (IP, ポート) から外へ出たときの外側ポートの確認用）。
# TCP：接続を受けて、相手の「アドレス:ポート」を送って閉じる（tcp-echo は、閉じずに、届いた内容を返し続ける。1 本ずつ）
serve() { # <ns> <アドレス> <tcp|tcp-echo|udp> <ポート>
    ip netns exec "$1" python3 -c 'import socket, sys
a, kind, port = sys.argv[1], sys.argv[2], int(sys.argv[3])
if kind == "udp":
    u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); u.bind((a, port))
    while True:
        d, p = u.recvfrom(256)
        if d.startswith(b"fwd:"):
            _, ip, to = d.decode().split(":")
            u.sendto(b"x", (ip, int(to)))
            u.settimeout(2)
            try:
                r = u.recvfrom(256)[0]
            except OSError:
                r = b"timeout"
            u.settimeout(None)
            u.sendto(r, p)
        else:
            u.sendto(f"{p[0]}:{p[1]}".encode(), p)
t = socket.socket(); t.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); t.bind((a, port)); t.listen(16)
while True:
    c, p = t.accept(); c.sendall(f"{p[0]}:{p[1]}".encode())
    if kind == "tcp-echo":
        while True:
            d = c.recv(64)
            if not d: break
            c.sendall(d)
    c.close()' "$2" "$3" "$4" >/dev/null 2>&1 &
    PIDS+=($!)
}
# tcp_get <ns> <宛先> <ポート> … 接続して、届いた内容を出す（2 秒で打ち切る）
tcp_get() {
    nsx "$1" python3 -c 'import socket, sys
s = socket.socket(); s.settimeout(2); s.connect((sys.argv[1], int(sys.argv[2]))); print(s.recv(64).decode())' "$2" "$3" 2>/dev/null
}
# udp_get <ns> <宛先> <ポート> [内容] [送信元アドレス] … connect した UDP で送り、応答を出す（応答の送信元が宛先と同じときだけ届く）
udp_get() {
    nsx "$1" python3 -c 'import socket, sys
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.settimeout(2)
if len(sys.argv) > 4: s.bind((sys.argv[4], 0))
s.connect((sys.argv[1], int(sys.argv[2]))); s.send(sys.argv[3].encode()); print(s.recv(256).decode())' "$2" "$3" "${4:-x}" ${5:+"$5"} 2>/dev/null
}

# ---- 準備 ------------------------------------------------------------------
[ "$LAN_PHYS" = 1 ] || L ethtool -K "$LAN_HOST_IF" tx off >/dev/null
I ethtool -K "$INET_HOST_IF" tx off >/dev/null
if [ "$LAN_PHYS" != 1 ]; then ip netns exec "$NS_LAN" "$MAPEX_BIN" dummy --iface "$LAN_HOST_IF" >"$TMP/dummy-lan.log" 2>&1 & PIDS+=($!); fi
if [ "$WAN_PHYS" != 1 ]; then ip netns exec "$NS_NGN" "$MAPEX_BIN" dummy --iface "$NGN_CE_IF" >"$TMP/dummy-ngn.log" 2>&1 & PIDS+=($!); fi
I ip addr add "$THIRD/$INET_PLEN" dev "$INET_HOST_IF"
net_down >/dev/null 2>&1
export NET_PD=1
rm -f "$NET_PREFIX_STATE"
net_up xdp >"$TMP/netup.log" 2>&1 || die "net up に失敗しました: $(cat "$TMP/netup.log")"
cp "$NET_CONFIG" "$BASE_CONFIG"
serve "$NS_LAN" "$LAN_HOST_ADDR" tcp 8080
serve "$NS_LAN" "$LAN_HOST_ADDR" udp 5353
serve "$NS_LAN" "$LAN_HOST_ADDR" udp 5354
serve "$NS_INET" "$INET_HOST_ADDR" udp 7077
serve "$NS_INET" "$INET_HOST_ADDR" udp 7078
serve "$NS_INET" "$INET_HOST_ADDR" tcp-echo 8088

# ------------------------------------------------------------------------
echo "[1] 設定の検査と、差分の影響"
CV() { M config validate --file "$1" --json 2>/dev/null; }
set_forwards "tcp $EXT_T $LAN_HOST_ADDR 8080" "udp $OTHER_PSID $LAN_HOST_ADDR 5353"
out=$(CV "$NET_CONFIG")
echo "$out" | grep -q '"ok":true' && echo "$out" | grep -q '判定できない' &&
    ok "プレフィックスが無いあいだは、ポートセットに無いポートも警告にとどめる" || ng "validate（プレフィックスなし）" "$out"
P set "$CE_PREFIX" --valid-secs 3600 >"$TMP/set.log" 2>&1 || ng "prefix set" "$(cat "$TMP/set.log")"
out=$(CV "$NET_CONFIG")
echo "$out" | grep -q '"ok":false' && echo "$out" | grep -q '"key":"external_port"' && echo "$out" | grep -q '\[\[port_forwards\]\] の 2 番目 external_port = ' && echo "$out" | grep -q '"section":"port_forwards"' && echo "$out" | grep -q '自分のポートセットに無い' &&
    ok "プレフィックスがあれば、自分のポートセットに無い外側ポートは誤り（節とキーつき）" || ng "validate（PSID の違うポート）" "$out"
set_forwards "tcp $RESERVED $LAN_HOST_ADDR 8080"
out=$(CV "$NET_CONFIG")
echo "$out" | grep -q '"ok":false' && echo "$out" | grep -q '通常経路に残した' && ok "通常経路に残したポートは誤り" || ng "validate（残したポート）" "$out"
set_forwards "tcp 443 $LAN_HOST_ADDR 8080"
out=$(CV "$NET_CONFIG"); echo "$out" | grep -q '範囲の外' && ok "割り当てられない範囲のポート（443）は誤り" || ng "validate（443）" "$out"
set_forwards "tcp $EXT_T ${INET_HOST_ADDR} 8080"
out=$(CV "$NET_CONFIG"); echo "$out" | grep -q '"key":"internal_ip"' && ok "LAN の外の internal_ip は誤り" || ng "validate（internal_ip）" "$out"
set_forwards "tcp $EXT_T $LAN_HOST_ADDR 8080" "udp $EXT_U $LAN_HOST_ADDR 5353"
out=$(CV "$NET_CONFIG"); echo "$out" | grep -q '"ok":true' && ok "正しい設定は通る" || ng "validate（正しい設定）" "$(CV "$NET_CONFIG")"
out=$(M config diff --config "$BASE_CONFIG" --file "$NET_CONFIG" --json 2>&1)
echo "$out" | grep -q '"impact":{"lan_address_change":false,"link_down":false,"nat_reset":false,"reload":\["mapex-run"\],"restart":\[\]}' &&
    ok "[[port_forwards]] だけの差分：impact は reload = mapex-run（起動し直し・リンク断・NAT 表の消去なし）" || ng "config diff の impact" "$out"

# ------------------------------------------------------------------------
echo "[2] 外からの TCP・UDP と、同じ外側ポートからの応答"
ip netns exec "$NS_ROUTER" "$MAPEX_BIN" run --config "$NET_CONFIG" --net-state "$NET_STATE" \
    --gc-interval-ms 300 --udp-timeout 20 >"$TMP/mapex.log" 2>&1 &
RUN_PID=$!
wait_for 15 xdp_on "$ROUTER_LAN_IF" && wait_for 15 xdp_on "$ROUTER_WAN_IF" || die "mapex を起動できません: $(cat "$TMP/mapex.log")"
wait_carrier "$NS_ROUTER" "$ROUTER_LAN_IF" 30; wait_carrier "$NS_ROUTER" "$ROUTER_WAN_IF" 30
# WAN 側の MAC アドレスの学習が済むまで（最初の通信は通常経路を通る）
for _ in 1 2 3 4 5 6; do L ping -c 1 -W 2 "$INET_HOST_ADDR" >/dev/null 2>&1 && break; done
wait_for 10 logged 'ポート開放を更新した（入れた 2 件、外した 0 件）' && ok "mapex run が、起動時に 2 件を入れる" || ng "起動時の開放" "$(cat "$TMP/mapex.log")"
wait_for 10 pf_is tcp "$EXT_T" active && wait_for 10 pf_is udp "$EXT_U" active &&
    ok "port-forwards：2 件とも active（端末の MAC アドレスを解決済み）" || ng "port-forwards の状態" "$(M port-forwards --config "$NET_CONFIG" 2>&1)"
[ "$(xstat nat_pinned_tcp)" = 1 ] && [ "$(xstat nat_pinned_udp)" = 1 ] && [ "$(xstat nat_pinned_icmp)" = 0 ] &&
    ok "stats：nat_pinned_tcp = 1、nat_pinned_udp = 1" || ng "nat_pinned_*" "$(M stats | grep nat_)"
syn0=$(xstat wan_drop_tcp_syn)
out=$(tcp_get "$NS_INET" "$CE_IPV4" "$EXT_T")
[ "${out%:*}" = "$INET_HOST_ADDR" ] && ok "TCP：外から外側ポートへ接続でき、端末のサービスが相手のアドレスを見る（応答は同じ外側ポートから出る）" ||
    ng "TCP の開放" "応答: ${out:-なし}"
[ "$(($(xstat wan_drop_tcp_syn) - syn0))" -eq 0 ] && ok "開放したポート宛ての SYN は破棄しない" || ng "wan_drop_tcp_syn が増えた"
out=$(udp_get "$NS_INET" "$CE_IPV4" "$EXT_U")
[ "${out%:*}" = "$INET_HOST_ADDR" ] && ok "UDP：外から外側ポートへ届き、応答が同じ外側ポートから返る" || ng "UDP の開放" "応答: ${out:-なし}"
out=$(udp_get "$NS_INET" "$CE_IPV4" "$EXT_U" x "$THIRD")
[ "${out%:*}" = "$THIRD" ] && ok "UDP：別の相手からも届く（送信元を制限しない）" || ng "UDP の開放（別の相手）" "応答: ${out:-なし}"
# 開放していないプロトコルの同じポートは通さない（slot はプロトコルごと）
n0=$(xstat wan_drop_no_entry)
udp_get "$NS_INET" "$CE_IPV4" "$EXT_T" >/dev/null
[ "$(($(xstat wan_drop_no_entry) - n0))" -ge 1 ] && ok "TCP だけ開放したポートへの UDP は破棄（wan_drop_no_entry）" || ng "開放していないプロトコル"
# 端末が、開放した (IP, ポート) から外へ出る：相手を変えても同じ外側ポート
a=$(udp_get "$NS_LAN" "$LAN_HOST_ADDR" 5353 "fwd:$INET_HOST_ADDR:7077")
b=$(udp_get "$NS_LAN" "$LAN_HOST_ADDR" 5353 "fwd:$INET_HOST_ADDR:7078")
[ "$a" = "$CE_IPV4:$EXT_U" ] && [ "$b" = "$CE_IPV4:$EXT_U" ] &&
    ok "端末が同じ (IP, ポート) から外へ出ると、開放した外側ポートになる（相手 2 つ）" || ng "行き方向の外側ポート" "相手 1: ${a:-なし}、相手 2: ${b:-なし}（期待 $CE_IPV4:$EXT_U）"
# 同じ端末の、別のポートからの通信は、通常の割り当て（開放した外側ポートにならない）
c=$(udp_get "$NS_LAN" "$INET_HOST_ADDR" 7077)
[ -n "$c" ] && [ "$c" != "$CE_IPV4:$EXT_U" ] && [ "${c%:*}" = "$CE_IPV4" ] && ok "同じ端末の別のポートからの通信は、別の外側ポート" || ng "通常の割り当て" "${c:-なし}"
# ICMP エラーの往復：開放した (IP, ポート) から、待ち受けの無いポートへ送る → port unreachable が端末へ戻る
e0=$(xstat wan_nat_icmp_error)
udp_get "$NS_LAN" "$LAN_HOST_ADDR" 5353 "fwd:$INET_HOST_ADDR:7999" >/dev/null
[ "$(($(xstat wan_nat_icmp_error) - e0))" -ge 1 ] && ok "開放した外側ポートから出た通信への ICMP エラーを、端末へ戻す（wan_nat_icmp_error）" || ng "ICMP エラー"
in_u=$(pf udp "$EXT_U" in_packets); out_u=$(pf udp "$EXT_U" out_packets); in_t=$(pf tcp "$EXT_T" in_packets)
[ "${in_u:-0}" -ge 4 ] && [ "${out_u:-0}" -ge 5 ] && [ "${in_t:-0}" -ge 3 ] &&
    ok "開放ごとのパケット数（UDP in=$in_u out=$out_u、TCP in=$in_t）" || ng "開放ごとのパケット数" "$(M port-forwards --config "$NET_CONFIG" 2>&1)"

# ------------------------------------------------------------------------
echo "[3] 設定の読み直し（SIGHUP）"
id_lan=$(prog_id "$ROUTER_LAN_IF"); id_wan=$(prog_id "$ROUTER_WAN_IF")
# 通常の通信を 2 本（A・B）張り、外側ポートを控える。A の外側ポートを、次の開放に使う
L python3 -c 'import os, socket, sys, time
def q(s):
    s.sendto(b"x", (sys.argv[1], 7077))
    try:
        return s.recvfrom(64)[0].decode().split(":")[1]
    except OSError:
        return "none"
a = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); b = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
a.settimeout(2); b.settimeout(2)
print(q(a), q(b), flush=True)
for _ in range(300):
    if os.path.exists(sys.argv[2]): break
    time.sleep(0.1)
print(q(a), q(b), flush=True)' "$INET_HOST_ADDR" "$TMP/go" >"$TMP/ab.txt" 2>&1 &
AB_PID=$!
wait_for 5 test -s "$TMP/ab.txt"
read -r PA PB <"$TMP/ab.txt"
# TCP の通常の通信（読み直しの後も続くこと）
L python3 -c 'import os, socket, sys, time
s = socket.create_connection((sys.argv[1], 8088), timeout=3); s.recv(64)
for _ in range(300):
    if os.path.exists(sys.argv[2]): break
    time.sleep(0.1)
s.settimeout(3)
try:
    s.sendall(b"still-here"); print("alive" if s.recv(64) == b"still-here" else "broken")
except OSError as e:
    print("broken", e)' "$INET_HOST_ADDR" "$TMP/go" >"$TMP/tcp-alive.txt" 2>&1 &
TCP_PID=$!
sleep 0.5
# 次に開放する内側のポート（5354）から外へ出て、通常の割り当ての外側ポート（Q）を持たせておく
q=$(udp_get "$NS_LAN" "$LAN_HOST_ADDR" 5354 "fwd:$INET_HOST_ADDR:7077"); PQ=${q#*:}
# TCP の開放を外し、A の外側ポートを UDP の開放にする（UDP の EXT_U は残す）
set_forwards "udp $EXT_U $LAN_HOST_ADDR 5353" "udp ${PA:-1} $LAN_HOST_ADDR 5354"
reload
logged 'ポート開放を更新した（入れた 1 件、外した 1 件）' && ok "読み直しで、追加 1 件・削除 1 件を反映する" || ng "読み直し" "$(tail -8 "$TMP/mapex.log")"
logged '通信を切った（1 ポート）' && ok "開放する外側ポートを使っていた通信を切ったことを記録する" || ng "切った通信の記録" "$(tail -8 "$TMP/mapex.log")"
[ "$(prog_id "$ROUTER_LAN_IF")" = "$id_lan" ] && [ "$(prog_id "$ROUTER_WAN_IF")" = "$id_wan" ] && [ -n "$id_lan" ] &&
    ok "XDP は載せ直していない（プログラムの ID が同じ）" || ng "XDP が載せ直された"
out=$(udp_get "$NS_INET" "$CE_IPV4" "${PA:-1}")
[ "${out%:*}" = "$INET_HOST_ADDR" ] && ok "追加した開放（通信 A が使っていた外側ポート）に、外から届く" || ng "追加した開放" "応答: ${out:-なし}"
out=$(udp_get "$NS_INET" "$CE_IPV4" "$EXT_U")
[ "${out%:*}" = "$INET_HOST_ADDR" ] && ok "変えていない開放は、そのまま届く" || ng "変えていない開放" "応答: ${out:-なし}"
syn0=$(xstat wan_drop_tcp_syn)
tcp_get "$NS_INET" "$CE_IPV4" "$EXT_T" >/dev/null && ng "外した TCP の開放に、まだ接続できる" ||
    { [ "$(($(xstat wan_drop_tcp_syn) - syn0))" -ge 1 ] && ok "外した開放には接続できない（SYN を破棄）" || ng "外した開放（SYN が数えられていない）"; }
q2=$(udp_get "$NS_LAN" "$LAN_HOST_ADDR" 5354 "fwd:$INET_HOST_ADDR:7077")
[ -n "$PQ" ] && [ "$PQ" != "${PA:-1}" ] && [ "$q2" = "$CE_IPV4:${PA:-1}" ] && ! udp_get "$NS_INET" "$CE_IPV4" "$PQ" >/dev/null &&
    ok "開放した内側のポートが通常の割り当てで使っていた外側ポートは、期限を待たずに空く（以後は、開放した外側ポートから出る）" ||
    ng "前の外側ポートの片付け" "前 ${PQ:-なし}、開放の後 ${q2:-なし}、nat_used_udp=$(xstat nat_used_udp)"
touch "$TMP/go"; wait "$AB_PID" "$TCP_PID" 2>/dev/null
read -r PA2 PB2 < <(sed -n 2p "$TMP/ab.txt")
[ -n "${PB:-}" ] && [ "${PB2:-}" = "$PB" ] && ok "ほかの通信（B）は、同じ外側ポートのまま続く" || ng "ほかの通信" "前 ${PB:-なし} 後 ${PB2:-なし}"
[ -n "${PA2:-}" ] && [ "$PA2" != none ] && [ "$PA2" != "$PA" ] && ok "外側ポートを開放に取られた通信（A）は、別の外側ポートで通信し直せる" || ng "通信 A" "前 ${PA:-なし} 後 ${PA2:-なし}"
grep -q alive "$TMP/tcp-alive.txt" && [ "$(xstat lan_pass_tcp_no_syn)" = 0 ] && ok "TCP の通常の通信は切れない" || ng "TCP の通常の通信" "$(cat "$TMP/tcp-alive.txt") lan_pass_tcp_no_syn=$(xstat lan_pass_tcp_no_syn)"
# 読めない設定：現在の開放のまま続ける
cp "$NET_CONFIG" "$TMP/good.toml"
echo "[[port_forwards" >>"$NET_CONFIG"
kill -HUP "$RUN_PID"
wait_for 5 logged '設定を読み直せない' && kill -0 "$RUN_PID" 2>/dev/null && ok "読めない設定では、警告を記録して動き続ける" || ng "読めない設定" "$(tail -5 "$TMP/mapex.log")"
out=$(udp_get "$NS_INET" "$CE_IPV4" "$EXT_U")
[ "${out%:*}" = "$INET_HOST_ADDR" ] && ok "読めない設定のあとも、現在の開放は効いている" || ng "読めない設定のあとの開放"
cp "$TMP/good.toml" "$NET_CONFIG"
# 名前だけの変更：入れ直さない（通信を切らず、開放ごとのカウンターも続く）
in0=$(pf udp "$EXT_U" in_packets); n0=$(grep -c 'ポート開放を更新した' "$TMP/mapex.log")
sed -i 's/^name = "pf-udp-/name = "renamed-/' "$NET_CONFIG"
reload
out=$(udp_get "$NS_INET" "$CE_IPV4" "$EXT_U")
[ "$(grep -c 'ポート開放を更新した' "$TMP/mapex.log")" = "$n0" ] && [ "${out%:*}" = "$INET_HOST_ADDR" ] && [ "${in0:-0}" -ge 1 ] && [ "$(pf udp "$EXT_U" in_packets)" -gt "${in0:-0}" ] &&
    ok "名前だけの変更では、入れ直さない（記録なし。カウンターは続く）" || ng "名前だけの変更" "前 ${in0:-なし} 後 $(pf udp "$EXT_U" in_packets) $(tail -4 "$TMP/mapex.log")"
# enabled = false：外す
set_forwards "udp $EXT_U $LAN_HOST_ADDR 5353" "udp ${PA:-1} $LAN_HOST_ADDR 5354 false"
reload
pf_is udp "${PA:-1}" disabled && ! udp_get "$NS_INET" "$CE_IPV4" "${PA:-1}" >/dev/null &&
    ok "enabled = false にすると外れる（port-forwards は disabled）" || ng "enabled = false" "$(M port-forwards --config "$NET_CONFIG" 2>&1)"

# ------------------------------------------------------------------------
echo "[4] 端末の MAC アドレスが未解決"
set_forwards "udp $EXT_U $LAN_HOST_ADDR 5353" "udp $EXT_M $SPARE_ADDR 5355"
reload
wait_for 5 pf_is udp "$EXT_M" mac_unresolved && ok "端末が応答しないあいだは mac_unresolved" || ng "mac_unresolved" "$(M port-forwards --config "$NET_CONFIG" 2>&1)"
d0=$(xstat wan_drop_pin_no_l2)
udp_get "$NS_INET" "$CE_IPV4" "$EXT_M" >/dev/null
[ "$(($(xstat wan_drop_pin_no_l2) - d0))" -eq 1 ] && [ "$(pf udp "$EXT_M" drop_no_l2)" = 1 ] &&
    ok "未解決のあいだは破棄して数える（wan_drop_pin_no_l2、開放ごとの drop_no_l2）" || ng "未解決の破棄" "$(M port-forwards --config "$NET_CONFIG" 2>&1)"
L ip addr add "$SPARE_ADDR/$LAN_PLEN" dev "$LAN_HOST_IF"
serve "$NS_LAN" "$SPARE_ADDR" udp 5355
wait_for 10 pf_is udp "$EXT_M" active && ok "端末が現れると、制御側が MAC アドレスを解決する（active）" || ng "MAC アドレスの解決" "$(M port-forwards --config "$NET_CONFIG" 2>&1)"
out=$(udp_get "$NS_INET" "$CE_IPV4" "$EXT_M")
[ "${out%:*}" = "$INET_HOST_ADDR" ] && ok "解決の後は、外から届く" || ng "解決の後の開放" "応答: ${out:-なし}"

# ------------------------------------------------------------------------
echo "[5] NAT 表が満杯のとき"
I python3 "$TESTBED_DIR/tools/flows.py" server udp "$INET_HOST_ADDR" 9701 "$TMP/peers.txt" >/dev/null 2>&1 & PIDS+=($!)
I python3 "$TESTBED_DIR/tools/flows.py" server udp "$INET_HOST_ADDR" 9702 "$TMP/peers2.txt" >/dev/null 2>&1 & PIDS+=($!)
sleep 0.5
# ここまでの通常の通信（[2]〜[4]）が片付くのを待つ（タイムアウト 20 秒）。片付けの途中の slot が残っていると、
# あふれた通信がその slot を使い回そうとしてやり直しになり、満杯（lan_drop_full）として数えられない
pins_only() { [ "$(xstat nat_used_udp)" = "$(xstat nat_pinned_udp)" ]; }
wait_for 30 pins_only; sleep 2
# 同じ相手へ 240 本：空いている slot をすべて使い、残りは割り当てられない（同じ相手との使い回しはできない）
f0=$(xstat lan_drop_full_udp)
out=$(L python3 "$TESTBED_DIR/tools/flows.py" client udp "$INET_HOST_ADDR" 9701 240 3 2>&1)
used=$(xstat nat_used_udp); full=$(($(xstat lan_drop_full_udp) - f0)); n1=$(grep -c . "$TMP/peers.txt")
[ "$used" = 224 ] && [ "$full" -ge 18 ] && [ "$n1" -ge 200 ] && [ "$n1" -le 222 ] &&
    ok "UDP の配列が満杯（nat_used_udp = 224。うち固定 2）。同じ相手への通信は $n1 本まで割り当て、残りは破棄して数えた" ||
    ng "満杯にできていない" "$out nat_used_udp=$used lan_drop_full_udp +$full lan_drop_race=$(xstat lan_drop_race) 外側ポート $n1 個。使われなかった外側ポート: $(python3 -c 'import sys
used = {int(l.split()[1]) for l in open(sys.argv[1]) if l.strip()}
psid = int(sys.argv[2])
print(*[p for p in (a * 4096 + psid * 16 + j for a in range(1, 15) for j in range(16)) if p not in used])' "$TMP/peers.txt" "$CE_PSID" 2>&1)（[3] の A=${PA:-} A の後=${PA2:-} B=${PB:-} Q=${PQ:-}、開放 $EXT_U $EXT_M）"
# 別の相手へ 60 本：使い回しで割り当てる
s0=$(xstat lan_new_shared_udp)
out=$(L python3 "$TESTBED_DIR/tools/flows.py" client udp "$INET_HOST_ADDR" 9702 60 3 2>&1)
shared=$(($(xstat lan_new_shared_udp) - s0))
echo "$out" | grep -q 'ok=60 ' && [ "$shared" -ge 50 ] && ok "満杯のあいだの別の相手への 60 本は、使い回しで割り当てた（lan_new_shared_udp +$shared）" ||
    ng "使い回し" "$out lan_new_shared_udp +$shared"
if cat "$TMP/peers.txt" "$TMP/peers2.txt" | awk '{print $2}' | grep -qx -e "$EXT_U" -e "$EXT_M"; then
    ng "固定の slot の外側ポートが、通常の通信に使われた"
else
    ok "固定の slot の外側ポートは、通常の割り当てにも使い回しにも使われていない"
fi
out=$(udp_get "$NS_INET" "$CE_IPV4" "$EXT_U")
[ "${out%:*}" = "$INET_HOST_ADDR" ] && ok "満杯のあいだも、開放したポートへ外から届く" || ng "満杯のあいだの開放" "応答: ${out:-なし}"
# タイムアウト（20 秒）の後：通常の通信は片付けられ、固定の slot は残る
sleep 24
[ "$(xstat nat_pinned_udp)" = 2 ] && [ "$(xstat nat_used_udp)" -le 4 ] && ok "片付けの後も、固定の slot は残る（nat_pinned_udp = 2、nat_used_udp = $(xstat nat_used_udp)）" ||
    ng "片付けの後" "nat_pinned_udp=$(xstat nat_pinned_udp) nat_used_udp=$(xstat nat_used_udp)"
out=$(udp_get "$NS_INET" "$CE_IPV4" "$EXT_U")
[ "${out%:*}" = "$INET_HOST_ADDR" ] && ok "タイムアウトを過ぎても、開放は効いている" || ng "タイムアウトの後の開放" "応答: ${out:-なし}"

# ------------------------------------------------------------------------
echo "[6] プレフィックスの変更"
nsx "$NS_NGN" ip -6 route replace "$NEW_PREFIX" via "$ROUTER_WAN_LL" dev "$NGN_CE_IF" 2>/dev/null
P set "$NEW_PREFIX" --valid-secs 3600 >"$TMP/set2.log" 2>&1 || ng "prefix set（変更）" "$(cat "$TMP/set2.log")"
wait_for 10 logged 'ポート開放 2 件は、外側ポートが自分のポートセット' && ok "PSID が変わると、外れた開放を入れずに警告を記録する" || ng "プレフィックスの変更の警告" "$(tail -8 "$TMP/mapex.log")"
pf_is udp "$EXT_U" not_in_port_set && [ "$(xstat nat_pinned_udp)" = 0 ] && ok "port-forwards は not_in_port_set、固定の slot は無い" ||
    ng "プレフィックスの変更の後の状態" "$(M port-forwards --config "$NET_CONFIG" 2>&1)"
grep '警告' "$TMP/mapex.log" | grep -q "$EXT_U\|$LAN_HOST_ADDR" && ng "警告の行に値が出ている" "$(grep '警告' "$TMP/mapex.log" | tail -3)" || ok "警告の行には、ポートとアドレスを書かない（値は次の行）"
P set "$CE_PREFIX" --valid-secs 3600 >"$TMP/set3.log" 2>&1 || ng "prefix set（戻す）" "$(cat "$TMP/set3.log")"
nsx "$NS_NGN" ip -6 route del "$NEW_PREFIX" 2>/dev/null
wait_for 10 pf_is udp "$EXT_U" active && ok "元のプレフィックスに戻ると、入れ直す" || ng "入れ直し" "$(M port-forwards --config "$NET_CONFIG" 2>&1)"
for _ in 1 2 3 4 5 6; do L ping -c 1 -W 2 "$INET_HOST_ADDR" >/dev/null 2>&1 && break; done
out=$(udp_get "$NS_INET" "$CE_IPV4" "$EXT_U")
[ "${out%:*}" = "$INET_HOST_ADDR" ] && ok "入れ直した開放に、外から届く" || ng "入れ直した開放" "応答: ${out:-なし}"

# ------------------------------------------------------------------------
echo "[7] 通知するイベントの記録"
# [5] で、UDP の配列が満杯になり、破棄と使い回しが起きている
[ "$(grep -c '使い回しが始まった（UDP）' "$TMP/mapex.log")" = 1 ] && ok "使い回しの開始を、1 回だけ記録する（UDP）" || ng "使い回しの開始の記録" "$(grep -c '使い回しが始まった' "$TMP/mapex.log") 回"
[ "$(grep -c '新しい通信のパケットを破棄した（UDP。' "$TMP/mapex.log")" = 1 ] && ok "割り当てできずに破棄したことを、1 回だけ記録する（UDP。件数つき）" ||
    ng "破棄の記録" "$(grep '破棄した' "$TMP/mapex.log")"
grep '使い回しが始まった\|パケットを破棄した\|リンクが' "$TMP/mapex.log" | grep -q '[0-9]\.[0-9]\|:' && ng "イベントの行にアドレスが出ている" "$(grep '使い回しが始まった\|パケットを破棄した' "$TMP/mapex.log")" ||
    ok "イベントの行に、アドレスとポートを書かない"
# リンクダウン：端末の側の IF を down にして作る。down にすると端末の経路も消えるので、控えておいて入れ直す（testbed だけの事情）。
# 物理ポートの構成では行わない（相手が同じ機械の別のポートとは限らないため）
if [ "$LAN_PHYS" = 1 ]; then
    ok "（物理ポートの構成：リンクダウンの確認は行わない）"; ok "（同上）"
else
    lan_routes=$(L ip route show dev "$LAN_HOST_IF" | grep -v 'proto kernel' | sed 's/ linkdown//')
    L ip link set "$LAN_HOST_IF" down
    wait_for 5 logged 'LAN の IF（.*）のリンクが落ちた' && ok "LAN のリンクダウンを記録する" || ng "リンクダウンの記録" "$(tail -n 3 "$TMP/mapex.log")"
    L ip link set "$LAN_HOST_IF" up
    while read -r r; do [ -n "$r" ] && L ip route replace $r dev "$LAN_HOST_IF"; done <<<"$lan_routes"
    wait_for 5 logged 'LAN の IF（.*）のリンクが復旧した' && wait_for 10 L ping -c 1 -W 1 "$INET_HOST_ADDR" && ok "復旧を記録する（復旧の後、端末から通信できる）" ||
        ng "復旧の記録" "$(tail -n 3 "$TMP/mapex.log")"
fi

# ------------------------------------------------------------------------
echo "[8] 検証器が調べた命令数（表示だけ）"
M verifier 2>&1 | sed 's/^/    /'
drops="lan_drop_error=$(xstat lan_drop_error) wan_drop_error=$(xstat wan_drop_error) lan_drop_race=$(xstat lan_drop_race)"
[ "$drops" = "lan_drop_error=0 wan_drop_error=0 lan_drop_race=0" ] && ok "確認のあいだ、表の不整合による破棄は無い（$drops）" || ng "表の不整合による破棄" "$drops"
stop_run
wait_for 5 test -z "$(prog_id "$ROUTER_LAN_IF")" && ok "mapex run は SIGTERM で終わる" || ng "mapex run が終わらない"

echo "結果: PASS $PASS / FAIL $FAIL"
testbed_finish "$PASS" "$FAIL" 55
