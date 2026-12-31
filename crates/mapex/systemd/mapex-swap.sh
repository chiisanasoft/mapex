#!/bin/bash
# mapex-swap：現ルーターから実機への切り替えを、ケーブルの作業の後は実機だけで進める。
#
# 前提：切り替えのあいだ、作業者（SSH の接続元）はインターネットに出られず、実機を操作できない。
# そこで、ケーブルの作業の前にこのスクリプトを仕掛けておく（systemd-run で起動する）。
#
#   sudo systemd-run --unit=mapex-swap --collect /usr/local/sbin/mapex-swap arm \
#        --lan <LAN の IF> --wan <WAN の IF> --mgmt <管理用の IF> --target <到達を確認する IPv4 アドレス>
#
# 流れ（arm）
#   1. 待機：LAN の IF を UP にして、リンクが上がるのを待つ（--wait 秒まで。既定 3600）。
#      仕掛けた時点で LAN のリンクが上がっていれば、何も変えずにエラーで終わる（ケーブルが残っている）。
#      待つ時間を過ぎたら、何も変えずに終わる。
#      WAN の IF には触れない（回線のケーブルは、先につないであってよい。IF を UP にするのは net up で、
#      ルーター自身宛ての通信の制限と一緒に行う）。
#   2. 切り替え：管理用の IF を無効（down）にして、unit を順に起動する。失敗したら 5 へ。
#   3. 判定：ルーター自身から --target への ping が 3 回続けて通るのを待つ（--judge 秒まで。既定 300）。
#      通らなければ 5 へ。
#   4. 監視：LAN の IF のリンクが --down-secs 秒（既定 60）続けて落ちたら 5 へ（＝ケーブルを戻せば、自動で戻る）。
#      `mapex-swap confirm` で監視を終える（そのまま使い続ける）。
#   5. 戻す：unit を止め、管理用の IF を有効にして、アドレスと経路を元に戻す。
#
# サブコマンド
#   arm       上の流れを実行する（終わるまで動き続ける）
#   confirm   監視を終える（切り替えた状態のままにする）
#   rollback  戻す（待機中なら、何も変えずに終わらせる。arm が動いていなければ、このコマンドが戻す）
#   status    状態と記録を表示する
#
# 状態と記録は /run/mapex-swap（status・log）。記録は標準出力（journal）にも出る。
set -u

DIR=${MAPEX_SWAP_DIR:-/run/mapex-swap}
LAN= WAN= MGMT= TARGETS=()
WAIT=3600 JUDGE=300 DOWN_SECS=60 SETTLE=5 INIT=20

usage() { sed -n '2,29p' "$0" | sed 's/^# \{0,1\}//'; exit "${1:-0}"; }
log() { printf '%s %s\n' "$(date '+%F %T')" "$*" | tee -a "$DIR/log"; }
status() { echo "$1" >"$DIR/status.tmp" && mv "$DIR/status.tmp" "$DIR/status"; log "状態: $1"; }
now() { date +%s; }
carrier() { [ "$(cat "/sys/class/net/$1/carrier" 2>/dev/null)" = 1 ]; }
is_up() { local f; f=$(cat "/sys/class/net/$1/flags" 2>/dev/null) || return 1; (( f & 1 )); }

# --- 切り替えの中身（testbed では MAPEX_SWAP_HOOKS のファイルで置き換える） ---
swap_start() {
    local u
    for u in mapex-net.service mapex-run.service "mapex-dhcpcd@$WAN.service" mapex-dnsmasq.service; do
        log "起動: $u"
        systemctl start "$u" || { log "起動に失敗: $u"; return 1; }
    done
}
# mapex-net を止めると、mapex-run・mapex-dhcpcd@・mapex-dnsmasq も止まる（PartOf）
swap_stop() { systemctl stop mapex-net.service; }
swap_healthy() {
    local t
    for t in "${TARGETS[@]}"; do ping -c 1 -W 2 "$t" >/dev/null 2>&1 && return 0; done
    return 1
}
# 管理用の IF の設定を、ネットワークの管理のサービスにやり直させる（無ければ何もしない）
swap_reconfigure() {
    command -v networkctl >/dev/null 2>&1 || return 0
    systemctl is-active --quiet systemd-networkd.service 2>/dev/null || return 0
    networkctl reconfigure "$1"
}
if [ -n "${MAPEX_SWAP_HOOKS:-}" ]; then
    # shellcheck disable=SC1090
    . "$MAPEX_SWAP_HOOKS"
fi

# --- 管理用の IF ---
mgmt_save() {
    ip -o -4 addr show dev "$MGMT" | awk '{print $4}' >"$DIR/mgmt.addrs"
    ip -4 route show dev "$MGMT" | grep -v 'proto kernel' | sed 's/ linkdown//' >"$DIR/mgmt.routes"
}
mgmt_has() { ip -o -4 addr show dev "$MGMT" | awk '{print $4}' | grep -qxF "$1"; }
mgmt_restore() {
    local a line i missing
    ip link set "$MGMT" up || log "警告: $MGMT を有効にできない"
    swap_reconfigure "$MGMT" || log "警告: $MGMT の設定のやり直しに失敗"
    [ -s "$DIR/mgmt.addrs" ] || { log "$MGMT を有効にした（控えたアドレスは無い）"; return 0; }
    # 管理のサービスがアドレスを付け直すのを待つ。戻らなければ、控えた値を直接付ける
    for ((i = 0; i < 15; i++)); do
        missing=0
        while read -r a; do mgmt_has "$a" || missing=1; done <"$DIR/mgmt.addrs"
        [ "$missing" = 0 ] && break
        sleep 1
    done
    while read -r a; do
        mgmt_has "$a" && continue
        log "$MGMT のアドレスが戻らないので、控えた値を付ける"
        ip addr add "$a" dev "$MGMT" || log "警告: アドレスを付けられない"
    done <"$DIR/mgmt.addrs"
    while read -r line; do
        [ -n "$line" ] || continue
        # shellcheck disable=SC2086
        ip -4 route show dev "$MGMT" | sed 's/ linkdown//' | grep -qxF "$line" || ip -4 route replace $line dev "$MGMT" || log "警告: 経路を戻せない"
    done <"$DIR/mgmt.routes"
    log "$MGMT を有効にして、アドレスと経路を確認した"
}

BROUGHT=()
restore_links() {
    local i
    for i in "${BROUGHT[@]}"; do ip link set "$i" down; done
    BROUGHT=()
}

PHASE=init
# 戻す：unit を止め、管理用の IF を有効にして、終わる
rollback() {
    trap - EXIT TERM INT
    log "戻す: $1"
    swap_stop || log "警告: unit の停止に失敗"
    mgmt_restore
    restore_links
    status "rolled-back: $1"
    rm -f "$DIR/pid"
    exit 1
}
# 待機中の終了：何も変えていないので、UP にした IF を戻すだけ
leave_armed() {
    trap - EXIT TERM INT
    restore_links
    status "$1"
    rm -f "$DIR/pid"
    exit "$2"
}
on_signal() {
    case $PHASE in
        armed) leave_armed "cancelled: 待機中に止められた（何も変更していない）" 3 ;;
        switching | judging | watching) rollback "スクリプトが止められた（$PHASE）" ;;
    esac
    exit 1
}

cmd_arm() {
    local i deadline stable okc down
    [ -n "$LAN" ] && [ -n "$WAN" ] && [ -n "$MGMT" ] || { echo "--lan・--wan・--mgmt が要る" >&2; exit 2; }
    [ "${#TARGETS[@]}" -gt 0 ] || { echo "--target が要る" >&2; exit 2; }
    for i in "$LAN" "$WAN" "$MGMT"; do [ -e "/sys/class/net/$i" ] || { echo "IF $i が無い" >&2; exit 2; }; done
    mkdir -p "$DIR"
    if [ -s "$DIR/pid" ] && kill -0 "$(cat "$DIR/pid")" 2>/dev/null; then echo "すでに動いている（PID $(cat "$DIR/pid")）" >&2; exit 2; fi
    echo $$ >"$DIR/pid"
    rm -f "$DIR/confirm" "$DIR/rollback"
    printf 'LAN=%s\nWAN=%s\nMGMT=%s\n' "$LAN" "$WAN" "$MGMT" >"$DIR/params"
    : >"$DIR/log"
    log "arm: lan=$LAN wan=$WAN mgmt=$MGMT wait=$WAIT judge=$JUDGE down-secs=$DOWN_SECS"
    trap on_signal TERM INT

    # 1. 待機
    PHASE=armed
    # WAN の IF は、ここでは UP にしない（制限の無い状態で、回線に IF を出さない）
    is_up "$LAN" || { ip link set "$LAN" up && BROUGHT+=("$LAN"); }
    sleep "$INIT"
    carrier "$LAN" && leave_armed "error: 仕掛けた時点で $LAN のリンクが上がっている（ケーブルを外してからやり直す。何も変更していない）" 2
    status "armed: $LAN のリンクを待っている（最大 $WAIT 秒）"
    deadline=$(($(now) + WAIT)); stable=0
    while :; do
        [ -e "$DIR/rollback" ] && leave_armed "cancelled: 待機中に取り消された（何も変更していない）" 3
        if carrier "$LAN"; then stable=$((stable + 1)); else stable=0; fi
        [ "$stable" -ge "$SETTLE" ] && break
        [ "$(now)" -ge "$deadline" ] && leave_armed "timeout: リンクが上がらなかった（何も変更していない）" 4
        sleep 1
    done

    # 2. 切り替え
    PHASE=switching
    trap 'rollback "予期しない終了（$PHASE）"' EXIT
    status "switching: リンクが上がった。$MGMT を無効にして、unit を起動する"
    mgmt_save
    ip link set "$MGMT" down || rollback "$MGMT を無効にできない"
    swap_start || rollback "unit の起動に失敗"

    # 3. 判定
    PHASE=judging
    status "judging: ${TARGETS[*]} への到達を待っている（最大 $JUDGE 秒）"
    deadline=$(($(now) + JUDGE)); okc=0
    while :; do
        [ -e "$DIR/rollback" ] && rollback "取り消しの要求"
        if swap_healthy; then okc=$((okc + 1)); else okc=0; fi
        [ "$okc" -ge 3 ] && break
        [ "$(now)" -ge "$deadline" ] && rollback "$JUDGE 秒のうちに、${TARGETS[*]} へ到達できなかった"
        sleep 5
    done

    # 4. 監視
    PHASE=watching
    status "watching: 切り替えに成功。$LAN のリンクが $DOWN_SECS 秒落ちたら戻す（confirm で監視を終える）"
    down=0
    while :; do
        if [ -e "$DIR/confirm" ]; then
            trap - EXIT TERM INT
            status "confirmed: 切り替えた状態で確定（監視を終えた）"
            rm -f "$DIR/pid"
            exit 0
        fi
        [ -e "$DIR/rollback" ] && rollback "取り消しの要求"
        if carrier "$LAN"; then down=0; else down=$((down + 1)); fi
        [ "$down" -ge "$DOWN_SECS" ] && rollback "$LAN のリンクが $DOWN_SECS 秒落ちた（ケーブルが戻された）"
        sleep 1
    done
}

running() { [ -s "$DIR/pid" ] && kill -0 "$(cat "$DIR/pid")" 2>/dev/null; }

cmd_confirm() {
    running || { echo "arm は動いていない" >&2; exit 1; }
    grep -q '^watching' "$DIR/status" || { echo "まだ監視の段階ではない: $(cat "$DIR/status")" >&2; exit 1; }
    touch "$DIR/confirm"
    echo "監視を終えるよう伝えた"
}

cmd_rollback() {
    local i
    if running; then
        touch "$DIR/rollback"
        for ((i = 0; i < 120; i++)); do running || break; sleep 1; done
        cat "$DIR/status"
        return 0
    fi
    # arm が動いていない（confirm の後など）：このコマンドが戻す
    if [ -z "$MGMT" ] && [ -s "$DIR/params" ]; then
        # shellcheck disable=SC1091
        . "$DIR/params"
    fi
    [ -n "$MGMT" ] || { echo "--mgmt が要る" >&2; exit 2; }
    mkdir -p "$DIR"
    [ -e "$DIR/mgmt.addrs" ] || : >"$DIR/mgmt.addrs"
    [ -e "$DIR/mgmt.routes" ] || : >"$DIR/mgmt.routes"
    log "戻す: rollback コマンド"
    swap_stop || log "警告: unit の停止に失敗"
    mgmt_restore
    status "rolled-back: rollback コマンド"
}

cmd_status() {
    [ -e "$DIR/status" ] || { echo "記録が無い"; exit 1; }
    cat "$DIR/status"
    running && echo "arm は動いている（PID $(cat "$DIR/pid")）" || echo "arm は動いていない"
    echo "--- 記録"
    cat "$DIR/log"
}

[ $# -ge 1 ] || usage 2
CMD=$1; shift
while [ $# -gt 0 ]; do
    case $1 in
        --lan) LAN=$2; shift 2 ;;
        --wan) WAN=$2; shift 2 ;;
        --mgmt) MGMT=$2; shift 2 ;;
        --target) TARGETS+=("$2"); shift 2 ;;
        --wait) WAIT=$2; shift 2 ;;
        --judge) JUDGE=$2; shift 2 ;;
        --down-secs) DOWN_SECS=$2; shift 2 ;;
        --settle) SETTLE=$2; shift 2 ;;
        --init) INIT=$2; shift 2 ;;
        -h | --help) usage ;;
        *) echo "不明な引数: $1" >&2; exit 2 ;;
    esac
done
case $CMD in
    arm) cmd_arm ;;
    confirm) cmd_confirm ;;
    rollback) cmd_rollback ;;
    status) cmd_status ;;
    -h | --help) usage ;;
    *) usage 2 ;;
esac
