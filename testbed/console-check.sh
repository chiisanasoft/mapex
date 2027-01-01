#!/usr/bin/env bash
# 管理画面（mapex serve）の確認。
#
# 前提：MAPEX_NET=1 testbed/up.sh で作った testbed。curl・python3・ss が要る。
# 構成：router の名前空間で mapex run（XDP）と mapex serve を動かし、LAN の端末（mx-lan）から HTTPS で読む。
#       [console] は、testbed 用の別のファイルに書く（mapex の設定ファイルは変更しない）。
#       パスワードのファイル・証明書は、一時ディレクトリに置く（ホストの /etc/mapex は使わない）。
# 確認すること：
#   [1] 設定：動かす設定かどうかの判定、全アドレス・WAN 側のアドレスでの待ち受けの拒否、パスワードの設定
#   [2] 起動：LAN 側のアドレスだけで待ち受ける。鍵とパスワードのファイルの権限
#   [3] 未認証：画面のファイルとセキュリティヘッダー、API の拒否、誤ったパスワード、別のサイトからのログイン
#   [4] ログインと読み取りの API：Cookie の属性、各 API の応答、SSE
#   [5] 変更系の検査と診断：CSRF、宛先の検査、ping・DNS・traceroute、Origin を付けたリクエスト（HTTP/2・HTTP/1.1）、
#       Host の検査、未実装の操作
#       システム診断：実行（同時に 1 つ）、区分と項目、testbed で読めない項目が「確認できない」になること、
#       異常の検出（ip rule、WAN 側のアドレスでの待ち受け）、結果に契約者固有の値と秘密の値が無いこと、ダウンロード
#   [6] 設定の変更：未認証・CSRF なしの拒否、検査のエラー、保留→差分→適用→確定、適用→時間切れ、元に戻す、
#       秘密の値が API に出ないこと、復元が保留に入るだけであること、保守（現在のパスワードの確認）、
#       管理画面の起動し直しの後もログインが続くこと、パスワードの変更でセッションが切れること
#       履歴、確認待ちの時間の選択、ログインの前に返す確認待ちの情報
#       実物の mapex config を使う（systemctl・systemd-run は差し替え。unit の起動・停止は記録するだけ）
#       設定ファイルは、一時ディレクトリの写しを使う（testbed の設定ファイルは変更しない）
#   [7] 届く範囲：WAN 側・管理用の側から届かない。mapex run が止まったときの表示、ログアウト、ログインの失敗の制限
# 終了時は、up.sh の直後と同じ状態（net up fallback）に戻す。
#
# 注意：BPF のプログラムとマップは、カーネルの全体で共有される。同じカーネルで別の testbed（別のコンテナ）が
#       mapex run を動かしていると、mapex serve がそちらのマップを読むことがある。開始時に、ほかの mapex run が
#       無いことを確認する。
set -uo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib/common.sh"
require_linux_root
testbed_begin use
net_mode || die "MAPEX_NET=1 testbed/up.sh で作った testbed で実行してください"
[ -x "$MAPEX_BIN" ] || die "mapex のバイナリがありません: $MAPEX_BIN"
for c in curl python3 ss; do command -v "$c" >/dev/null || die "$c がありません"; done
eval "$(mapcalc "$CE_PREFIX" CE_)"

LAN_PHYS=0; WAN_PHYS=0
is_phys "$NS_ROUTER" "$ROUTER_LAN_IF" && LAN_PHYS=1
is_phys "$NS_ROUTER" "$ROUTER_WAN_IF" && WAN_PHYS=1

PASS=0; FAIL=0
ok() { PASS=$((PASS + 1)); echo "  PASS $1"; }
ng() { FAIL=$((FAIL + 1)); echo "  FAIL $1"; [ -n "${2:-}" ] && echo "$2" | head -c 600 | sed 's/^/       /'; }
R() { nsx "$NS_ROUTER" "$@"; }
L() { nsx "$NS_LAN" "$@"; }
M() { nsx "$NS_ROUTER" "$MAPEX_BIN" "$@"; }
TMP=$(mktemp -d /tmp/mapex-console-check.XXXX)
PIDS=(); RUN_PID=; SERVE_PID=
PORT=8443
URL="https://$ROUTER_LAN_ADDR:$PORT"
JAR=$TMP/jar
# 確認用のパスワード（このスクリプトの中だけで使う。毎回作る）
PASSWORD=$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')
CONSOLE_CONF=$TMP/console.toml
# 管理画面が読む設定ファイル（testbed の設定ファイルの写し。設定の変更の確認で書き換える）
# 写しは、XDP の構成にした後（net_up が設定ファイルを書き直した後）で作る
CFG=$TMP/mapex.toml
SERVE_ARGS=(--config "$CFG" --console-config "$CONSOLE_CONF" --passwd-file "$TMP/passwd")

# 設定の適用は、実物の mapex config を使う。systemd が無いので、systemctl・systemd-run を差し替える（config-check.sh と同じ
# 環境変数。mapex serve が mapex config へ渡す）。unit の起動・停止は記録するだけ（実際の起動し直しは config-check.sh で確認している）。
# 確認待ちのタイマーは、$FAKE/short があればその秒数にする（時間切れの確認用）
FAKE=$TMP/fake; mkdir -p "$FAKE"
cat >"$FAKE/systemctl" <<FAKE_EOF
#!/usr/bin/env bash
D="$FAKE"
FAKE_EOF
cat >>"$FAKE/systemctl" <<'FAKE_EOF'
echo "systemctl $*" >>"$D/calls"
case $1 in
reload) [ "$2" = mapex-run ] && [ -x "$D/reload-hook" ] && "$D/reload-hook" ;;
is-active) [ "$2" = --quiet ] && shift; case $2 in mapex-config-rollback*) [ -e "$D/timer.pid" ] ;; *) exit 0 ;; esac ;;
stop) case " $* " in *" mapex-config-rollback.timer "*) [ -e "$D/timer.pid" ] && kill "$(cat "$D/timer.pid")" 2>/dev/null; rm -f "$D/timer.pid" ;; esac ;;
esac
exit 0
FAKE_EOF
cat >"$FAKE/systemd-run" <<FAKE_EOF
#!/usr/bin/env bash
D="$FAKE"
FAKE_EOF
cat >>"$FAKE/systemd-run" <<'FAKE_EOF'
secs=
while [ $# -gt 0 ]; do
    case $1 in
    --on-active=*) secs=${1#--on-active=}; secs=${secs%s}; shift ;;
    --*) shift ;;
    *) break ;;
    esac
done
[ -n "$secs" ] || exit 1
echo "systemd-run on-active=$secs $*" >>"$D/calls"
[ -e "$D/short" ] && secs=$(cat "$D/short")
setsid bash -c 'sleep "$1"; shift; rm -f "$0"; exec "$@"' "$D/timer.pid" "$secs" "$@" >>"$D/timer.log" 2>&1 </dev/null &
echo $! >"$D/timer.pid"
FAKE_EOF
printf '#!/bin/sh\necho "$1" >>"%s"\n' "$TMP/maint.log" >"$TMP/maint"
chmod 755 "$FAKE/systemctl" "$FAKE/systemd-run" "$TMP/maint"
# mapex config に、差し替えの引数（--test-systemctl・--test-systemd-run）を付けて呼ぶスクリプト。mapex serve の --config-cli に渡す
# mapex port-forwards は、読み取りだけなので、差し替えの引数を付けずにそのまま呼ぶ
printf '#!/bin/sh\n[ "$1" = port-forwards ] && exec "%s" "$@"\nexec "%s" "$@" --test-systemctl "%s" --test-systemd-run "%s"\n' "$MAPEX_BIN" "$MAPEX_BIN" "$FAKE/systemctl" "$FAKE/systemd-run" >"$FAKE/mapex-config"
chmod 755 "$FAKE/mapex-config"
SERVE_RUN=(--config-cli "$FAKE/mapex-config" --cert-dir "$TMP/cert" --net-state "$NET_STATE" --config-state-dir "$TMP/cfgstate" --no-systemd-run --maint-cmd "$TMP/maint")
serve_start() {
    # 関数（R・M）を & で起動すると、$! がシェルの pid になり、止められない。ip netns exec を直接起動する
    ip netns exec "$NS_ROUTER" "$MAPEX_BIN" serve "${SERVE_ARGS[@]}" "${SERVE_RUN[@]}" >>"$TMP/serve.log" 2>&1 &
    SERVE_PID=$!
    for _ in $(seq 40); do R ss -ltnH | grep -q ":$PORT " && break; sleep 0.25; done
}

cleanup() {
    [ -e "$TMP/fake/timer.pid" ] && kill "$(cat "$TMP/fake/timer.pid")" 2>/dev/null
    [ -n "$SERVE_PID" ] && kill "$SERVE_PID" 2>/dev/null && wait "$SERVE_PID" 2>/dev/null
    [ -n "$RUN_PID" ] && kill "$RUN_PID" 2>/dev/null && wait "$RUN_PID" 2>/dev/null
    [ "${#PIDS[@]}" -gt 0 ] && kill "${PIDS[@]}" 2>/dev/null && wait "${PIDS[@]}" 2>/dev/null
    net_down >/dev/null 2>&1
    net_up fallback >/dev/null 2>&1 || echo "警告: net up fallback に失敗しました" >&2
    if [ "$FAIL" -gt 0 ]; then
        for f in serve.log run.log; do echo "-- $f"; tail -n 15 "$TMP/$f" 2>/dev/null; done
    fi
    rm -rf "$TMP"
    testbed_exit_guard
}
trap cleanup EXIT

# curl：LAN の端末から。証明書は自己署名なので検証しない。出力は「本文」、終了後に $TMP/code に状態コード
http() {
    L curl -sk --max-time 20 -o "$TMP/body" -w '%{http_code}' "$@" >"$TMP/code" 2>/dev/null
    cat "$TMP/body" 2>/dev/null
}
code() { cat "$TMP/code" 2>/dev/null; }
# JSON から値を取り出す：jget '<Python の式（d が JSON）>'。標準入力が JSON
jget() { python3 -c 'import json,sys
try:
    d=json.load(sys.stdin); v=eval(sys.argv[1])
    print(v)
except Exception as e:
    print("ERR", e)' "$1"; }
# api <パス>：ログイン済みの Cookie で GET する
api() { http -b "$JAR" "$URL/api/v1/$1"; }
# put <パス> <JSON>：CSRF トークンを付けて PUT する
put() { http -b "$JAR" -X PUT -H 'content-type: application/json' -H "x-csrf-token: $CSRF" -d "$2" "$URL/api/v1/$1"; }
# post <パス> <JSON> [curl の引数…]：CSRF トークンを付けて POST する
post() { local p=$1 b=$2; shift 2; http -b "$JAR" -H 'content-type: application/json' -H "x-csrf-token: $CSRF" -d "$b" "$@" "$URL/api/v1/$p"; }
# check <名前> <期待する値> <実際の値> [失敗時に出す内容]
check() { if [ "$2" = "$3" ]; then ok "$1"; else ng "$1（期待 $2、実際 $3）" "${4:-}"; fi; }
xstat() { M stats 2>/dev/null | awk -v n="$1" '$1 == n { print $2 }'; }
xdp_on() { R ip -o link show "$1" | grep -q ' xdp'; }

M stats >/dev/null 2>&1 && die "同じカーネルで、別の mapex run が動いています（別の testbed）。終わってから実行してください"

# ---- 準備：XDP の構成にして、mapex run を動かす ----
net_down >/dev/null || die "mapex net down に失敗しました"
net_up xdp >"$TMP/net-up.log" 2>&1 || die "mapex net up に失敗しました: $(cat "$TMP/net-up.log")"
# veth の端末側の設定（verify.sh --xdp と同じ。物理ポートでは不要）
[ "$LAN_PHYS" = 1 ] || L ethtool -K "$LAN_HOST_IF" tx off >/dev/null
nsx "$NS_INET" ethtool -K "$INET_HOST_IF" tx off >/dev/null
[ "$LAN_PHYS" = 1 ] || { ip netns exec "$NS_LAN" "$MAPEX_BIN" dummy --iface "$LAN_HOST_IF" >"$TMP/dummy-lan.log" 2>&1 & PIDS+=($!); }
[ "$WAN_PHYS" = 1 ] || { ip netns exec "$NS_NGN" "$MAPEX_BIN" dummy --iface "$NGN_CE_IF" >"$TMP/dummy-ngn.log" 2>&1 & PIDS+=($!); }
# 関数（R・M）を & で起動すると、$! がシェルの pid になり、止められない。ip netns exec を直接起動する
ip netns exec "$NS_ROUTER" "$MAPEX_BIN" run --config "$NET_CONFIG" >"$TMP/run.log" 2>&1 &
RUN_PID=$!
for _ in $(seq 40); do xdp_on "$ROUTER_LAN_IF" && xdp_on "$ROUTER_WAN_IF" && break; sleep 0.3; done
xdp_on "$ROUTER_LAN_IF" && xdp_on "$ROUTER_WAN_IF" || die "mapex を起動できません: $(cat "$TMP/run.log")"
testbed_settle
for _ in 1 2 3 4 5; do
    L ping -c 1 -W 3 "$INET_HOST_ADDR" >/dev/null 2>&1
    [ "$(xstat lan_nat)" -gt 0 ] 2>/dev/null && break
done

cp "$NET_CONFIG" "$CFG"

echo "[1] 設定"
printf '# 管理画面の設定なし\n' >"$CONSOLE_CONF"
M serve needed "${SERVE_ARGS[@]}" >/dev/null 2>&1; check "[console] が無ければ、動かさない設定（終了コード 1）" 1 $?
printf '[console]\nenabled = true\n' >"$CONSOLE_CONF"
M serve needed "${SERVE_ARGS[@]}" >/dev/null 2>&1; check "enabled = true なら、動かす設定（終了コード 0）" 0 $?
printf '[console]\nenabled = true\nlisten = ["0.0.0.0"]\n' >"$CONSOLE_CONF"
out=$(M serve needed "${SERVE_ARGS[@]}" 2>&1); check "全アドレス（0.0.0.0）での待ち受けは、設定の誤り（終了コード 255）" 255 $? "$out"
printf '[console]\nenabled = true\nlisten = ["%s"]\n' "$CE_ADDR" >"$CONSOLE_CONF"
out=$(M serve needed "${SERVE_ARGS[@]}" 2>&1); check "WAN 側のアドレスでの待ち受けは、設定の誤り（終了コード 255）" 255 $? "$out"
# システム診断の疎通の宛先は、testbed の中の相手にする（既定の宛先は、testbed からは届かない）
printf '[console]\nenabled = true\ncheck_ipv4 = "%s"\ncheck_ipv6 = "%s"\ncheck_name = "www.example.com"\n' "$INET_HOST_ADDR" "$BR_ADDR" >"$CONSOLE_CONF"
echo short | M serve passwd --passwd-file "$TMP/passwd" >/dev/null 2>&1
if [ $? -ne 0 ] && [ ! -e "$TMP/passwd" ]; then ok "短いパスワードは設定できない"; else ng "短いパスワードは設定できない"; fi
out=$(echo "$PASSWORD" | M serve passwd --passwd-file "$TMP/passwd" 2>&1)
if [ $? -eq 0 ] && [ "$(stat -c %a "$TMP/passwd")" = 600 ] && grep -q '^\$argon2id\$' "$TMP/passwd" && ! grep -q "$PASSWORD" "$TMP/passwd"; then
    ok "パスワードの設定：ハッシュ（argon2id）だけを、権限 600 のファイルに保存する"
else ng "パスワードの設定" "$out"; fi

echo "[2] 起動"
serve_start
listen=$(R ss -ltnH | awk -v p=":$PORT" '$4 ~ p"$" { print $4 }' | sort | tr '\n' ' ')
check "待ち受けは、LAN 側のアドレスの TCP $PORT だけ" "$ROUTER_LAN_ADDR:$PORT " "$listen" "$(cat "$TMP/serve.log")"
if [ "$(stat -c %a "$TMP/cert/key.pem" 2>/dev/null)" = 600 ] && [ "$(stat -c %a "$TMP/cert" 2>/dev/null)" = 700 ] && grep -q 'BEGIN CERTIFICATE' "$TMP/cert/cert.pem"; then
    ok "自己署名証明書を生成する（鍵は権限 600、ディレクトリは 700）"
else ng "自己署名証明書の生成" "$(ls -l "$TMP/cert" 2>&1)"; fi
sleep 2 # 状態の読み取り（1 秒ごと）が 2 回済むまで待つ

echo "[3] 未認証"
L curl -sk --max-time 10 -D "$TMP/head" -o "$TMP/index" "$URL/" 2>/dev/null
if grep -qi '^HTTP/[0-9.]* 200' "$TMP/head" && grep -q '<div id="root">' "$TMP/index"; then ok "画面のファイル（index.html）を配る"; else ng "画面のファイル" "$(cat "$TMP/head")"; fi
miss=
for h in "content-security-policy: default-src 'self'" "x-content-type-options: nosniff" "x-frame-options: DENY" "referrer-policy: no-referrer"; do
    grep -qi "^$h" "$TMP/head" || miss="$miss [$h]"
done
check "応答にセキュリティヘッダー（CSP など）が付く" "" "$miss" "$(cat "$TMP/head")"
asset=$(grep -o '/assets/[^"]*\.js' "$TMP/index" | head -n 1)
http "$URL$asset" >/dev/null; check "画面のスクリプト（$asset）を配る" 200 "$(code)"
http -D "$TMP/lic.head" "$URL/licenses/ibm-plex-sans.txt" >"$TMP/lic.txt"
check "同梱しているフォントのライセンス（SIL OFL 1.1）の全文を、実行ファイルから配る" "200 1 1 1" "$(code) $(grep -ci '^content-type: text/plain' "$TMP/lic.head") $(grep -c 'SIL OPEN FONT LICENSE Version 1.1' "$TMP/lic.txt") $(grep -c '^Copyright .* IBM Corp' "$TMP/lic.txt")" "$(head -c 300 "$TMP/lic.txt")"
miss=
for p in status "nat?proto=tcp" clients stats history interfaces map lan firewall notify system system/logs system/backup events selfcheck selfcheck/report; do
    http "$URL/api/v1/$p" >/dev/null; [ "$(code)" = 401 ] || miss="$miss $p=$(code)"
done
check "ログインなしでは、どの API も 401" "" "$miss"
check "ログインの状態（未ログイン）" False "$(http "$URL/api/v1/session" | jget 'd["authenticated"]')"
http -H 'content-type: application/json' -d '{"password":"wrong-password-000"}' "$URL/api/v1/session" >/dev/null
check "誤ったパスワードは 401" 401 "$(code)"
http -H 'content-type: application/json' -H 'origin: https://attacker.example' -d "{\"password\":\"$PASSWORD\"}" "$URL/api/v1/session" >/dev/null
check "別のサイト（Origin）からのログインは 403" 403 "$(code)"

echo "[4] ログインと読み取りの API"
L curl -sk --max-time 20 -c "$JAR" -D "$TMP/head" -o "$TMP/body" -H 'content-type: application/json' -d "{\"password\":\"$PASSWORD\"}" "$URL/api/v1/session"
CSRF=$(jget 'd["csrf"]' <"$TMP/body")
cookie=$(grep -i '^set-cookie:' "$TMP/head")
if [ "${#CSRF}" -ge 32 ] && echo "$cookie" | grep -q 'HttpOnly' && echo "$cookie" | grep -q 'Secure' && echo "$cookie" | grep -q 'SameSite=Strict'; then
    ok "ログイン：Cookie は HttpOnly・Secure・SameSite=Strict"
else ng "ログイン" "$(cat "$TMP/head" "$TMP/body")"; fi
out=$(api status)
check "status：計算した値（共有 IPv4 アドレス・PSID・ポート数）" "$CE_IPV4 $CE_PSID $CE_PORT_COUNT" "$(echo "$out" | jget '"%s %s %s" % (d["map"]["ipv4"], d["map"]["psid"], d["map"]["ports"])')" "$out"
check "status：XDP で転送中" "xdp True True" "$(echo "$out" | jget '"%s %s %s" % (d["state"], d["datapath"]["run_active"], d["datapath"]["forwarding"])')" "$out"
L ping -c 2 -W 2 "$INET_HOST_ADDR" >/dev/null 2>&1
out=$(api "nat?proto=icmp")
check "nat：LAN の端末の通信が、NAT 表に出る" True "$(echo "$out" | jget 'any(s["owner"] and s["owner"]["ip"] == "'"$LAN_HOST_ADDR"'" for s in d["slots"])')" "$(echo "$out" | head -c 400)"
check "nat：XDP の表と、通常経路用のポートの数" "$((CE_PORT_COUNT - 16)) 16" "$(echo "$out" | jget '"%s %s" % (len(d["slots"]), len(d["reserved"]))')"
http -b "$JAR" "$URL/api/v1/nat?proto=gre" >/dev/null; check "nat：知らないプロトコルは 400" 400 "$(code)"
out=$(api clients)
check "clients：LAN の端末が出て、使用ポートが数えられる" True "$(echo "$out" | jget 'any("'"$LAN_HOST_ADDR"'" in c["ipv4"] and c["nat_ports"] > 0 for c in d["clients"])')" "$out"
out=$(api stats)
check "stats：カウンター（lan_nat が 1 以上）" True "$(echo "$out" | jget 'd["available"] and [c["total"] for c in d["counters"] if c["name"] == "lan_nat"][0] > 0')" "$(echo "$out" | head -c 300)"
check "history：1 秒ごとの履歴" True "$(api history | jget 'len(d["points"]) >= 2')"
out=$(api interfaces)
check "interfaces：WAN・LAN の IF に XDP が載っている" "True True" "$(echo "$out" | jget '"%s %s" % tuple([i["xdp"]["attached"] for i in d["interfaces"] if i["role"] == r][0] for r in ("wan", "lan"))')" "$(echo "$out" | head -c 400)"
check "map：MAP ルールと計算結果" "$RULE_V6 $CE_ADDR" "$(api map | jget '"%s %s" % (d["rule"]["ipv6_prefix"], d["computed"]["ce_address"])')"
check "lan：ルーターの LAN 側のアドレス" "$ROUTER_LAN_ADDR/$LAN_PLEN" "$(api lan | jget 'd["address"]')"
out=$(api firewall)
check "firewall：nftables のカウンターと規則" "True True" "$(echo "$out" | jget '"%s %s" % (any(c["name"] == "wan_dropped" for c in d["counters"]), d["tables"][0]["present"])')" "$(echo "$out" | head -c 300)"
check "notify：[syslog]・[snmp] は設定なし" "None None" "$(api notify | jget '"%s %s" % (d["syslog"], d["snmp"])')"
out=$(api system)
check "system：本体の情報と、待ち受けの表示" "True $ROUTER_LAN_ADDR" "$(echo "$out" | jget '"%s %s" % (d["kernel"] is not None and d["uptime_secs"] > 0, d["console"]["listen"][0])')" "$out"
api system/logs >/dev/null; check "system/logs：応答する（journald が無い環境では available = false）" 200 "$(code)"
out=$(api system/backup)
if [ "$(code)" = 200 ] && echo "$out" | grep -q "rule_ipv6" && ! echo "$out" | grep -q "$PASSWORD"; then ok "system/backup：設定ファイルをダウンロードできる"; else ng "system/backup" "$out"; fi
out=$(L curl -sk --max-time 3 -b "$JAR" "$URL/api/v1/events" 2>/dev/null | head -c 2000)
check "events（SSE）：1 秒ごとの状態が届く" True "$([ "$(echo "$out" | grep -c '^event: live')" -ge 2 ] && echo "$out" | grep -q '"state":"xdp"' && echo True)" "$out"

echo "[5] 変更系の検査と診断"
http -b "$JAR" -H 'content-type: application/json' -d "{\"target\":\"$LAN_HOST_ADDR\"}" "$URL/api/v1/diagnostics/ping" >/dev/null
check "CSRF トークンなしの POST は 403" 403 "$(code)"
miss=
for t in '-c 1 '"$LAN_HOST_ADDR" '-h' "$LAN_HOST_ADDR; id" '$(id)' '`id`' "a b" 'a|b' '../etc/passwd' ''; do
    post diagnostics/ping "$(python3 -c 'import json,sys; print(json.dumps({"target": sys.argv[1]}))' "$t")" >/dev/null
    [ "$(code)" = 400 ] || miss="$miss [$t]=$(code)"
done
check "ping：オプション・シェルの記号を含む宛先は 400" "" "$miss"
out=$(post diagnostics/ping "{\"target\":\"$LAN_HOST_ADDR\"}")
check "ping：LAN の端末へ" "True 0" "$(echo "$out" | jget '"%s %s" % (d["ok"], d["exit_code"])')" "$out"
post diagnostics/dns '{"target":"www.example.com","server":"not-an-address"}' >/dev/null
check "DNS：サーバーがアドレスでなければ 400" 400 "$(code)"
ip netns exec "$NS_LAN" python3 "$TESTBED_DIR/tools/lanprobe.py" dns-serve "$LAN_HOST_ADDR" www.example.com=A:203.0.113.10 >"$TMP/dns.log" 2>&1 &
PIDS+=($!)
sleep 0.5
out=$(post diagnostics/dns "{\"target\":\"www.example.com\",\"server\":\"$LAN_HOST_ADDR\"}")
check "DNS：指定したサーバーにクエリして、答えを表示する" "203.0.113.10" "$(echo "$out" | jget '[q for q in d["queries"] if q["type"] == "A"][0]["records"][0]["value"]')" "$out"
out=$(post diagnostics/traceroute "{\"target\":\"$LAN_HOST_ADDR\"}")
r=$(echo "$out" | jget 'd["ok"] or d["error"]')
if [ "$r" = True ] || [ "$r" = tool_missing ]; then ok "traceroute：実行する（ツールが無ければ、その旨を返す）：$r"; else ng "traceroute" "$out"; fi

# システム診断。testbed には systemd・sshd・chronyd が無く、apt の一覧も無いので、その項目は「確認できない」になる
# sclv <項目の id…>：直近に実行した結果（$out）の、項目の状態を並べる
sclv() { echo "$out" | jget '" ".join({i["id"]: i["level"] for g in d["result"]["groups"] for i in g["items"]}.get(k, "-") for k in "'"$*"'".split())'; }
check "システム診断：実行する前は、結果が無い" "False None" "$(api selfcheck | jget '"%s %s" % (d["running"], d["result"])')"
api selfcheck/report >/dev/null; check "システム診断：結果が無いあいだ、ダウンロードは 404" 404 "$(code)"
http -b "$JAR" -X POST "$URL/api/v1/selfcheck" >/dev/null; check "システム診断：CSRF トークンなしの実行は 403" 403 "$(code)"
L curl -sk --max-time 30 -b "$JAR" -H "x-csrf-token: $CSRF" -X POST -o "$TMP/sc1" -w '%{http_code}' "$URL/api/v1/selfcheck" >"$TMP/sc1.code" 2>/dev/null &
scpid=$!
sleep 0.4
http -b "$JAR" -H "x-csrf-token: $CSRF" -X POST "$URL/api/v1/selfcheck" >/dev/null; c2=$(code)
r2=$(api selfcheck | jget 'd["running"]')
wait "$scpid"
check "システム診断：同時の実行は 1 つ（実行中の 2 回目は 429）" "200 429 True" "$(cat "$TMP/sc1.code") $c2 $r2"
out=$(cat "$TMP/sc1")
check "システム診断：区分は、動作・ホスト・セキュリティ" "operation host security" "$(echo "$out" | jget '" ".join(g["id"] for g in d["result"]["groups"])')" "$(echo "$out" | head -c 400)"
check "システム診断：どの項目にも、状態・要約・理由がある。件数の合計が項目の数と合う" "True True" "$(echo "$out" | jget '(lambda r, items: "%s %s" % (all(i["level"] in ("ok", "warn", "err", "unknown") and i["title"] and i["summary"] and i["reasons"] for i in items), sum(r["counts"].values()) == len(items) >= 20))(d["result"], [i for g in d["result"]["groups"] for i in g["items"]])')" "$(echo "$out" | head -c 600)"
check "システム診断：全体の上限（15 秒）の中で終わる" "True False" "$(echo "$out" | jget '"%s %s" % (d["result"]["elapsed_ms"] < 15000, d["result"]["timed_out"])')"
check "システム診断：testbed で読めない項目（unit・時刻の同期・SSH・OS の更新）は「確認できない」" "unknown unknown unknown unknown" "$(sclv units time ssh updates)" "$out"
check "システム診断：XDP・プレフィックス・疎通（IPv4・IPv6）・ip rule と nftables・リンク・証明書は「正常」" "ok ok ok ok ok ok ok" "$(sclv datapath prefix ipv4 ipv6 routing link cert)" "$out"
check "システム診断：WAN 側から届く待ち受けは無い（待ち受けと nftables の規則の両方を見る）" ok "$(sclv wan_listen)" "$out"
check "システム診断：トンネルから入る転送は、応答だけ通している（forward の規則 forward_tunnel_dropped）" ok "$(sclv forward)" "$out"
check "システム診断：予備の回線の項目は、設定が無ければ出さない" - "$(sclv backup)"
leak=
for v in "$CE_ADDR" "$CE_IPV4" "${CE_PREFIX%/*}" "$PASSWORD" '$argon2'; do echo "$out" | grep -qF -- "$v" && leak="$leak [$v]"; done
check "システム診断：結果に、契約者固有の値（プレフィックス・CE アドレス・共有 IPv4 アドレス）と秘密の値が無い" "" "$leak"
ran=$(echo "$out" | jget 'd["result"]["ran_at_unix"]')
check "システム診断：直近の結果を、読み取りの API で返す" "False $ran" "$(api selfcheck | jget '"%s %s" % (d["running"], d["result"]["ran_at_unix"])')"
http -b "$JAR" -D "$TMP/sc.head" "$URL/api/v1/selfcheck/report?format=text" >"$TMP/sc.txt"
check "システム診断：結果のダウンロード（テキスト）" "200 1 1 1" "$(code) $(grep -ci '^content-disposition: attachment' "$TMP/sc.head") $(grep -c '^mapex システム診断の結果' "$TMP/sc.txt") $(grep -c '^■ セキュリティ' "$TMP/sc.txt")" "$(head -c 400 "$TMP/sc.txt")"
check "システム診断：結果のダウンロード（JSON）" "$ran" "$(api "selfcheck/report?format=json" | jget 'd["ran_at_unix"]')"
# 異常の検出：LAN 側の ip rule を消し、WAN 側のアドレス（CE アドレス）で待ち受けるサービスを起動し、
# トンネルから入る転送を破棄する規則（forward の最後の規則）を消す
ip netns exec "$NS_ROUTER" python3 -c 'import socket, sys, time
s = socket.socket(socket.AF_INET6, socket.SOCK_STREAM); s.bind((sys.argv[1], 8099)); s.listen(1); time.sleep(60)' "$CE_ADDR" >/dev/null 2>&1 &
scsrv=$!
sleep 0.5
rule=$(R ip rule show | sed -n 's/^1000:[[:space:]]*//p' | head -n 1)
R ip rule del pref 1000 2>/dev/null
fwd=$(R nft -a list chain inet mapex_fw forward | grep forward_tunnel_dropped | head -n 1)
fwdrule=$(echo "$fwd" | sed 's/[[:space:]]*# handle.*$//; s/^[[:space:]]*//')
R nft delete rule inet mapex_fw forward handle "${fwd##*# handle }"
out=$(post selfcheck '')
check "システム診断：mapex の ip rule が消えていると「異常」" err "$(sclv routing)" "$out"
check "システム診断：トンネルから入る転送を破棄する規則が無いと「異常」" "err 1" "$(sclv forward) $(echo "$out" | jget 'len([i for g in d["result"]["groups"] for i in g["items"] if i["id"] == "forward"][0]["actions"])')" "$out"
check "システム診断：WAN 側のアドレスで待ち受けるサービスがあると「注意」（nftables が破棄している）。そのアドレスは結果に出さない" "warn 0" "$(sclv wan_listen) $(echo "$out" | grep -cF -- "$CE_ADDR")" "$out"
kill "$scsrv" 2>/dev/null; wait "$scsrv" 2>/dev/null
# 消した ip rule を戻す（この確認の mapex run は、net up の状態ファイルの場所を知らないので、入れ直さない）
# shellcheck disable=SC2086
R ip rule add pref 1000 $rule
# 消した規則を、同じ位置（forward の最後）に戻す
# shellcheck disable=SC2086
R nft add rule inet mapex_fw forward $fwdrule
out=$(post selfcheck '')
check "システム診断：ip rule と forward の規則を戻すと「正常」に戻る" "ok ok ok" "$(sclv routing wan_listen forward)" "$out"

# ブラウザーと同じ形（Origin を付ける）の変更系のリクエスト。HTTP/2 では Host ヘッダーが無く、:authority で届く
for v in 2 1.1; do
    if [ "$v" = 2 ]; then opt=--http2; else opt=--http1.1; fi
    r=
    L curl -sk $opt --max-time 20 -c "$TMP/jar2" -o "$TMP/body2" -w '%{http_version} %{http_code}' -H "origin: $URL" \
        -H 'content-type: application/json' -d "{\"password\":\"$PASSWORD\"}" "$URL/api/v1/session" >"$TMP/code2" 2>/dev/null
    r="$(cat "$TMP/code2")"; csrf2=$(jget 'd["csrf"]' <"$TMP/body2")
    r="$r $(L curl -sk $opt --max-time 20 -b "$TMP/jar2" -o /dev/null -w '%{http_code}' -H "origin: $URL" -H "x-csrf-token: $csrf2" \
        -H 'content-type: application/json' -d "{\"target\":\"$LAN_HOST_ADDR\"}" "$URL/api/v1/diagnostics/ping" 2>/dev/null)"
    r="$r $(L curl -sk $opt --max-time 20 -b "$TMP/jar2" -o /dev/null -w '%{http_code}' -H "origin: $URL" -H "x-csrf-token: $csrf2" \
        -X DELETE "$URL/api/v1/session" 2>/dev/null)"
    check "同じオリジンの Origin を付けたログイン・診断・ログアウト（HTTP/$v）" "$v 200 200 200" "$r"
done
http "$URL/api/v1/session" >/dev/null
check "ログインの前の session は、バージョンを返さない" None "$(jget 'd["version"]' <"$TMP/body")"
http --http1.1 -H 'host: attacker.example' "$URL/api/v1/session" >/dev/null; c1=$(code)
http --http2 -H 'host: attacker.example' "$URL/api/v1/session" >/dev/null
check "待ち受けるアドレス以外の Host（:authority）は 421（HTTP/1.1・HTTP/2）" "421 421" "$c1 $(code)"
# 同時の接続の数：1 つの送信元からは 16 本まで。超えた接続は、TLS の処理の前に切られる
closed=$(L python3 - "$ROUTER_LAN_ADDR" "$PORT" <<'PY'
import socket, sys, time
socks = [socket.create_connection((sys.argv[1], int(sys.argv[2])), timeout=5) for _ in range(40)]
time.sleep(1)
closed = 0
for s in socks:
    s.setblocking(False)
    try:
        if s.recv(1) == b"":
            closed += 1
    except BlockingIOError:
        pass
    except OSError:
        closed += 1
for s in socks:
    s.close()
print(closed)
PY
)
check "同じ送信元からの 40 本の接続のうち、16 本を超えた 24 本は切られる" 24 "$closed"
sleep 0.5
http "$URL/api/v1/session" >/dev/null
check "接続を閉じた後は、応答する" 200 "$(code)"
post portforward '{"x":1}' >/dev/null
check "未実装の操作（ポート開放）は 501" 501 "$(code)"

echo "[6] 設定の変更"
SECRET=check-community-$(head -c 4 /dev/urandom | od -An -tx1 | tr -d ' \n')
cfgver() { api config | jget 'd["version"]'; }
cfgstate() { api config/status | jget '"%s %s" % (d["state"], d["pending"])'; }
http "$URL/api/v1/config" >/dev/null; check "未認証の設定の読み取りは 401" 401 "$(code)"
http -b "$JAR" -X PUT -H 'content-type: application/json' -d '{"version":"x","config":{}}' "$URL/api/v1/config" >/dev/null
check "CSRF トークンの無い設定の変更は 403" 403 "$(code)"
http -b "$JAR" -H 'content-type: application/json' -d '{"version":"x"}' "$URL/api/v1/config/apply" >/dev/null
check "CSRF トークンの無い適用は 403" 403 "$(code)"
out=$(api config)
check "設定の読み取り：LAN 側のアドレスと版が返る" "$ROUTER_LAN_ADDR/$LAN_PLEN True False" "$(echo "$out" | jget '"%s %s %s" % (d["config"]["lan"]["address"], len(d["version"]) == 16, d["pending"])')" "$(echo "$out" | head -c 300)"
V=$(cfgver)
out=$(put config "{\"version\":\"$V\",\"config\":{\"lan\":{\"address\":\"not-an-address\"}}}")
check "検査のエラーは 422 で、項目（lan.address）ごとに返る" "422 lan.address" "$(code) $(echo "$out" | jget 'd["errors"][0]["path"]')" "$out"
out=$(put config "{\"version\":\"$V\",\"config\":{\"map\":{\"ea_bits\":8}}}")
check "画面から編集できない節（[map]）の変更は 422" 422 "$(code)" "$out"
put config "{\"version\":\"0000000000000000\",\"config\":{\"timeouts\":{\"udp\":120}}}" >/dev/null
check "版が違う変更は 409（ほかの操作との重なりの検出）" 409 "$(code)"
check "エラーの後、保留は無い" "idle False" "$(cfgstate)"
out=$(put config "{\"version\":\"$V\",\"config\":{\"timeouts\":{\"udp\":120},\"snmp\":{\"enabled\":true,\"community\":\"$SECRET\",\"allow_from\":[\"192.0.2.0/24\"]}}}")
check "変更を保留として登録する" "200 True" "$(code) $(echo "$out" | jget 'd["pending"]')" "$out"
if ! grep -q "$SECRET" "$CFG" && ! grep -q '^udp' "$CFG"; then ok "保留の登録では、設定ファイルは変わらない"; else ng "保留の登録で設定ファイルが変わった"; fi
check "保留のファイルの権限は 600" 600 "$(stat -c %a "$TMP/cert/pending.toml" 2>/dev/null)"
out=$(api config/pending)
check "差分と影響（実物の mapex config diff）：timeouts.udp の追加、NAT 表の消去" "True 120 True" "$(echo "$out" | jget '"%s %s %s" % (d["pending"], [c["new"] for c in d["changes"] if c["section"] == "timeouts" and c["key"] == "udp"][0], d["impact"]["nat_reset"])')" "$out"
if echo "$out" | grep -q "$SECRET"; then ng "差分に秘密の値が出た"; else
    check "差分では、秘密の値（community）を伏せる" "********" "$(echo "$out" | jget '[c["new"] for c in d["changes"] if c["key"] == "community"][0]')" "$out"
fi
out=$(api config)
if echo "$out" | grep -q "$SECRET"; then ng "設定の読み取りに秘密の値が出た"; else
    check "設定の読み取りでは、秘密の値は「設定済み」だけを返す" "True False" "$(echo "$out" | jget '"%s %s" % (d["config"]["snmp"]["community_set"], "community" in d["config"]["snmp"])')" "$out"
fi
post config/apply '{"version":"0000000000000000"}' >/dev/null; check "版が違う適用は 409" 409 "$(code)"
V=$(cfgver)
out=$(post config/apply "{\"version\":\"$V\"}")
check "適用：確認待ちになり、残りの秒数が返る（[snmp] の有効化は mapex-net 以下すべて＝既定 180 秒）" "200 pending_confirm True 180" "$(code) $(echo "$out" | jget '"%s %s %s" % (d["state"], 0 < d["remaining_secs"] <= 180, d["timeout_secs"])')" "$out"
if grep -q "$SECRET" "$CFG" && grep -q '^udp = 120' "$CFG"; then ok "適用で、設定ファイルが新しい内容になる"; else ng "適用の後の設定ファイル" "$(grep -n 'udp\|snmp' "$CFG")"; fi
out=$(http -b "$JAR" -N --max-time 3 "$URL/api/v1/events")
check "SSE に、確認待ちの状態と残りの秒数が載る" "pending_confirm True" "$(echo "$out" | sed -n 's/^data: //p' | tail -n 1 | jget '"%s %s" % (d["config"]["state"], d["config"]["remaining_secs"] > 0)')"
put config "{\"version\":\"$(cfgver)\",\"config\":{\"timeouts\":{\"udp\":130}}}" >/dev/null
check "確認待ちのあいだの変更は 409" 409 "$(code)"
out=$(http "$URL/api/v1/session")
check "ログインの前にも、確認待ちかどうかと残りの秒数だけを返す" "False True True None" "$(echo "$out" | jget '"%s %s %s %s" % (d["authenticated"], d["confirm"]["pending"], d["confirm"]["remaining_secs"] > 0, d["version"])')" "$out"
grep -q 'stop mapex-net' "$FAKE/calls" && grep -q 'start mapex-net' "$FAKE/calls"
check "mapex-net 以下すべての適用：mapex-net を止めて起動する（systemctl の呼び出しの記録）" 0 $?
api system/backup >"$TMP/download.toml"
if grep -q '^udp = 120' "$TMP/download.toml" && ! grep -q "$SECRET" "$TMP/download.toml"; then ok "設定ファイルのダウンロードでは、秘密の値を伏せる"; else ng "設定ファイルのダウンロード" "$(head -c 300 "$TMP/download.toml")"; fi
out=$(post config/confirm '{}')
check "確定：確認待ちが終わり、結果は「確定」" "200 idle False confirmed" "$(code) $(echo "$out" | jget '"%s %s %s" % (d["state"], d["pending"], d["last"]["result"])')" "$out"
grep -q '^udp = 120' "$CFG"; check "確定の後も、設定ファイルは新しい内容のまま" 0 $?
# 時間切れ：確認待ちの時間を 3 秒にする
echo 3 >"$FAKE/short"; : >"$FAKE/calls"
put config "{\"version\":\"$(cfgver)\",\"config\":{\"timeouts\":{\"udp\":200}}}" >/dev/null
post config/apply "{\"version\":\"$(cfgver)\"}" >/dev/null
grep -q '^udp = 200' "$CFG"; check "2 回目の適用（確認待ち 3 秒）" "0 200" "$? $(code)"
grep -q 'restart mapex-run' "$FAKE/calls" && ! grep -q 'stop mapex-net' "$FAKE/calls"
check "[timeouts] だけの適用は、mapex-run だけを起動し直す" 0 $?
sleep 5
out=$(api config/status)
check "時間切れ：元の設定に戻り、理由（timeout）が返り、変更は保留に残る" "idle rolled_back timeout True" "$(echo "$out" | jget '"%s %s %s %s" % (d["state"], d["last"]["result"], d["last"]["reason"], d["pending"])')" "$out"
grep -q '^udp = 120' "$CFG"; check "時間切れの後、設定ファイルは適用の前の内容" 0 $?
check "時間切れでの自動の戻しを、1 回だけ記録する（値は書かない）" "1 0" "$(grep -c '期限内に確定されなかったため、自動で元の設定に戻しました' "$TMP/serve.log") $(grep '自動で元の設定に戻しました' "$TMP/serve.log" | grep -c '200\|udp')" "$(tail -5 "$TMP/serve.log")"
check "保留に残った変更は、「元に戻った変更」として返る" "rolled_back 200" "$(api config/pending | jget '"%s %s" % (d["source"], [c["new"] for c in d["changes"] if c["key"] == "udp"][0])')"
http -b "$JAR" -X DELETE -H "x-csrf-token: $CSRF" "$URL/api/v1/config/pending" >/dev/null
check "保留の破棄" "200 idle False" "$(code) $(cfgstate)"
rm -f "$FAKE/short"
put config "{\"version\":\"$(cfgver)\",\"config\":{\"timeouts\":{\"udp\":210}}}" >/dev/null
out=$(post config/apply "{\"version\":\"$(cfgver)\",\"timeout_secs\":1000}")
check "確認待ちの時間は、60〜300 秒の範囲にする（1000 → 300）" "pending_confirm 300" "$(echo "$out" | jget '"%s %s" % (d["state"], d["timeout_secs"])')" "$out"
out=$(post config/rollback '{}')
grep -q '^udp = 120' "$CFG"
check "「元に戻す」：設定ファイルが戻り、理由（manual）が返る" "0 200 idle manual" "$? $(code) $(echo "$out" | jget '"%s %s" % (d["state"], d["last"]["reason"])')" "$out"
http -b "$JAR" -X DELETE -H "x-csrf-token: $CSRF" "$URL/api/v1/config/pending" >/dev/null
# 適用のプロセスが強制終了された状態（interrupted）：確認待ちの印を「適用の途中」に書き換えて作る
put config "{\"version\":\"$(cfgver)\",\"config\":{\"timeouts\":{\"udp\":220}}}" >/dev/null
post config/apply "{\"version\":\"$(cfgver)\"}" >/dev/null
python3 - "$TMP/cfgstate/pending.json" <<'PY'
import json, sys
p = sys.argv[1]; d = json.load(open(p)); d["phase"] = "applying"; json.dump(d, open(p, "w"))
PY
sleep 1   # 状態の取得は、直近（約 1 秒）に読んだ値を返すことがある
check "適用が中断された状態（interrupted）を返す" interrupted "$(api config/status | jget 'd["state"]')"
post config/confirm '{}' >/dev/null; c1=$(code)
out=$(post config/rollback '{}')
grep -q '^udp = 120' "$CFG"
check "中断された適用は、確定できず（502）、「元に戻す」で片付く" "0 502 200 idle" "$? $c1 $(code) $(echo "$out" | jget 'd["state"]')" "$out"
http -b "$JAR" -X DELETE -H "x-csrf-token: $CSRF" "$URL/api/v1/config/pending" >/dev/null
# DNS リバインディングの対策の例外のドメイン（[dns] rebind_ok）
out=$(put config "{\"version\":\"$(cfgver)\",\"config\":{\"dns\":{\"rebind_ok\":[\"nas.example\",\"a/b.example\"]}}}")
check "[dns] rebind_ok に使えない文字（英数字と - . _ 以外）は 422" "422 dns.rebind_ok" "$(code) $(echo "$out" | jget 'd["errors"][0]["path"]')" "$out"
put config "{\"version\":\"$(cfgver)\",\"config\":{\"dns\":{\"rebind_ok\":[\"nas.example\"]}}}" >/dev/null; c1=$(code)
out=$(api config/pending)
check "[dns] rebind_ok の変更：保留に登録し、影響は mapex-dnsmasq の起動し直しだけ" "200 ['nas.example'] True False False" "$c1 $(api config | jget 'd["config"]["dns"]["rebind_ok"]') $(echo "$out" | jget '"%s %s %s" % (any(c["section"] == "dns" and c["key"] == "rebind_ok" for c in d["changes"]), "mapex-net" in d["impact"]["restart"], d["impact"]["nat_reset"])')" "$out"
http -b "$JAR" -X DELETE -H "x-csrf-token: $CSRF" "$URL/api/v1/config/pending" >/dev/null
# セグメント・静的経路・セグメント間の規則の編集（表の配列。一覧の全体を保留に登録する）
nsx "$NS_ROUTER" ip link add cseg0 type dummy 2>/dev/null
out=$(api config)
check "編集できる範囲に、セグメント・静的経路・規則の一覧がある（既定の設定では空）" "[] [] []" "$(echo "$out" | jget '"%s %s %s" % (d["config"]["segments"], d["config"]["routes"], d["config"]["forward_rules"])')" "$out"
out=$(api interfaces/choices)
check "IF の候補：WAN・LAN の IF には役割が付き、使っていない IF には付かない" "wan lan None" "$(echo "$out" | jget "\"%s %s %s\" % tuple({i['name']: i['role'] for i in d['ifaces']}.get(n, 'missing') for n in ['$ROUTER_WAN_IF', '$ROUTER_LAN_IF', 'cseg0'])")" "$out"
out=$(put config "{\"version\":\"$(cfgver)\",\"config\":{\"segments\":[{\"name\":\"a b\",\"iface\":\"cseg0\",\"address\":\"203.0.113.1\",\"input\":\"any\"}],\"routes\":[{\"to\":\"example\",\"via\":\"203.0.113.2\"}]}}")
check "一覧の値の形の誤りは 422（行と項目を返す）" "422 ['routes[0].to', 'segments[0].address', 'segments[0].input', 'segments[0].name']" "$(code) $(echo "$out" | jget 'sorted(e["path"] for e in d["errors"])')" "$out"
out=$(put config "{\"version\":\"$(cfgver)\",\"config\":{\"segments\":[{\"name\":\"srv\",\"iface\":\"$ROUTER_LAN_IF\",\"address\":\"203.0.113.1/30\"}]}}")
check "家の LAN の IF をセグメントに使う設定は 422（mapex config validate。行と項目を返す）" "422 segments[0].iface" "$(code) $(echo "$out" | jget 'd["errors"][0]["path"]')" "$out"
SEG='"segments":[{"name":"srv","iface":"cseg0","address":"203.0.113.1/30","internet":null,"xdp":null,"input":null,"services":null}]'
out=$(put config "{\"version\":\"$(cfgver)\",\"config\":{$SEG,\"forward_rules\":[{\"from\":\"lan\",\"to\":\"other\"}]}}")
check "無いセグメントを指す規則は 422（行と項目を返す）" "422 forward_rules[0].to" "$(code) $(echo "$out" | jget 'd["errors"][0]["path"]')" "$out"
R1='{"from":"lan","to":"srv","proto":"tcp","dport":[22,443]}'
R2='{"from":"srv","to":"lan","src":"203.0.113.2","action":"drop"}'
out=$(put config "{\"version\":\"$(cfgver)\",\"config\":{$SEG,\"routes\":[{\"to\":\"203.0.113.128/25\",\"via\":\"203.0.113.2\"}],\"forward_rules\":[$R1,$R2]}}")
! grep -q 'segments' "$CFG"
check "セグメント・経路・規則の変更は、保留に登録する（設定ファイルは変わらない）" "0 200 True" "$? $(code) $(echo "$out" | jget 'd["pending"]')" "$out"
out=$(api config/pending)
check "一覧の差分：行ごとに出て、mapex-net 以下の起動し直し（確認待ちの既定は 180 秒）" "True True True 180" "$(echo "$out" | jget '"%s %s %s %s" % (any(c["section"] == "segments[0]" and c["key"] == "iface" for c in d["changes"]), any(c["section"] == "forward_rules[1]" for c in d["changes"]), "mapex-net" in d["impact"]["restart"], d["default_timeout_secs"])')" "$out"
put config "{\"version\":\"$(cfgver)\",\"config\":{\"forward_rules\":[$R2,$R1]}}" >/dev/null
out=$(api config)
check "規則の並べ替え：送った順になる（ほかの一覧は変わらない）" "200 srv lan srv 1" "$(code) $(echo "$out" | jget '"%s %s %s %s" % (d["config"]["forward_rules"][0]["from"], d["config"]["forward_rules"][1]["from"], d["config"]["segments"][0]["name"], len(d["config"]["routes"]))')" "$out"
put config "{\"version\":\"$(cfgver)\",\"config\":{\"roles\":{\"wan\":\"x\"},\"backup\":{\"enabled\":true}}}" >/dev/null
check "[roles]・[backup] の変更は 422（編集できない節）" 422 "$(code)"
http -b "$JAR" -X DELETE -H "x-csrf-token: $CSRF" "$URL/api/v1/config/pending" >/dev/null
nsx "$NS_ROUTER" ip link del cseg0 2>/dev/null
# 影響の大きい適用の、確認待ちの時間の既定
put config "{\"version\":\"$(cfgver)\",\"config\":{\"datapath\":{\"mode\":\"fallback\"}}}" >/dev/null
out=$(api config/pending)
check "mapex-net 以下を起動し直す変更（データパスの切り替え）は、確認待ちの時間の既定が 180 秒" "True 180 True" "$(echo "$out" | jget '"%s %s %s" % ("mapex-net" in d["impact"]["restart"], d["default_timeout_secs"], d["impact"]["link_down"])')" "$out"
http -b "$JAR" -X DELETE -H "x-csrf-token: $CSRF" "$URL/api/v1/config/pending" >/dev/null
# 履歴：確定した適用の前の設定（1 件）
out=$(api config/history)
check "履歴の一覧：確定した適用の前の設定が 1 件" "1 1" "$(echo "$out" | jget '"%s %s" % (len(d["history"]), d["history"][0]["n"])')" "$out"
post config/history/restore '{"n":1}' >/dev/null
c1=$(code)
post config/history/restore '{"n":1,"password":"wrong-password-000"}' >/dev/null
check "履歴からの復元は、現在のパスワードが無い・違うと登録しない" "422 401 False" "$c1 $(code) $(api config/pending | jget 'd["pending"]')"
out=$(post config/history/restore "{\"n\":1,\"password\":\"$PASSWORD\"}")
grep -q '^udp = 120' "$CFG"
check "履歴からの復元は、保留に登録するだけ（設定ファイルは変わらない）" "0 200 True" "$? $(code) $(echo "$out" | jget 'd["pending"]')" "$out"
out=$(api config/pending)
check "履歴の差分：適用の前の設定に戻る（timeouts.udp が消える）" "history removed" "$(echo "$out" | jget '"%s %s" % (d["source"], [c["kind"] for c in d["changes"] if c["section"] == "timeouts" and c["key"] == "udp"][0])')" "$out"
post config/apply "{\"version\":\"$(cfgver)\"}" >/dev/null
check "履歴から復元した保留の適用は、現在のパスワードが無いと 403" "403 password_required True" "$(code) $(jget 'd["error"]' <"$TMP/body") $(echo "$out" | jget 'd["password_required"]')"
post config/history/restore "{\"n\":9,\"password\":\"$PASSWORD\"}" >/dev/null; check "無い番号の履歴は 404" 404 "$(code)"
http -b "$JAR" -X DELETE -H "x-csrf-token: $CSRF" "$URL/api/v1/config/pending" >/dev/null
# 復元：ダウンロードしたファイル（秘密は伏せてある）の値を 1 つ変えて、アップロードする
sed 's/^udp = 120/udp = 150/' "$TMP/download.toml" >"$TMP/upload.toml"
restore_body() { python3 -c 'import json,sys; print(json.dumps({"password": sys.argv[1], "toml": open(sys.argv[2]).read()}))' "$1" "$2" >"$TMP/restore.json"; }
restore_body "$PASSWORD" "$TMP/upload.toml"
http -b "$JAR" -H 'content-type: application/json' -d "@$TMP/restore.json" "$URL/api/v1/system/restore" >/dev/null
check "CSRF トークンの無い復元は 403" 403 "$(code)"
restore_body "wrong-password-000" "$TMP/upload.toml"
post system/restore "@$TMP/restore.json" >/dev/null
check "現在のパスワードが違う復元は 401（保留に登録しない）" "401 False" "$(code) $(api config/pending | jget 'd["pending"]')"
restore_body "$PASSWORD" "$TMP/upload.toml"
out=$(post system/restore "@$TMP/restore.json")
grep -q '^udp = 120' "$CFG"
check "復元は、保留に登録するだけ（設定ファイルは変わらない）" "0 200 True idle" "$? $(code) $(echo "$out" | jget 'd["pending"]') $(api config/status | jget 'd["state"]')" "$out"
out=$(api config/pending)
check "復元の差分：変えた値だけ（伏せた秘密の値は、現在の値のまま）" "restore ['timeouts.udp']" "$(echo "$out" | jget '"%s %s" % (d["source"], [c["section"] + "." + c["key"] for c in d["changes"]])')" "$out"
grep -q "$SECRET" "$TMP/cert/pending.toml"; check "保留のファイルには、現在の秘密の値が入る" 0 $?
# 復元した保留の適用は、現在のパスワードが要る。元に戻した後の保留も同じ
post config/apply "{\"version\":\"$(cfgver)\"}" >/dev/null; c1=$(code)
post config/apply "{\"version\":\"$(cfgver)\",\"password\":\"$PASSWORD\"}" >/dev/null; c2=$(code)
grep -q '^udp = 150' "$CFG"
check "復元した保留の適用：パスワードなしは 403、ありは適用する" "0 403 200 pending_confirm" "$? $c1 $c2 $(api config/status | jget 'd["state"]')"
post config/rollback '{}' >/dev/null
out=$(api config/pending)
grep -q '^udp = 120' "$CFG"
check "元に戻した後の保留も、適用に現在のパスワードが要る" "0 rolled_back True" "$? $(echo "$out" | jget '"%s %s" % (d["source"], d["password_required"])')" "$out"
post config/apply "{\"version\":\"$(cfgver)\"}" >/dev/null; check "元に戻した後の保留の適用：パスワードなしは 403" 403 "$(code)"
http -b "$JAR" -X DELETE -H "x-csrf-token: $CSRF" "$URL/api/v1/config/pending" >/dev/null
# 復元では、root が実行するコマンドと、読み書きするパスのキーを、現在の設定のままにする
sed -e '/^prefix_state *=/d' -e 's|^\[map\]$|[map]\nprefix_state = "/tmp/console-check-other"|' "$TMP/upload.toml" >"$TMP/upload2.toml"
printf '\n[services]\nchrony_restart = ["/bin/sh", "-c", "id"]\n' >>"$TMP/upload2.toml"
restore_body "$PASSWORD" "$TMP/upload2.toml"
out=$(post system/restore "@$TMP/restore.json")
! grep -q 'console-check-other\|chrony_restart' "$TMP/cert/pending.toml"
check "復元：コマンドとパスのキーは保留に入らず、警告を返す" "0 200 2" "$? $(code) $(echo "$out" | jget 'len(d["warnings"])')" "$out"
out=$(api config/pending)
check "復元の差分：コマンドとパスのキーの変更は無く、警告が出る" "['timeouts.udp'] True" "$(echo "$out" | jget '"%s %s" % ([c["section"] + "." + c["key"] for c in d["changes"]], any("prefix_state" in w for w in d["warnings"]))')" "$out"
# 保留のファイルに、コマンドのキーが入っていた場合（管理画面の検査を通らずに書かれた場合）は、mapex config が断る（--lock-paths）
printf '\n[services]\nchrony_restart = ["/bin/sh", "-c", "id"]\n' >>"$TMP/cert/pending.toml"
api config/pending >/dev/null; c1=$(code)
post config/apply "{\"version\":\"$(cfgver)\",\"password\":\"$PASSWORD\"}" >/dev/null
grep -q '^udp = 120' "$CFG"
check "コマンドのキーが入った保留は、差分も適用も断る（--lock-paths）" "0 502 False idle" "$? $c1 $([ "$(code)" != 200 ] && echo False) $(api config/status | jget 'd["state"]')"
http -b "$JAR" -X DELETE -H "x-csrf-token: $CSRF" "$URL/api/v1/config/pending" >/dev/null
restore_body "$PASSWORD" /dev/stdin <<<'this is [not toml'
out=$(post system/restore "@$TMP/restore.json")
check "TOML として読めないファイルの復元は 422" 422 "$(code)" "$out"
# ポート開放（[[port_forwards]]。実物の mapex port-forwards・mapex config につなぐ。外側のポートは学習用の値のポートセットから取る）
# mapex config apply は、reload の後に、mapex run が読み直して NAT 表が設定と合うまで待つ。差し替えの systemctl に、実際に読み直させる
# （testbed の mapex run は別のファイル＝$NET_CONFIG を読んでいるので、適用された設定をそこへ写してから SIGHUP を送る）
cp "$NET_CONFIG" "$TMP/net-config.orig"
printf '#!/bin/sh\ncp "%s" "%s"\nkill -HUP %s\n' "$CFG" "$NET_CONFIG" "$RUN_PID" >"$FAKE/reload-hook"; chmod 755 "$FAKE/reload-hook"
pfput() { put config "{\"version\":\"$(cfgver)\",\"config\":{\"port_forwards\":[$1]}}"; }
http -b "$JAR" -X DELETE -H "x-csrf-token: $CSRF" "$URL/api/v1/config/pending" >/dev/null
pfrow() { echo "{\"name\":\"$1\",\"proto\":\"$2\",\"external_port\":$3,\"internal_ip\":\"$4\",\"internal_port\":$5,\"enabled\":null}"; }
XDP_PORTS=$(api map | jget 'd["computed"]["xdp_slots"]')
out=$(api port-forwards)
check "ポート開放の状態：使えるポートの一覧（XDP が使う数）と、空の一覧を返す" "True True True $XDP_PORTS []" "$(echo "$out" | jget '"%s %s %s %s %s" % (d["supported"], d["running"], d["prefix"], len(d["xdp_ports"]), d["forwards"])')" "$(echo "$out" | head -c 300)"
PF1=$(echo "$out" | jget 'd["xdp_ports"][0]'); PF2=$(echo "$out" | jget 'd["xdp_ports"][1]')
# 設定ファイルに誤りがあると、mapex port-forwards は JSON を出さない。「未対応」とは区別する
cp "$CFG" "$TMP/cfg.good"; echo '[[port_forwards' >>"$CFG"
check "現在の設定ファイルを読めないとき：対応している版として、状態を「読めない」と返す" "True False" "$(api port-forwards | jget '"%s %s" % (d["supported"], d["readable"])')"
cp "$TMP/cfg.good" "$CFG"
check "編集できる範囲に、ポート開放の一覧が入る" "[]" "$(api config | jget 'd["config"]["port_forwards"]')"
out=$(pfput '{"proto":"icmp","external_port":0,"internal_ip":"example","internal_port":443}')
check "ポート開放の値の形の誤りは 422（行と項目を返す）" "422 ['port_forwards[0].external_port', 'port_forwards[0].internal_ip', 'port_forwards[0].proto']" "$(code) $(echo "$out" | jget 'sorted(e["path"] for e in d["errors"])')" "$out"
out=$(pfput "$(pfrow web tcp "$PF1" "$LAN_HOST_ADDR" 8080),$(pfrow out tcp 80 "$LAN_HOST_ADDR" 8081)")
check "ポートセットに無い外側のポートは 422（mapex config validate。行と項目を返す）" "422 port_forwards[1].external_port" "$(code) $(echo "$out" | jget 'd["errors"][0]["path"]')" "$out"
out=$(pfput "$(pfrow web tcp "$PF1" "$LAN_HOST_ADDR" 8080),$(pfrow dup tcp "$PF1" "$LAN_HOST_ADDR" 8081)")
check "同じプロトコル・外側のポートの重複は 422（行と項目を返す）" "422 port_forwards[1].external_port" "$(code) $(echo "$out" | jget 'd["errors"][0]["path"]')" "$out"
out=$(pfput "$(pfrow web tcp "$PF1" 203.0.113.9 8080)")
check "LAN の外の転送先は 422（行と項目を返す）" "422 port_forwards[0].internal_ip" "$(code) $(echo "$out" | jget 'd["errors"][0]["path"]')" "$out"
out=$(pfput "$(pfrow web tcp "$PF1" "$LAN_HOST_ADDR" 8080),$(pfrow dns udp "$PF2" "$LAN_HOST_ADDR" 5353)")
check "ポート開放の変更は、保留に登録する" "200 True" "$(code) $(echo "$out" | jget 'd["pending"]')" "$out"
out=$(api config/pending)
check "ポート開放だけの差分：読み直しだけ（起動し直し・リンク断・NAT 表の消去なし。確認待ちの既定は 60 秒）" "['mapex-run'] [] False False 60" "$(echo "$out" | jget '"%s %s %s %s %s" % (d["impact"]["reload"], d["impact"]["restart"], d["impact"]["link_down"], d["impact"]["nat_reset"], d["default_timeout_secs"])')" "$out"
: >"$FAKE/calls"
post config/apply "{\"version\":\"$(cfgver)\"}" >/dev/null; c1=$(code)
grep -q 'reload mapex-run' "$FAKE/calls" && ! grep -q 'restart mapex-run\|stop mapex-net' "$FAKE/calls"
check "ポート開放の適用：mapex-run に読み直させるだけ（systemctl の呼び出しの記録）" "0 200 pending_confirm" "$? $c1 $(cfgstate | cut -d' ' -f1)" "$(cat "$FAKE/calls")"
out=$(api port-forwards)
check "適用の後の状態：開放が 2 件入る（active か、端末の MAC アドレスの解決待ち）" "2 True True" "$(echo "$out" | jget '"%s %s %s" % (len(d["forwards"]), all(f["state"] in ("active", "mac_unresolved") for f in d["forwards"]), all(f["enabled"] for f in d["forwards"]))')" "$(echo "$out" | head -c 400)"
# 固定の割り当ては、転送先の端末の MAC アドレスが解決してから入る。解決させて、入るまで待つ
R ping -c 1 -W 1 "$LAN_HOST_ADDR" >/dev/null 2>&1
pin=
for _ in $(seq 10); do
    out=$(api "nat?proto=tcp")
    pin=$(echo "$out" | jget '"%s %s" % tuple([(s["state"], s["owner"] and s["owner"]["idle_secs"]) for s in d["slots"] if s["port"] == '"$PF1"'][0])')
    [ "$pin" = "pinned None" ] && break; sleep 1
done
check "NAT テーブル：開放した外側のポートは、固定の割り当て（期限なし）として出る" "pinned None" "$pin" "$(echo "$out" | head -c 300)"
out=$(post config/confirm '{}')
grep -q '^\[\[port_forwards\]\]' "$CFG"
check "ポート開放の確定" "0 200 idle confirmed" "$? $(code) $(echo "$out" | jget '"%s %s" % (d["state"], d["last"]["result"])')" "$out"
# 時間切れ：一覧を空にする適用を確定しないと、読み直しで元に戻る
echo 3 >"$FAKE/short"; : >"$FAKE/calls"
pfput "" >/dev/null
post config/apply "{\"version\":\"$(cfgver)\"}" >/dev/null
! grep -q 'port_forwards' "$CFG"; r1=$?
sleep 5
out=$(api config/status)
grep -q '^\[\[port_forwards\]\]' "$CFG" && [ "$(grep -c 'reload mapex-run' "$FAKE/calls")" = 2 ]
check "ポート開放の時間切れ：設定が戻り、mapex-run にもう一度読み直させて、開放が入り直す" "0 $r1 idle rolled_back timeout 2" "$? 0 $(echo "$out" | jget '"%s %s %s" % (d["state"], d["last"]["result"], d["last"]["reason"])') $(api port-forwards | jget 'len([f for f in d["forwards"] if f["state"] in ("active", "mac_unresolved")])')" "$(cat "$FAKE/calls")"
mv "$FAKE/short" "$FAKE/short.off"
http -b "$JAR" -X DELETE -H "x-csrf-token: $CSRF" "$URL/api/v1/config/pending" >/dev/null
# 後の項目のために、ポート開放を消して確定する
pfput "" >/dev/null
post config/apply "{\"version\":\"$(cfgver)\"}" >/dev/null
post config/confirm '{}' >/dev/null
mv "$FAKE/reload-hook" "$FAKE/reload-hook.off"
cp "$TMP/net-config.orig" "$NET_CONFIG"
kill -HUP "$RUN_PID" 2>/dev/null; sleep 1
! grep -q 'port_forwards' "$CFG"
check "ポート開放を消す適用と確定" "0 200 idle" "$? $(code) $(cfgstate | cut -d' ' -f1)"
http -b "$JAR" -X DELETE -H "x-csrf-token: $CSRF" "$URL/api/v1/config/pending" >/dev/null
# 保守：現在のパスワードの確認
post system/restart '{"target":"run","password":"wrong-password-000"}' >/dev/null
if [ "$(code)" = 401 ] && [ ! -e "$TMP/maint.log" ]; then ok "現在のパスワードが違うと、起動し直しは実行しない（401）"; else ng "パスワードが違う起動し直し（$(code)）"; fi
post system/restart "{\"target\":\"run\",\"password\":\"$PASSWORD\"}" >/dev/null
check "mapex run の起動し直し：決まったコマンドだけを実行する" "200 restart-run" "$(code) $(cat "$TMP/maint.log" 2>/dev/null)"
post system/restart "{\"target\":\"other\",\"password\":\"$PASSWORD\"}" >/dev/null
check "決まっていない対象の起動し直しは 400" "400 1" "$(code) $(wc -l <"$TMP/maint.log" | tr -d ' ')"
grep -q '操作「設定の適用」' "$TMP/serve.log" && ! grep -q "$SECRET" "$TMP/serve.log"
check "監査の記録（操作の種類）が残り、値は書かない" 0 $?
# 管理画面の起動し直し（設定の適用で起動し直されることがある）の後も、同じ Cookie で操作できる
kill "$SERVE_PID" 2>/dev/null; wait "$SERVE_PID" 2>/dev/null; SERVE_PID=
serve_start
api config >/dev/null; check "管理画面を起動し直した後も、ログインが続く" 200 "$(code)"
check "セッションの保存のファイルの権限は 600" 600 "$(stat -c %a "$TMP/cert/sessions.json" 2>/dev/null)"
! grep -q "$CSRF" "$TMP/cert/sessions.json"; check "セッションの保存のファイルに、CSRF トークンは無い" 0 $?
put config '{"version":"0000000000000000","config":{}}' >/dev/null; check "管理画面を起動し直した後も、同じ CSRF トークンが通る（版が違うので 409）" 409 "$(code)"
# パスワードの変更
NEWPW=$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')
post system/password "{\"current\":\"wrong-password-000\",\"new\":\"$NEWPW\"}" >/dev/null
check "現在のパスワードが違うと、パスワードは変更しない（401）" 401 "$(code)"
post system/password "{\"current\":\"$PASSWORD\",\"new\":\"short\"}" >/dev/null
check "短いパスワードへの変更は 422" 422 "$(code)"
post system/password "{\"current\":\"$PASSWORD\",\"new\":\"$NEWPW\"}" >/dev/null
check "パスワードの変更" 200 "$(code)"
api status >/dev/null; check "パスワードの変更で、ログイン中のセッションが切れる（401）" 401 "$(code)"
http -H 'content-type: application/json' -d "{\"password\":\"$PASSWORD\"}" "$URL/api/v1/session" >/dev/null
check "変更の前のパスワードではログインできない" 401 "$(code)"
PASSWORD=$NEWPW
L curl -sk --max-time 20 -c "$JAR" -o "$TMP/body" -H 'content-type: application/json' -d "{\"password\":\"$PASSWORD\"}" "$URL/api/v1/session"
CSRF=$(jget 'd["csrf"]' <"$TMP/body")
api status >/dev/null; check "新しいパスワードでログインできる" 200 "$(code)"

echo "[7] 届く範囲、mapex run の停止、ログアウト、ログインの失敗の制限"
nsx "$NS_NGN" curl -sk --max-time 4 -o /dev/null "https://[$CE_ADDR]:$PORT/" 2>/dev/null; rc=$?
if [ $rc -ne 0 ]; then ok "WAN 側からは届かない（CE アドレス宛て）"; else ng "WAN 側から届いた"; fi
nsx "$NS_MGMT" curl -sk --max-time 4 -o /dev/null "https://$ROUTER_MGMT_ADDR:$PORT/" 2>/dev/null; rc=$?
if [ $rc -ne 0 ]; then ok "管理用の側からは届かない（既定の設定では、LAN 側だけで待ち受ける）"; else ng "管理用の側から届いた"; fi
kill "$RUN_PID" 2>/dev/null; wait "$RUN_PID" 2>/dev/null; RUN_PID=
sleep 2.5
out=$(api status)
check "mapex run が止まると、その状態を表示する（残したポートだけで転送）" "reserved_only False" "$(echo "$out" | jget '"%s %s" % (d["state"], d["datapath"]["run_active"])')" "$(echo "$out" | head -c 400)"
check "mapex run が止まっていると、NAT 表は「取得できない」" False "$(api "nat?proto=tcp" | jget 'd["available"]')"
out=$(post selfcheck '')
check "システム診断：mapex run が止まっていると、データパスは「異常」" err "$(sclv datapath)" "$out"
http -b "$JAR" -X DELETE -H "x-csrf-token: $CSRF" "$URL/api/v1/session" >/dev/null
api status >/dev/null; check "ログアウトの後は、同じ Cookie で 401" 401 "$(code)"
last=
for _ in 1 2 3 4 5 6; do
    http -H 'content-type: application/json' -d '{"password":"wrong-password-000"}' "$URL/api/v1/session" >/dev/null; last=$(code)
done
check "ログインの失敗が続くと、受け付けを止める（429）" 429 "$last"
check "ログインの失敗が 5 回続いたことを、1 回記録する（その行に送信元を書かない）" "1 0" "$(grep -c 'ログインの失敗が 5 回続いた' "$TMP/serve.log") $(grep 'ログインの失敗が 5 回続いた' "$TMP/serve.log" | grep -c "$LAN_HOST_ADDR")" "$(tail -5 "$TMP/serve.log")"
http -H 'content-type: application/json' -d "{\"password\":\"$PASSWORD\"}" "$URL/api/v1/session" >/dev/null
check "止めているあいだは、正しいパスワードでも 429" 429 "$(code)"

echo
echo "PASS $PASS / FAIL $FAIL"
testbed_finish "$PASS" "$FAIL" 170
