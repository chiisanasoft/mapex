#!/usr/bin/env bash
# 設定の適用の CLI（mapex config）の確認。
#
# 前提：MAPEX_NET=1 testbed/up.sh で作った testbed。python3 が要る。
# 確認すること：
#   [1] validate：検査のエラー（節・キー・文）、管理用の IF との重なり、終了コード
#   [2] diff：差分（節・キーの単位）、秘密の値を出さないこと、影響の判定（起動し直す unit、リンク断、NAT 表、LAN 側のアドレス）
#   [3] apply → confirm：dnsmasq だけの変更で、mapex-net・mapex-run を起動し直さない。確認待ちのあいだの 2 回目の拒否、履歴
#   [4] apply → 時間切れ：自動で元の設定に戻り、同じ方法で起動し直す
#   [5] apply → rollback：mapex-net 以下すべての起動し直し（LAN 側のアドレスの変更）
#   [6] 適用の途中の失敗：その場で元に戻す。誤りのある設定は何も変更しない
#   [7] 確認待ちのまま再起動された場合の復旧（recover）
#   [8] データパスの切り替えと、履歴からの復元
#   [9] 設定の断片（chrony）だけの変更：unit を起動し直さずに、断片を置き直す
#   [10] 適用のプロセスが強制終了された場合：status が検出し、次の apply・recover が片付ける
# [3] 以降は、systemd が無いので、systemctl・systemd-run を差し替える（隠し引数 --test-systemctl・
# --test-systemd-run。再起動に当たる状態は --test-boot-id）。unit の起動・停止は、router の名前空間での net up・mapex run に置き換える。
# 終了時は、up.sh の直後と同じ状態（net up fallback）に戻す。
set -uo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib/common.sh"
require_linux_root
testbed_begin use
net_mode || die "MAPEX_NET=1 testbed/up.sh で作った testbed で実行してください"
[ -x "$MAPEX_BIN" ] || die "mapex のバイナリがありません: $MAPEX_BIN"
command -v python3 >/dev/null || die "python3 がありません"

PASS=0; FAIL=0
ok() { PASS=$((PASS + 1)); echo "  PASS $1"; }
ng() { FAIL=$((FAIL + 1)); echo "  FAIL $1"; [ -n "${2:-}" ] && echo "$2" | head -c 800 | sed 's/^/       /'; }
R() { nsx "$NS_ROUTER" "$@"; }
M() { R "$MAPEX_BIN" "$@"; }
TMP=$(mktemp -d /tmp/mapex-config-check.XXXX)
APPLIED=0; DUMMY_PIDS=()
cleanup() {
    if [ "$APPLIED" = 1 ]; then
        for pid in "${DUMMY_PIDS[@]}"; do kill "$pid" 2>/dev/null && wait "$pid" 2>/dev/null; done
        is_phys "$NS_ROUTER" "$ROUTER_LAN_IF" || nsx "$NS_LAN" ethtool -K "$LAN_HOST_IF" tx on >/dev/null 2>&1
        nsx "$NS_INET" ethtool -K "$INET_HOST_IF" tx on >/dev/null 2>&1
        # 差し替えの unit を止めて、up.sh の直後の状態（net up fallback）に戻す
        "$FAKE/systemctl" stop mapex-config-rollback.timer 2>/dev/null
        nsx "$NS_ROUTER" "$FAKE/systemctl" stop mapex-net >/dev/null 2>&1
        net_down >/dev/null 2>&1
        net_up fallback >/dev/null 2>&1 || echo "警告: net up fallback に失敗しました" >&2
        if [ "$FAIL" -gt 0 ]; then for f in net.log run.log timer.log; do echo "-- $f"; tail -n 15 "$FAKE/$f" 2>/dev/null; done; fi
    fi
    rm -rf "$TMP"
    testbed_exit_guard
}
trap cleanup EXIT

# JSON の値を取り出す（例：jget "$out" "['impact']['restart']"）
jget() { python3 -c 'import json, sys; print(json.dumps(eval("json.loads(sys.argv[1])" + sys.argv[2]), ensure_ascii=False))' "$1" "$2" 2>/dev/null; }
snapshot() {
    {
        R ip -o addr | awk '{$1 = ""; print}' | sed -e 's/ valid_lft.*//' -e 's/ tentative//' | sort
        R ip rule; R nft list ruleset | sed 's/packets [0-9]* bytes [0-9]*/packets N bytes N/'
        md5sum "$CUR"
    } >"$1"
}

# 現在の設定（LAN 側のサービスつき）と、そこからの変更
NET_SVC=1 net_write_config xdp
CUR="$TMP/current.toml"; cp "$NET_CONFIG" "$CUR"
printf '\n[snmp]\nenabled = true\ncommunity = "testbed-secret-1"\nallow_from = ["%s"]\n' "$LAN_HOST_ADDR" >>"$CUR"
variant() { local out="$TMP/$1.toml"; shift; sed "$@" "$CUR" >"$out"; echo "$out"; }
snapshot "$TMP/s0"

# ------------------------------------------------------------------------
echo "[1] validate"
out=$(M config validate --file "$CUR" --json); rc=$?
[ "$rc" = 0 ] && [ "$(jget "$out" "['ok']")" = true ] && [ "$(jget "$out" "['errors']")" = "[]" ] && ok "誤りの無い設定：終了コード 0、errors は空" || ng "validate（誤りなし）" "rc=$rc $out"
f=$(variant unknown -e 's/^\[lan\]$/[lan]\naddres = "x"/')
out=$(M config validate --file "$f" --json); rc=$?
[ "$rc" = 1 ] && [ "$(jget "$out" "['errors'][0]['section']")" = '"lan"' ] && [ "$(jget "$out" "['errors'][0]['key']")" = '"addres"' ] &&
    ok "未知のキー：終了コード 1、節とキーを返す" || ng "validate（未知のキー）" "rc=$rc $out"
f=$(variant badaddr -e 's|^address = "\(.*\)/24"|address = "\1/99"|')
out=$(M config validate --file "$f" --json); rc=$?
[ "$rc" = 1 ] && [ "$(jget "$out" "['errors'][0]['section']")" = '"lan"' ] && [ "$(jget "$out" "['errors'][0]['key']")" = '"address"' ] &&
    ok "値の誤り（[lan] address）：節・キー・文を返す" || ng "validate（値の誤り）" "rc=$rc $out"
f=$(variant dep -e '/^\[dns\]$/,/^$/ s/^enabled = true/enabled = false\nuse_for_router = true/')
out=$(M config validate --file "$f" --json); rc=$?
[ "$rc" = 1 ] && [ "$(jget "$out" "['errors'][0]['section']")" = '"dhcp"' ] && [ "$(jget "$out" "['errors'][0]['key']")" = '"dns_servers"' ] &&
    ok "節の間の依存の誤り（[dns] を無効にすると、[dhcp] dns_servers が要る）" || ng "validate（依存）" "rc=$rc $out"
# 管理用の IF のサブネットと重なる家の LAN（net up がエラーにする設定）
f=$(variant overlap -e "s|^address = \"$ROUTER_LAN_ADDR/|address = \"${ROUTER_MGMT_ADDR%.*}.9/|" -e '/^\[dhcp\]$/,/^$/d')
out=$(M config validate --file "$f" --json); rc=$?
[ "$rc" = 1 ] && echo "$out" | grep -q "管理用の IF" && ok "管理用の IF のサブネットと重なる設定は、エラー" || ng "validate（重なり）" "rc=$rc $out"
out=$(M config validate --file "$TMP/unknown.toml" 2>&1); rc=$?
[ "$rc" = 1 ] && echo "$out" | grep -q '^エラー：\[lan\] addres' && ok "--json なしでは、文で表示する" || ng "validate（文）" "rc=$rc $out"
M config validate >/dev/null 2>&1; rc=$?
[ "$rc" = 2 ] && ok "使い方の誤り（--file なし）は、終了コード 2" || ng "使い方の誤りの終了コード" "rc=$rc"
out=$(M config validate --file "$TMP/none.toml" --json 2>&1); rc=$?
[ "$rc" = 1 ] && ok "ファイルが無い場合は、終了コード 1" || ng "ファイルが無い場合" "rc=$rc $out"

# ------------------------------------------------------------------------
echo "[2] diff"
D() { M config diff --config "$CUR" --file "$1" --json; }
out=$(D "$CUR"); rc=$?
[ "$rc" = 0 ] && [ "$(jget "$out" "['changes']")" = "[]" ] && [ "$(jget "$out" "['impact']['restart']")" = "[]" ] && ok "同じ内容：差分なし、起動し直す unit なし" || ng "diff（同じ）" "rc=$rc $out"
# [dhcp] だけ：dnsmasq だけ
f=$(variant dhcp -e 's/^lease_secs = .*/lease_secs = 777/')
out=$(D "$f")
[ "$(jget "$out" "['impact']['restart']")" = '["mapex-dnsmasq"]' ] && [ "$(jget "$out" "['impact']['link_down']")" = false ] && [ "$(jget "$out" "['impact']['nat_reset']")" = false ] &&
    [ "$(jget "$out" "['changes'][0]['section']")/$(jget "$out" "['changes'][0]['key']")/$(jget "$out" "['changes'][0]['new']")/$(jget "$out" "['changes'].__len__()")" = '"dhcp"/"lease_secs"/777/1' ] &&
    ok "[dhcp] だけの変更：mapex-dnsmasq だけ。リンク断・NAT 表の消去なし" || ng "diff（dhcp）" "$out"
# [timeouts]：mapex-run
f="$TMP/timeouts.toml"; { cat "$CUR"; printf '\n[timeouts]\nudp = 120\n'; } >"$f"
out=$(D "$f")
[ "$(jget "$out" "['impact']['restart']")" = '["mapex-run"]' ] && [ "$(jget "$out" "['impact']['link_down']")" = true ] && [ "$(jget "$out" "['impact']['nat_reset']")" = true ] &&
    [ "$(jget "$out" "['impact']['lan_address_change']")" = false ] && ok "[timeouts] の変更：mapex-run。リンク断・NAT 表の消去あり" || ng "diff（timeouts）" "$out"
# [lan] address：mapex-net 以下すべて、LAN 側のアドレスの変更
f=$(variant lanaddr -e "s|^address = \"$ROUTER_LAN_ADDR/|address = \"${ROUTER_LAN_ADDR%.*}.2/|")
out=$(D "$f")
[ "$(jget "$out" "['impact']['restart'][0]")" = '"mapex-net"' ] && [ "$(jget "$out" "['impact']['lan_address_change']")" = true ] && [ "$(jget "$out" "['impact']['link_down']")" = true ] &&
    echo "$out" | grep -q '"mapex-run"' && echo "$out" | grep -q '"mapex-dnsmasq"' && echo "$out" | grep -q '"mapex-console"' &&
    ok "[lan] address の変更：mapex-net 以下すべて。LAN 側のアドレスの変更あり" || ng "diff（lan address）" "$out"
# データパスの切り替え
f=$(variant fallback -e 's/^mode = "xdp"/mode = "fallback"/')
out=$(D "$f")
[ "$(jget "$out" "['impact']['restart'][0]")" = '"mapex-net"' ] && ! echo "$out" | grep -q '"mapex-run"' && [ "$(jget "$out" "['impact']['link_down']")" = true ] &&
    ok "[datapath] mode の切り替え（fallback）：mapex-net 以下。mapex-run は起動しない" || ng "diff（mode）" "$out"
# 秘密の値は出さない
f=$(variant secret -e 's/testbed-secret-1/testbed-secret-2/')
out=$(D "$f"); text=$(M config diff --config "$CUR" --file "$f" 2>&1)
[ "$(jget "$out" "['changes'][0]['secret']")" = true ] && [ "$(jget "$out" "['changes'][0]['old']")" = null ] && ! echo "$out$text" | grep -q 'testbed-secret' &&
    [ "$(jget "$out" "['impact']['restart']")" = '["mapex-snmpd"]' ] && ok "[snmp] community の変更：値を出さない（JSON・文の両方）。mapex-snmpd だけ" || ng "diff（秘密）" "$out $text"
out=$(D "$TMP/unknown.toml"); rc=$?
[ "$rc" = 1 ] && [ "$(jget "$out" "['ok']")" = false ] && [ "$(jget "$out" "['errors'][0]['key']")" = '"addres"' ] && ok "誤りのある設定の diff は、検査のエラーを返す（終了コード 1）" || ng "diff（誤り）" "rc=$rc $out"
snapshot "$TMP/s1"
cmp -s "$TMP/s0" "$TMP/s1" && ok "validate・diff は、何も変更しない" || ng "状態が変わった" "$(diff "$TMP/s0" "$TMP/s1")"

# ------------------------------------------------------------------------
# ここからは、設定を実際に適用する。systemd が無いので、systemctl・systemd-run を差し替える
# （unit の起動・停止を、router の名前空間での net up・mapex run などに置き換える。dnsmasq・snmpd・console は印だけ）
FAKE="$TMP/fake"; mkdir -p "$FAKE/active"
cat >"$FAKE/systemctl" <<FAKE_EOF
#!/usr/bin/env bash
# 差し替えの systemctl（config-check.sh 用）。呼び出しを記録し、unit の起動・停止を testbed の操作に置き換える
D="$FAKE"; BIN="$MAPEX_BIN"; CONF="$NET_CONFIG"; STATE="$NET_STATE"; LAN_IF="$ROUTER_LAN_IF"
FAKE_EOF
cat >>"$FAKE/systemctl" <<'FAKE_EOF'
echo "$*" >>"$D/calls"
alive() { [ -n "$1" ] && [ -r "/proc/$1/status" ] && ! grep -q '^State:.*Z' "/proc/$1/status"; }
run_pid() { cat "$D/run.pid" 2>/dev/null; }
is_active() {
    case $1 in
    mapex-net) [ -e "$STATE" ] ;;
    mapex-run) alive "$(run_pid)" ;;
    *) [ -e "$D/active/$1" ] ;;
    esac
}
stop_run() {
    local pid; pid=$(run_pid)
    if alive "$pid"; then kill "$pid"; for _ in $(seq 100); do alive "$pid" || break; sleep 0.1; done; fi
    rm -f "$D/run.pid"
}
start() {
    # 失敗の差し込み：$D/fail に書いた操作（例：start mapex-run）を、1 回だけ失敗させる
    if [ -e "$D/fail" ] && [ "$(cat "$D/fail")" = "start $1" ]; then rm -f "$D/fail"; echo "差し込んだ失敗: start $1" >&2; return 1; fi
    # 止める差し込み：$D/hang に書いた操作は、$D/hang が消えるまで進まない
    while [ -e "$D/hang" ] && [ "$(cat "$D/hang" 2>/dev/null)" = "start $1" ]; do sleep 0.2; done
    case $1 in
    mapex-net)
        is_active mapex-net && return 0
        # unit の ExecStartPre と同じ：確認待ちのまま再起動された場合の復旧
        "$BIN" config recover --config "$CONF" --state-dir "$D/../state" --net-state "$STATE" >>"$D/net.log" 2>&1
        # 失敗の差し込み：設定ファイルが $D/fail-net-match の行を含むあいだ、mapex-net の起動は失敗する
        # （新しい設定では net up が失敗する場合に当たる。元の設定に戻せば、起動できる）
        if [ -e "$D/fail-net-match" ] && grep -q -F -f "$D/fail-net-match" "$CONF"; then echo "差し込んだ失敗: start mapex-net（この設定では起動しない）" >&2; return 1; fi
        "$BIN" net up --config "$CONF" --state "$STATE" >>"$D/net.log" 2>&1 ;;
    mapex-run)
        is_active mapex-run && return 0
        is_active mapex-net || return 1
        "$BIN" run --config "$CONF" --net-state "$STATE" >>"$D/run.log" 2>&1 &
        echo $! >"$D/run.pid"
        for _ in $(seq 100); do
            ip link show "$LAN_IF" | grep -q 'prog/xdp' && return 0
            alive "$(run_pid)" || return 1
            sleep 0.2
        done
        return 1 ;;
    *) is_active mapex-net || return 1; touch "$D/active/$1" ;;
    esac
}
stop() {
    case $1 in
    mapex-net) stop_run; rm -f "$D"/active/*; [ -e "$STATE" ] && "$BIN" net down --state "$STATE" >>"$D/net.log" 2>&1; return 0 ;;
    mapex-run) stop_run ;;
    mapex-config-rollback.timer)
        # タイマーを止めた時点で、確認待ちの印が残っていたか（confirm の順序の確認用）
        if [ -e "$D/../state/pending.json" ]; then echo "pending=yes" >>"$D/timer-stop.log"; else echo "pending=no" >>"$D/timer-stop.log"; fi
        if [ -e "$D/timer.pid" ]; then kill "$(cat "$D/timer.pid")" 2>/dev/null; rm -f "$D/timer.pid"; fi ;;
    *) rm -f "$D/active/$1" ;;
    esac
}
cmd=$1; shift
case $cmd in
is-active) [ "$1" = --quiet ] && shift; is_active "$1" ;;
start) for u in "$@"; do start "$u" || exit 1; done ;;
stop) for u in "$@"; do stop "$u"; done ;;
restart) for u in "$@"; do stop "$u"; start "$u" || exit 1; done ;;
# unit の ExecReload と同じ：mapex run に SIGHUP を送る
reload) for u in "$@"; do [ "$u" = mapex-run ] && alive "$(run_pid)" && kill -HUP "$(run_pid)" || exit 1; done ;;
reset-failed) : ;;
*) echo "未対応: $cmd" >&2; exit 1 ;;
esac
FAKE_EOF
cat >"$FAKE/systemd-run" <<FAKE_EOF
#!/usr/bin/env bash
# 差し替えの systemd-run：--on-active=<秒>s の後に、残りの引数のコマンドを実行する（呼び出し元が終わっても動き続ける）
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
setsid bash -c 'sleep "$1"; shift; rm -f "$0"; exec "$@"' "$D/timer.pid" "$secs" "$@" >>"$D/timer.log" 2>&1 </dev/null &
echo $! >"$D/timer.pid"
FAKE_EOF
chmod +x "$FAKE/systemctl" "$FAKE/systemd-run"
TEST_ARGS=(--test-systemctl "$FAKE/systemctl" --test-systemd-run "$FAKE/systemd-run")
SC() { R "$FAKE/systemctl" "$@"; }
C() { local sub=$1; shift; M config "$sub" --config "$NET_CONFIG" --state-dir "$TMP/state" --net-state "$NET_STATE" --json "${TEST_ARGS[@]}" "$@"; }
calls() { cat "$FAKE/calls" 2>/dev/null | grep -v '^is-active' | tr '\n' ';'; }
# unit の操作だけ（確認待ちのタイマーの操作を除く）
ucalls() { cat "$FAKE/calls" 2>/dev/null | grep -v '^is-active\|^systemd-run\|mapex-config-rollback' | tr '\n' ';'; }
timer_calls() { grep '^systemd-run' "$FAKE/calls" 2>/dev/null | sed 's/^systemd-run on-active=\([0-9]*\) .*/\1/' | tr '\n' ';'; }
reset_calls() { : >"$FAKE/calls"; }
alive() { [ -n "$1" ] && [ -r "/proc/$1/status" ] && ! grep -q '^State:.*Z' "/proc/$1/status"; }
run_pid() { cat "$FAKE/run.pid" 2>/dev/null; }
timer_alive() { alive "$(cat "$FAKE/timer.pid" 2>/dev/null)"; }
wait_for() { local n=$(($1 * 5)) i; shift; for ((i = 0; i < n; i++)); do "$@" >/dev/null 2>&1 && return 0; sleep 0.2; done; return 1; }
lan_ping() { nsx "$NS_LAN" ping -c 1 -W 1 "$INET_HOST_ADDR"; }
same() { cmp -s "$1" "$2"; }
state_is() { [ "$(jget "$(C status)" "['state']")" = "\"$1\"" ]; }
last_is() { [ "$(jget "$(C status)" "['last']['result']")" = "\"$1\"" ]; }
APPLIED=1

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

# 現在の設定で、unit を起動した状態にする（up.sh の直後は net up fallback）
net_down >/dev/null 2>&1
NET_SVC=1 net_write_config xdp
cp "$NET_CONFIG" "$TMP/base.toml"
SC start mapex-net && SC start mapex-run && SC start mapex-dnsmasq && SC start mapex-console || die "unit（差し替え）を起動できない: $(tail -n 5 "$FAKE/net.log" "$FAKE/run.log" 2>/dev/null)"
wait_for 20 lan_ping || die "起動の後に、lan -> inet の ping が通らない"
new_from() { local out="$TMP/$1.toml" src=$2; shift 2; sed "$@" "$src" >"$out"; echo "$out"; }

# ------------------------------------------------------------------------
echo "[3] 適用 → 確定（dnsmasq だけの変更）"
f=$(new_from n3 "$TMP/base.toml" -e 's/^lease_secs = .*/lease_secs = 777/')
pid=$(run_pid); reset_calls
out=$(C apply --file "$f" --timeout 30); rc=$?
[ "$rc" = 0 ] && [ "$(jget "$out" "['state']")" = '"pending"' ] && same "$NET_CONFIG" "$f" && [ "$(stat -c %a "$NET_CONFIG")" = 600 ] &&
    ok "apply：新しい設定を書き（権限 600）、確認待ちに入る" || ng "apply" "rc=$rc $out"
[ "$(ucalls)" = "restart mapex-dnsmasq;" ] && grep -q "^systemd-run on-active=30 $MAPEX_BIN config rollback --auto --config $NET_CONFIG --state-dir $TMP/state --net-state $NET_STATE --test-systemctl $FAKE/systemctl --test-systemd-run $FAKE/systemd-run\$" "$FAKE/calls" &&
    [ "$(run_pid)" = "$pid" ] && alive "$pid" && [ -e "$NET_STATE" ] &&
    ok "dnsmasq だけの変更では、mapex-dnsmasq だけを起動し直す（mapex-net・mapex-run はそのまま）" || ng "起動し直した unit" "$(calls)"
[ "$(timer_calls)" = "210;30;" ] && [ "$(grep -o '^systemd-run\|^restart' "$FAKE/calls" | tr '\n' ';')" = "systemd-run;restart;systemd-run;" ] &&
    ok "タイマーは、unit の操作の前に（確認時間＋余裕 180 秒で）仕掛け、適用の後に確認時間で仕掛け直す" || ng "タイマーを仕掛ける順序" "$(calls)"
out=$(C status)
[ "$(jget "$out" "['state']")" = '"pending"' ] && [ "$(jget "$out" "['pending']['remaining_secs'] > 20")" = true ] && [ "$(jget "$out" "['pending']['impact']['restart']")" = '["mapex-dnsmasq"]' ] &&
    [ "$(jget "$out" "['pending']['changes'][0]['key']")" = '"lease_secs"' ] && timer_alive && ok "status：確認待ち（残りの秒数、差分、影響）。タイマーが動いている" || ng "status（確認待ち）" "$out"
f2=$(new_from n3b "$TMP/base.toml" -e 's/^lease_secs = .*/lease_secs = 888/')
out=$(C apply --file "$f2"); rc=$?
[ "$rc" = 1 ] && echo "$out" | grep -q "確認待ち" && same "$NET_CONFIG" "$f" && ok "確認待ちのあいだの 2 回目の apply は拒否する" || ng "2 回目の apply" "rc=$rc $out"
[ "$(stat -c %a "$TMP/state")/$(stat -c %a "$TMP/state/pending.json")/$(stat -c %a "$TMP/state/rollback.toml")" = 700/600/600 ] && ok "控えた設定と確認待ちの印の権限（700・600）" || ng "権限" "$(ls -la "$TMP/state")"
: >"$FAKE/timer-stop.log"
out=$(C confirm); rc=$?
[ "$rc" = 0 ] && state_is idle && last_is confirmed && ! timer_alive && same "$NET_CONFIG" "$f" && ok "confirm：確定する（タイマーを止める。設定は新しいまま）" || ng "confirm" "rc=$rc $out $(C status)"
[ "$(cat "$FAKE/timer-stop.log")" = "pending=no" ] && ok "confirm は、確認待ちの印を消してから、タイマーを止める" || ng "confirm の順序" "$(cat "$FAKE/timer-stop.log")"
out=$(C history)
[ "$(jget "$out" "['history'].__len__()")" = 1 ] && same "$TMP/state/history/mapex.toml.1" "$TMP/base.toml" && ok "履歴に、適用の前の設定が残る" || ng "履歴" "$out"
C confirm >/dev/null; rc1=$?; C rollback >/dev/null; rc2=$?
[ "$rc1" = 1 ] && [ "$rc2" = 1 ] && ok "確認待ちでないときの confirm・rollback は、エラー（終了コード 1）" || ng "確認待ちでないとき" "confirm=$rc1 rollback=$rc2"
cp "$NET_CONFIG" "$TMP/cur.toml"

# ------------------------------------------------------------------------
echo "[4] 適用 → 時間切れ → 自動で元に戻る（mapex-run の変更）"
f="$TMP/n4.toml"; { cat "$TMP/cur.toml"; printf '\n[timeouts]\nudp = 120\n'; } >"$f"
pid=$(run_pid); reset_calls
out=$(C apply --file "$f" --timeout 6); rc=$?
pid2=$(run_pid)
[ "$rc" = 0 ] && same "$NET_CONFIG" "$f" && [ "$pid2" != "$pid" ] && alive "$pid2" && [ "$(ucalls)" = "restart mapex-run;" ] && ! calls | grep -q 'mapex-net' &&
    ok "[timeouts] の変更：mapex-run だけを起動し直す" || ng "apply（run）" "rc=$rc $out $(calls)"
wait_for 20 state_is idle; wait_for 15 lan_ping
pid3=$(run_pid)
same "$NET_CONFIG" "$TMP/cur.toml" && last_is rolled_back_auto && [ "$pid3" != "$pid2" ] && alive "$pid3" &&
    ok "confirm が無いと、時間切れで元の設定に戻し、同じ方法（mapex-run）で起動し直す" || ng "自動で戻らない" "$(C status) $(calls) $(cat "$FAKE/timer.log")"
[ ! -e "$TMP/state/pending.json" ] && [ ! -e "$TMP/state/rollback.toml" ] && [ "$(jget "$(C history)" "['history'].__len__()")" = 1 ] && ok "戻した後、確認待ちの印は残らない（履歴も増えない）" || ng "戻した後の状態" "$(ls "$TMP/state")"
expect_ok() { local d=$1; shift; if "$@" >/dev/null 2>&1; then ok "$d"; else ng "$d"; fi; }
expect_ok "戻した後、lan -> inet の ping" lan_ping

# ------------------------------------------------------------------------
echo "[5] 適用 → 取り消し（mapex-net 以下すべて：LAN 側のアドレスの変更）"
lan3=${ROUTER_LAN_ADDR%.*}
f=$(new_from n5 "$TMP/cur.toml" -e "s|^address = \"$ROUTER_LAN_ADDR/|address = \"$lan3.2/|")
reset_calls
out=$(C apply --file "$f" --timeout 60); rc=$?
[ "$rc" = 0 ] && [ "$(jget "$out" "['impact']['lan_address_change']")" = true ] && R ip -o -4 addr show dev "$ROUTER_LAN_IF" | grep -q " $lan3.2/" && ! R ip -o -4 addr show dev "$ROUTER_LAN_IF" | grep -q " $ROUTER_LAN_ADDR/" &&
    ok "[lan] address の変更：LAN の IF のアドレスが新しい値になる" || ng "apply（net）" "rc=$rc $out $(R ip -o -4 addr show dev "$ROUTER_LAN_IF")"
[ "$(ucalls)" = "stop mapex-net;start mapex-net;start mapex-run;start mapex-dnsmasq;start mapex-console;" ] && alive "$(run_pid)" &&
    ok "mapex-net を止めて、net → run → dnsmasq → console の順に起動する" || ng "起動の順序" "$(calls)"
out=$(C rollback); rc=$?
wait_for 15 lan_ping
[ "$rc" = 0 ] && same "$NET_CONFIG" "$TMP/cur.toml" && last_is rolled_back && ! timer_alive && R ip -o -4 addr show dev "$ROUTER_LAN_IF" | grep -q " $ROUTER_LAN_ADDR/" && alive "$(run_pid)" &&
    ok "rollback：元の設定とアドレスに戻る（タイマーを止める）" || ng "rollback" "rc=$rc $out $(R ip -o -4 addr show dev "$ROUTER_LAN_IF")"
expect_ok "取り消しの後、lan -> inet の ping" lan_ping

# ------------------------------------------------------------------------
echo "[6] 適用の途中の失敗"
f=$(new_from n6 "$TMP/cur.toml" -e 's/^mode = "xdp"/mode = "xdp"\nreserved_ports = 32/')
echo "start mapex-run" >"$FAKE/fail"; reset_calls
out=$(C apply --file "$f"); rc=$?
wait_for 15 lan_ping
[ "$rc" = 1 ] && [ "$(jget "$out" "['ok']")" = false ] && [ "$(jget "$out" "['rolled_back']")" = true ] && same "$NET_CONFIG" "$TMP/cur.toml" && state_is idle && last_is failed && ! timer_alive &&
    ok "unit の起動に失敗すると、その場で元の設定に戻す（終了コード 1、確認待ちにしない）" || ng "途中の失敗" "rc=$rc $out $(C status)"
[ -e "$NET_STATE" ] && alive "$(run_pid)" && [ -e "$FAKE/active/mapex-dnsmasq" ] && [ -e "$FAKE/active/mapex-console" ] && [ "$(R nft list table ip mapex_nat | grep -c "snat to")" = 3 ] &&
    ok "戻した後、mapex-net・mapex-run・mapex-dnsmasq・mapex-console は元の設定で動いている" || ng "戻した後の unit" "$(calls) $(ls "$FAKE/active") $(R nft list table ip mapex_nat 2>&1 | grep -c 'snat to')"
expect_ok "失敗の後、lan -> inet の ping" lan_ping
# 検査のエラーは、何も変更しない
reset_calls
out=$(C apply --file "$TMP/unknown.toml"); rc=$?
[ "$rc" = 1 ] && [ "$(jget "$out" "['errors'][0]['key']")" = '"addres"' ] && [ -z "$(calls)" ] && same "$NET_CONFIG" "$TMP/cur.toml" && ok "誤りのある設定の apply は、何も変更しない" || ng "apply（誤り）" "rc=$rc $out $(calls)"

# ------------------------------------------------------------------------
echo "[7] 確認待ちのまま再起動された場合（mapex config recover）"
f=$(new_from n7 "$TMP/cur.toml" -e 's/^lease_secs = .*/lease_secs = 999/')
C apply --file "$f" --timeout 60 >/dev/null || ng "apply（再起動の確認用）"
C recover >/dev/null; rc=$?
[ "$rc" = 0 ] && same "$NET_CONFIG" "$f" && state_is pending && ok "同じ起動のあいだの recover は、何もしない" || ng "recover（同じ起動）" "rc=$rc $(C status)"
SC stop mapex-config-rollback.timer   # 再起動で、タイマーは消える
out=$(C recover --test-boot-id after-reboot 2>&1); rc=$?
[ "$rc" = 0 ] && same "$NET_CONFIG" "$TMP/cur.toml" && [ "$(stat -c %a "$NET_CONFIG")" = 600 ] && state_is idle && last_is rolled_back_boot &&
    ok "再起動の後の recover は、元の設定へ戻す（unit は操作しない）" || ng "recover（再起動の後）" "rc=$rc $out $(C status)"
SC restart mapex-dnsmasq

# ------------------------------------------------------------------------
echo "[8] データパスの切り替えと、履歴からの復元"
f=$(new_from n8 "$TMP/cur.toml" -e 's/^mode = "xdp"/mode = "fallback"/')
reset_calls
out=$(C apply --file "$f"); rc=$?
wait_for 15 lan_ping
[ "$rc" = 0 ] && ! alive "$(run_pid)" && ! R ip link show "$ROUTER_LAN_IF" | grep -q 'prog/xdp' && ! calls | grep -q 'start mapex-run' && lan_ping >/dev/null &&
    ok "mode = fallback：mapex-run を起動せず（XDP なし）、通常経路で通信できる" || ng "fallback への切り替え" "rc=$rc $out $(calls)"
C confirm >/dev/null && [ "$(jget "$(C history)" "['history'].__len__()")" = 2 ] && same "$TMP/state/history/mapex.toml.1" "$TMP/cur.toml" && ok "確定すると、履歴が 2 世代になる（新しいものが 1 番）" || ng "履歴（2 世代）" "$(C history)"
out=$(C restore-from-history 1); rc=$?
wait_for 15 lan_ping
[ "$rc" = 0 ] && state_is pending && same "$NET_CONFIG" "$TMP/cur.toml" && alive "$(run_pid)" && R ip link show "$ROUTER_LAN_IF" | grep -q 'prog/xdp' &&
    ok "restore-from-history：履歴の設定を適用して確認待ちに入る（XDP に戻る）" || ng "restore-from-history" "rc=$rc $out"
C confirm >/dev/null; C restore-from-history 9 >/dev/null 2>&1; rc=$?
[ "$rc" = 1 ] && ok "無い番号の履歴は、エラー" || ng "無い番号の履歴" "rc=$rc"

# ------------------------------------------------------------------------
echo "[9] 設定の断片だけの変更（[ntp]）"
frag="$SVC_CHRONY_FRAGMENT"
cp "$frag" "$TMP/frag.before"
f=$(new_from n9 "$TMP/cur.toml" -e "s|^servers = \\[\"$INET_HOST_ADDR\"\\]|servers = [\"$INET_HOST_ADDR\", \"192.0.2.123\"]|")
out=$(M config diff --config "$NET_CONFIG" --file "$f" --json)
[ "$(jget "$out" "['impact']['restart']")" = '["chrony"]' ] && [ "$(jget "$out" "['impact']['link_down']")" = false ] && [ "$(jget "$out" "['impact']['nat_reset']")" = false ] &&
    ok "[ntp] の変更の影響：chrony の断片だけ（リンク断・NAT 表の消去なし）" || ng "diff（ntp）" "$out"
pid=$(run_pid); reset_calls; R ip rule >"$TMP/rule.before"
out=$(C apply --file "$f"); rc=$?
[ "$rc" = 0 ] && grep -q '192.0.2.123' "$frag" && [ "$(run_pid)" = "$pid" ] && alive "$pid" && ! calls | grep -q 'mapex-net\|mapex-run\|mapex-dnsmasq' && R ip rule | cmp -s - "$TMP/rule.before" &&
    ok "apply：断片を置き直すだけ（unit は起動し直さない。mapex run はそのまま）" || ng "apply（断片）" "rc=$rc $out $(calls) $(cat "$frag")"
[ "$(grep -c "^rm	-f	$frag\$" "$NET_STATE")" = 1 ] && ok "状態ファイルには、断片を元に戻すコマンドが 1 回だけ残る" || ng "状態ファイル" "$(grep -n 'rm' "$NET_STATE")"
C rollback >/dev/null; rc=$?
[ "$rc" = 0 ] && cmp -s "$frag" "$TMP/frag.before" && [ "$(run_pid)" = "$pid" ] && ok "rollback：断片が元の内容に戻る" || ng "rollback（断片）" "rc=$rc $(cat "$frag")"
f=$(new_from n9b "$TMP/cur.toml" -e '/^\[ntp\]$/,/^$/ s/^enabled = true/enabled = false/')
C apply --file "$f" >/dev/null && C confirm >/dev/null && [ ! -e "$frag" ] && ! grep -q "$frag" "$NET_STATE" && [ "$(run_pid)" = "$pid" ] &&
    ok "[ntp] を無効にすると、断片を消す（状態ファイルからも除く）" || ng "断片を消す" "$(ls -la "$frag" 2>&1; grep -n rm "$NET_STATE")"

# ------------------------------------------------------------------------
echo "[10] 適用のプロセスが強制終了された場合"
cp "$NET_CONFIG" "$TMP/cur10.toml"
f="$TMP/n10.toml"; { cat "$TMP/cur10.toml"; printf '\n[timeouts]\nudp = 130\n'; } >"$f"
echo "start mapex-run" >"$FAKE/hang"
ip netns exec "$NS_ROUTER" "$MAPEX_BIN" config apply --config "$NET_CONFIG" --state-dir "$TMP/state" --net-state "$NET_STATE" --json "${TEST_ARGS[@]}" --file "$f" >"$TMP/apply10.log" 2>&1 &
APPLY_PID=$!
wait_for 10 state_is applying && ok "適用の実行中は、status が applying を返す" || ng "status（実行中）" "$(C status)"
timeout 5 "$MAPEX_BIN" config recover --config "$NET_CONFIG" --state-dir "$TMP/state" >/dev/null 2>&1; rc=$?
[ "$rc" = 0 ] && same "$NET_CONFIG" "$f" && state_is applying && ok "適用の実行中の recover は、待たずに終わり、何もしない" || ng "recover（実行中）" "rc=$rc"
kill -9 "$APPLY_PID"; wait "$APPLY_PID" 2>/dev/null
rm -f "$FAKE/hang"; wait_for 20 alive "$(run_pid)"; sleep 1
out=$(C status)
[ "$(jget "$out" "['state']")" = '"interrupted"' ] && same "$NET_CONFIG" "$f" && ok "強制終了の後は、status が interrupted を返す" || ng "status（強制終了の後）" "$out"
C confirm >/dev/null; rc=$?
[ "$rc" = 1 ] && ok "途中で止まった適用は、confirm できない" || ng "confirm（途中で止まった適用）" "rc=$rc"
f2="$TMP/n10b.toml"; { cat "$TMP/cur10.toml"; printf '\n[timeouts]\nudp = 140\n'; } >"$f2"
out=$(C apply --file "$f2"); rc=$?
[ "$rc" = 0 ] && [ "$(jget "$out" "['state']")" = '"pending"' ] && same "$NET_CONFIG" "$f2" && same "$TMP/state/rollback.toml" "$TMP/cur10.toml" && alive "$(run_pid)" &&
    ok "次の apply は、止まった適用を元に戻してから始める（控える設定は、止まった適用の前のもの）" || ng "apply（止まった適用の後）" "rc=$rc $out"
C rollback >/dev/null && same "$NET_CONFIG" "$TMP/cur10.toml" && state_is idle || ng "rollback（片付け）" "$(C status)"
# 途中で止まった印が残ったまま、mapex-net が起動される場合（recover が設定ファイルを戻す）
C apply --file "$f" >/dev/null && SC stop mapex-config-rollback.timer && sed -i 's/"phase":"pending"/"phase":"applying"/' "$TMP/state/pending.json"
state_is interrupted || ng "印の書き換え（確認の準備）" "$(C status)"
C recover >/dev/null 2>&1; rc=$?
[ "$rc" = 0 ] && same "$NET_CONFIG" "$TMP/cur10.toml" && state_is idle && last_is failed && ok "途中で止まった印が残っている場合、recover は設定ファイルを元に戻す" || ng "recover（途中で止まった印）" "rc=$rc $(C status)"
# ------------------------------------------------------------------------
echo "[11] 新しい設定では mapex-net が起動に失敗する場合"
f=$(new_from n11 "$TMP/cur10.toml" -e "s|^address = \"$ROUTER_LAN_ADDR/|address = \"$lan3.3/|")
echo "address = \"$lan3.3/" >"$FAKE/fail-net-match"; reset_calls
out=$(C apply --file "$f"); rc=$?
wait_for 15 lan_ping
[ "$rc" = 1 ] && [ "$(jget "$out" "['rolled_back']")" = true ] && same "$NET_CONFIG" "$TMP/cur10.toml" && state_is idle && last_is failed && ! timer_alive &&
    ok "mapex-net の起動に失敗すると、その場で元の設定に戻す" || ng "mapex-net の起動の失敗" "rc=$rc $out $(C status)"
[ "$(ucalls)" = "stop mapex-net;start mapex-net;stop mapex-net;start mapex-net;start mapex-run;start mapex-dnsmasq;start mapex-console;start mapex-console;" ] &&
    [ -e "$NET_STATE" ] && alive "$(run_pid)" && [ -e "$FAKE/active/mapex-dnsmasq" ] && [ -e "$FAKE/active/mapex-console" ] && R ip -o -4 addr show dev "$ROUTER_LAN_IF" | grep -q " $ROUTER_LAN_ADDR/" && lan_ping >/dev/null &&
    ok "戻すときは、mapex-net が止まっていても、止める→書く→起動する（net・run・dnsmasq・console が元の設定で動く）" || ng "戻した後の unit（mapex-net の起動の失敗）" "$(ucalls) $(ls "$FAKE/active") $(tail -n 3 "$FAKE/net.log")"
rm -f "$FAKE/fail-net-match"

# ------------------------------------------------------------------------
echo "[12] 確認待ちのあいだに管理画面が止まった場合"
f=$(new_from n12 "$TMP/cur10.toml" -e "s|^address = \"$ROUTER_LAN_ADDR/|address = \"$lan3.2/|")
C apply --file "$f" >/dev/null || ng "apply（管理画面の確認用）"
rm -f "$FAKE/active/mapex-console"   # 新しい設定で、管理画面が起動の後に終わった場合に当たる
C rollback >/dev/null; rc=$?
wait_for 15 lan_ping
[ "$rc" = 0 ] && same "$NET_CONFIG" "$TMP/cur10.toml" && [ -e "$FAKE/active/mapex-console" ] && [ "$(jget "$(cat "$TMP/state/last.json")" "['result']")" = '"rolled_back"' ] &&
    ok "適用の前に動いていた管理画面は、戻した後に必ず起動する（いま止まっていても）" || ng "戻した後の管理画面" "rc=$rc $(ls "$FAKE/active") $(ucalls)"

# ------------------------------------------------------------------------
echo "[13] 適用のプロセスが強制終了された場合の、タイマーによる自動の戻し"
f="$TMP/n13.toml"; { cat "$TMP/cur10.toml"; printf '\n[timeouts]\nudp = 150\n'; } >"$f"
echo "start mapex-run" >"$FAKE/hang"
ip netns exec "$NS_ROUTER" "$MAPEX_BIN" config apply --config "$NET_CONFIG" --state-dir "$TMP/state" --net-state "$NET_STATE" --json "${TEST_ARGS[@]}" --file "$f" --timeout 4 --apply-margin 4 >"$TMP/apply13.log" 2>&1 &
APPLY_PID=$!
wait_for 10 state_is applying
kill -9 "$APPLY_PID"; wait "$APPLY_PID" 2>/dev/null
rm -f "$FAKE/hang"
state_is interrupted && timer_alive && same "$NET_CONFIG" "$f" && ok "適用が強制終了された時点で、タイマーはすでに動いている" || ng "強制終了の後のタイマー" "$(C status) $(calls)"
wait_for 25 state_is idle; wait_for 15 lan_ping
same "$NET_CONFIG" "$TMP/cur10.toml" && last_is rolled_back_auto && alive "$(run_pid)" && [ ! -e "$TMP/state/pending.json" ] && lan_ping >/dev/null &&
    ok "confirm も rollback も無くても、タイマーが元の設定に戻す（確認時間＋余裕の後）" || ng "タイマーによる戻し" "$(C status) $(cat "$FAKE/timer.log")"

# ------------------------------------------------------------------------
echo "[14] 呼び出し元が先に終わって、標準出力に書けない場合"
f=$(new_from n14 "$TMP/cur10.toml" -e '/^\[ntp\]$/,/^$/ s/^enabled = false/enabled = true/')
(set -o pipefail; C apply --file "$f" | :); rc=$?
[ "$rc" = 0 ] && state_is pending && same "$NET_CONFIG" "$f" && [ -e "$frag" ] && timer_alive && ok "apply（断片の置き直しを含む）は、標準出力に書けなくても最後まで進む" || ng "apply（標準出力が閉じている）" "rc=$rc $(C status)"
(set -o pipefail; C rollback | :); rc=$?
[ "$rc" = 0 ] && state_is idle && same "$NET_CONFIG" "$TMP/cur10.toml" && [ ! -e "$frag" ] && ok "rollback も、標準出力に書けなくても最後まで進む" || ng "rollback（標準出力が閉じている）" "rc=$rc $(C status)"

# ------------------------------------------------------------------------
echo "[15] 実行するコマンドとファイルの場所のキーを変えさせない（--lock-paths）"
f=$(new_from n15 "$TMP/cur10.toml" -e "s|^chrony_fragment = .*|chrony_fragment = \"$TMP/elsewhere.conf\"|" -e 's|^chrony_restart = .*|chrony_restart = ["/bin/sh", "-c", "true"]|')
cmp -s "$f" "$TMP/cur10.toml" && ng "確認の準備：[services] のキーを書き換えられていない"
reset_calls
out=$(C apply --file "$f" --lock-paths); rc=$?
[ "$rc" = 1 ] && [ "$(jget "$out" "['ok']")" = false ] && [ "$(jget "$out" "['errors'][0]['section']")" = '"services"' ] && [ -z "$(calls)" ] && same "$NET_CONFIG" "$TMP/cur10.toml" && state_is idle &&
    ok "apply --lock-paths：[services] のキーが現在の設定と違えば、何も変更せずにエラー" || ng "apply --lock-paths" "rc=$rc $out $(calls)"
out=$(M config diff --config "$NET_CONFIG" --file "$f" --json --lock-paths); rc=$?
out2=$(M config diff --config "$NET_CONFIG" --file "$f" --json); rc2=$?
[ "$rc" = 1 ] && [ "$(jget "$out" "['errors'].__len__() >= 1")" = true ] && [ "$rc2" = 0 ] && [ "$(jget "$out2" "['ok']")" = true ] &&
    ok "diff --lock-paths も同じエラーを返す（指定が無ければ、従来どおり）" || ng "diff --lock-paths" "rc=$rc $out / rc2=$rc2"
f=$(new_from n15b "$TMP/cur10.toml" -e 's/^lease_secs = .*/lease_secs = 555/')
out=$(C apply --file "$f" --lock-paths); rc=$?
[ "$rc" = 0 ] && state_is pending && C rollback >/dev/null && same "$NET_CONFIG" "$TMP/cur10.toml" && ok "--lock-paths でも、ほかのキーの変更は適用できる" || ng "apply --lock-paths（ほかのキー）" "rc=$rc $out"

# ------------------------------------------------------------------------
echo "[16] 戻すときに設定ファイルを書けない場合、ロックを取れない場合"
f=$(new_from n16 "$TMP/cur10.toml" -e 's/^lease_secs = .*/lease_secs = 444/')
C apply --file "$f" >/dev/null || ng "apply（書けない場合の確認用）"
# 一時ファイルの名前のディレクトリを置いて、設定ファイルの置き換えを失敗させる
block="$(dirname "$NET_CONFIG")/.$(basename "$NET_CONFIG").new"; mkdir "$block"
out=$(C rollback); rc=$?
[ "$rc" = 1 ] && same "$NET_CONFIG" "$f" && [ -e "$TMP/state/pending.json" ] && same "$TMP/state/rollback.toml" "$TMP/cur10.toml" && state_is interrupted && last_is failed &&
    ok "設定ファイルを書けなかった場合は、控えと印を残す（status は interrupted）" || ng "rollback（書けない）" "rc=$rc $out $(C status)"
rmdir "$block"
out=$(C rollback); rc=$?
[ "$rc" = 0 ] && same "$NET_CONFIG" "$TMP/cur10.toml" && state_is idle && [ ! -e "$TMP/state/rollback.toml" ] && ok "書けるようになった後の rollback で、元の設定に戻る" || ng "rollback（やり直し）" "rc=$rc $out $(C status)"
C apply --file "$f" >/dev/null || ng "apply（ロックの確認用）"
mv "$TMP/state/lock" "$TMP/state/lock.keep"; mkdir "$TMP/state/lock"
C confirm >/dev/null 2>&1; rc1=$?; C rollback >/dev/null 2>&1; rc2=$?
rmdir "$TMP/state/lock"; mv "$TMP/state/lock.keep" "$TMP/state/lock"
[ "$rc1" != 0 ] && [ "$rc2" != 0 ] && state_is pending && same "$NET_CONFIG" "$f" && ok "ロックのファイルを開けないときは、confirm・rollback は何もせずにエラーで終わる" || ng "ロックを取れない場合" "confirm=$rc1 rollback=$rc2 $(C status)"
C rollback >/dev/null && same "$NET_CONFIG" "$TMP/cur10.toml" && state_is idle || ng "rollback（片付け）" "$(C status)"

# ------------------------------------------------------------------------
echo "[17] ポート開放だけの変更（[[port_forwards]]）：mapex-run に読み直させる"
SC restart mapex-run; wait_for 15 lan_ping
eval "$(mapcalc "$CE_PREFIX" CE_)"
pf_port=$((4096 + CE_PSID * 16 + 2))
f="$TMP/n17.toml"; { cat "$TMP/cur10.toml"; printf '\n[[port_forwards]]\nproto = "tcp"\nexternal_port = %s\ninternal_ip = "%s"\ninternal_port = 8080\n' "$pf_port" "$LAN_HOST_ADDR"; } >"$f"
pinned() { M stats 2>/dev/null | awk '$1 == "nat_pinned_tcp" {print $2}'; }
pinned_is() { [ "$(pinned)" = "$1" ]; }
pid=$(run_pid); reset_calls
out=$(C apply --file "$f" --timeout 30); rc=$?
[ "$rc" = 0 ] && [ "$(ucalls)" = "reload mapex-run;" ] && [ "$(run_pid)" = "$pid" ] && alive "$pid" &&
    [ "$(jget "$out" "['impact']['reload']")" = '["mapex-run"]' ] && [ "$(jget "$out" "['impact']['restart']")" = "[]" ] && [ "$(jget "$out" "['impact']['nat_reset']")" = false ] &&
    ok "apply：unit は起動し直さず、mapex-run に読み直させる（reload。プロセスは同じ）" || ng "apply（port_forwards）" "rc=$rc $out $(calls)"
wait_for 5 pinned_is 1 && ok "mapex run が、読み直した開放を NAT 表に入れる（nat_pinned_tcp = 1）" || ng "読み直しの反映" "nat_pinned_tcp=$(pinned) $(tail -n 5 "$FAKE/run.log")"
reset_calls
out=$(C rollback); rc=$?
[ "$rc" = 0 ] && ucalls | grep -q "^reload mapex-run;" && ! ucalls | grep -q 'restart\|stop' && [ "$(run_pid)" = "$pid" ] && same "$NET_CONFIG" "$TMP/cur10.toml" && wait_for 5 pinned_is 0 &&
    ok "rollback：元の設定に戻して読み直させ、開放が外れる（nat_pinned_tcp = 0）" || ng "rollback（port_forwards）" "rc=$rc $out $(calls) nat_pinned_tcp=$(pinned)"

# mapex run が読み直さない場合（プロセスを止めておく）：apply は失敗として、元の設定に戻す
kill -STOP "$pid"; reset_calls
out=$(C apply --file "$f" --timeout 30); rc=$?
kill -CONT "$pid"
[ "$rc" = 1 ] && echo "$out" | grep -q '反映しなかった' && same "$NET_CONFIG" "$TMP/cur10.toml" && state_is idle && [ "$(run_pid)" = "$pid" ] && alive "$pid" &&
    ok "mapex run が読み直さなければ、apply は失敗として元の設定に戻す（確認待ちにしない）" || ng "apply（読み直さない場合）" "rc=$rc $out $(calls) $(C status)"
sleep 1.5
pinned_is 0 && ok "その後に mapex run が動き出しても、開放は入らない（元の設定を読む）" || ng "読み直さなかった後の状態" "nat_pinned_tcp=$(pinned)"

SC restart mapex-run; wait_for 15 lan_ping
expect_ok "最後に、lan -> inet の ping（XDP）" lan_ping

echo "結果: PASS $PASS / FAIL $FAIL"
testbed_finish "$PASS" "$FAIL" 74
