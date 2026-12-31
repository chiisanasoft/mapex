#!/usr/bin/env bash
# testbed の動作確認。up.sh の後に実行する。
# 「通常の Linux 機能（ip6tnl + nftables）で MAP-E 接続が通る」ことを確認し、
# XDP に置き換えた後も同じ確認が通ることを各フェーズの完了条件にする。
#
#   verify.sh         通常経路（ip6tnl + nftables）だけで確認する（基準構成）
#   verify.sh --xdp   mapex（lan_ingress を lan0、wan_ingress を wan0）を動かした状態で同じ確認を行い、
#                     続けて XDP の確認（[10]〜[17]）を行う。ポートセットの末尾の 1 ブロックは通常経路に残す
#                     mapex のバイナリは MAPEX_BIN（既定は $CARGO_TARGET_DIR/release/mapex）
#
# 失敗した項目があるときは、出力（verify.log）・取得したパケット・失敗時点の状態（fail-state.txt）を
# MAPEX_VERIFY_LOG_DIR（既定は /tmp/mapex-verify）の下に残し、その場所を最後に表示する。
set -uo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib/common.sh"
require_linux_root
XDP=0
case "${1:-}" in
"") ;;
--xdp) XDP=1 ;;
*) die "不明な引数: $1（使い方: verify.sh [--xdp]）" ;;
esac
for ns in $ALL_NS; do ns_exists "$ns" || die "名前空間 $ns がありません。先に testbed/up.sh を実行してください"; done
testbed_begin use

eval "$(mapcalc "$CE_PREFIX" CE_)"
FLOWS="$TESTBED_DIR/tools/flows.py"
LOG_ROOT=${MAPEX_VERIFY_LOG_DIR:-/tmp/mapex-verify}
mkdir -p "$LOG_ROOT"
TMP=$(mktemp -d "$LOG_ROOT/$(date +%Y%m%d-%H%M%S)-XXXX")
KEEP_LOG=1   # 最後まで進んで失敗が 0 件のときだけ消す
exec > >(tee "$TMP/verify.log") 2>&1
BG_PIDS=()
# 名前空間の中で動いている確認用のプロセス（iperf3・tcpdump・flows.py）を止める
kill_ns_procs() {
    local ns pids
    for ns in $ALL_NS; do
        pids=$(ip netns pids "$ns" 2>/dev/null)
        # shellcheck disable=SC2086
        [ -n "$pids" ] && kill $pids 2>/dev/null
    done
}
cleanup() {
    kill_ns_procs; xdp_restore 2>/dev/null
    if [ "$KEEP_LOG" = 1 ]; then echo "ログと取得したパケット: $TMP"; else rm -rf "$TMP"; fi
    testbed_exit_guard
}
trap cleanup EXIT

# 前回の実行の状態を持ち越さない（NAT の 240 件は埋まったままだと次の確認が通らない）
kill_ns_procs
nsx "$NS_ROUTER" conntrack -F >/dev/null 2>&1
nsx "$NS_LAN" ip route flush cache
nsx "$NS_INET" ip route flush cache

# tcpdump -v の出力は内側のパケットが次の行に続くので、1 パケット 1 行にまとめて読む
joined() {
    awk '/^[0-9]/ { if (line != "") print line; line = $0; next }
         { sub(/^[ \t]+/, " "); line = line $0 }
         END { if (line != "") print line }' "$1"
}

pass=0; fail=0
ok()   { pass=$((pass + 1)); printf '  \033[32mPASS\033[0m %s\n' "$1"; }
ng()   { fail=$((fail + 1)); printf '  \033[31mFAIL\033[0m %s\n' "$1"; [ -n "${2:-}" ] && printf '       %s\n' "$2"; fail_state "$1"; }
# 失敗した時点の状態を残す（あとから原因を調査するため）
fail_state() {
    {
        echo "==== FAIL: $1 ($(date +%H:%M:%S.%N))"
        echo "-- router: conntrack $(nsx "$NS_ROUTER" conntrack -C 2>/dev/null) 件"
        nsx "$NS_ROUTER" conntrack -S 2>/dev/null
        nsx "$NS_ROUTER" ip -s link show
        nsx "$NS_ROUTER" ip -6 neigh show
        nsx "$NS_ROUTER" nft list counters 2>/dev/null
        echo "-- ngn"
        nsx "$NS_NGN" ip -s link show
        nsx "$NS_NGN" ip -6 neigh show
        local pair
        for pair in "$NS_ROUTER $ROUTER_LAN_IF" "$NS_ROUTER $ROUTER_WAN_IF" "$NS_LAN $LAN_HOST_IF" "$NS_NGN $NGN_CE_IF"; do
            # shellcheck disable=SC2086
            is_phys $pair || continue
            echo "-- ethtool -S $pair（0 でないもの）"
            # shellcheck disable=SC2086
            nsx ${pair% *} ethtool -S ${pair#* } | grep -v ': 0$'
        done
        echo "-- br"
        nsx "$NS_BR" ip -s link show
        echo "-- inet"
        nsx "$NS_INET" ip -s link show
        nsx "$NS_INET" nstat -az 2>/dev/null | grep -E '^(Udp|Ip)(In|Out|No|Rcvbuf)' 
        nsx "$NS_BR" nft list counters 2>/dev/null
        nsx "$NS_BR" ip -6 neigh show
        echo "-- lan"
        nsx "$NS_LAN" ip neigh show
        nsx "$NS_LAN" ip route show cache
        if [ "$XDP" = 1 ]; then echo "-- mapex stats"; nsx "$NS_ROUTER" "$MAPEX_BIN" stats 2>&1; fi
    } >>"$TMP/fail-state.txt" 2>&1
}
info() { printf '       %s\n' "$1"; }
check() { local name=$1; shift; if "$@" >/dev/null 2>&1; then ok "$name"; else ng "$name"; fi; }

# cap <ns> <if> <秒> <出力> <フィルタ...> … tcpdump をバックグラウンドで開始する
cap() {
    local ns=$1 ifc=$2 sec=$3 out=$4; shift 4
    nsx "$ns" timeout "$sec" tcpdump -i "$ifc" -nn -v -l "$@" >"$out" 2>"$out.err" &
    BG_PIDS+=($!)
    # 取得が始まるまで待つ（決まった時間だけ待つと、tcpdump の起動が遅いときに最初のパケットを取り逃す）
    local i
    for ((i = 0; i < 50; i++)); do grep -q 'listening on' "$out.err" 2>/dev/null && break; sleep 0.1; done
    sleep 0.1
}
bg() { "$@" >/dev/null 2>&1 & BG_PIDS+=($!); sleep 0.4; }
# srv <udp|tcp> <ポート> <コマンド...> … mx-inet でサーバーを起動し、待ち受けが始まるまで待つ
# （同じポートを別のアドレスで待ち受けるときは SRV_ADDR=<アドレス> を付ける）。
# 決まった時間だけ待つと、サーバーの起動が遅いときに最初のパケットが届かず、成立数が足りなくなる
srv() {
    local proto=$1 port=$2 opt i; shift 2
    [ "$proto" = udp ] && opt=-Hlun || opt=-Hltn
    nsx "$NS_INET" "$@" >/dev/null 2>&1 &
    BG_PIDS+=($!)
    for ((i = 0; i < 100; i++)); do
        nsx "$NS_INET" ss "$opt" "${SRV_ADDR:+src $SRV_ADDR and }sport = :$port" 2>/dev/null | grep -q . && return 0
        sleep 0.05
    done
    echo "警告: $proto $port の待ち受けが始まらない" >&2
}

mapcalc_ports "$CE_PREFIX" | sort -n >"$TMP/portset"
in_portset() { grep -qx "$1" "$TMP/portset"; }

# 観測したポートの一覧（1 行 1 ポート）を計算上のポートセットと比べる
compare_ports() {
    local name=$1 file=$2
    sort -n -u "$file" >"$TMP/seen"
    local seen outside nranges
    seen=$(wc -l <"$TMP/seen")
    outside=$(comm -23 "$TMP/seen" "$TMP/portset" | wc -l)
    nranges=$(awk '{print int($1 / 4096)}' "$TMP/seen" | sort -u | wc -l)
    if [ "$seen" -eq "$N" ] && [ "$outside" -eq 0 ]; then
        ok "$name: $seen/$N ポートを使用（$nranges か所、範囲外 0）"
    else
        ng "$name" "使用 $seen/$N、$nranges か所、範囲外 $outside"
    fi
}

echo "CE: ipv4=$CE_IPV4 psid=$CE_PSID addr=$CE_ADDR ports=$CE_PORT_COUNT"

# 同時に張るフローの数。通常経路では全ポート。--xdp では XDP の NAT 表が使う分
N=$CE_PORT_COUNT

# ---- XDP（--xdp のときだけ） -------------------------------------------
# mapex のカウンター・NAT 表の使用数を 1 つ読む
xstat() { nsx "$NS_ROUTER" "$MAPEX_BIN" stats 2>/dev/null | awk -v k="$1" '$1 == k {print $2}'; }
# ip6tnl（map0）を通ったパケット数（受信 + 送信）。XDP で処理した分はここに入らない
tun_pkts() {
    echo $(($(nsx "$NS_ROUTER" cat "/sys/class/net/$ROUTER_TUN_IF/statistics/rx_packets") +
            $(nsx "$NS_ROUTER" cat "/sys/class/net/$ROUTER_TUN_IF/statistics/tx_packets")))
}
tun_rx() { nsx "$NS_ROUTER" cat "/sys/class/net/$ROUTER_TUN_IF/statistics/rx_packets"; }
xdp_on() { nsx "$NS_ROUTER" ip link show "$1" | grep -q 'prog/xdp'; }
# NAT 表が空になる（片付けが終わる）まで待つ
wait_nat_empty() {
    local i used
    for ((i = 0; i < 60; i++)); do
        used=$(($(xstat nat_used_tcp) + $(xstat nat_used_udp) + $(xstat nat_used_icmp)))
        [ "$used" -eq 0 ] && return 0
        sleep 0.5
    done
    return 1
}
# --xdp で変えた設定（nftables、チェックサムのオフロード）を元に戻す
XDP_CHANGED=0
QUEUES_CHANGED=0
# [16] で増やした veth のキューの数を元（1 本）に戻す
UDP4_CHANGED=0
queues_restore() {
    # 物理ポートで変えた RSS のハッシュの対象（UDP）を元（アドレスだけ）に戻す
    if [ "$UDP4_CHANGED" = 1 ]; then UDP4_CHANGED=0; nsx "$NS_ROUTER" ethtool -N "$ROUTER_LAN_IF" rx-flow-hash udp4 sd; fi
    [ "$QUEUES_CHANGED" = 1 ] || return 0
    QUEUES_CHANGED=0
    nsx "$NS_LAN" ethtool -L "$LAN_HOST_IF" tx 1 >/dev/null 2>&1
    nsx "$NS_ROUTER" ethtool -L "$ROUTER_LAN_IF" rx 1 >/dev/null 2>&1
}
xdp_restore() {
    queues_restore
    [ "$XDP_CHANGED" = 1 ] || return 0
    XDP_CHANGED=0
    if net_mode; then
        net_down >/dev/null 2>&1; net_up fallback >/dev/null
    else
        nsx "$NS_ROUTER" nft delete table ip mapex_ce 2>/dev/null
        "$TESTBED_DIR/lib/gen-ce-nft.sh" | nsx "$NS_ROUTER" nft -f -
    fi
    [ "$LAN_PHYS" = 1 ] || nsx "$NS_LAN" ethtool -K "$LAN_HOST_IF" tx on >/dev/null 2>&1
    nsx "$NS_INET" ethtool -K "$INET_HOST_IF" tx on >/dev/null 2>&1
}
# router の LAN 側・WAN 側のリンクが物理ポートか（up.sh の PHYS_LAN・PHYS_WAN）
LAN_PHYS=0; WAN_PHYS=0
is_phys "$NS_ROUTER" "$ROUTER_LAN_IF" && LAN_PHYS=1
is_phys "$NS_ROUTER" "$ROUTER_WAN_IF" && WAN_PHYS=1
# 物理ポートは、XDP を載せる・外すとリンクが落ちることがある。上がって、近隣探索が済むまで待つ
wait_links() {
    [ "$LAN_PHYS" = 1 ] || [ "$WAN_PHYS" = 1 ] || return 0
    sleep 0.5
    wait_carrier "$NS_ROUTER" "$ROUTER_LAN_IF" && wait_carrier "$NS_ROUTER" "$ROUTER_WAN_IF" || echo "警告: リンクが上がらない" >&2
    wait_carrier "$NS_LAN" "$LAN_HOST_IF"; wait_carrier "$NS_NGN" "$NGN_CE_IF"
    local i
    for ((i = 0; i < 20; i++)); do
        nsx "$NS_ROUTER" ping -6 -c 1 -W 1 "$BR_ADDR" >/dev/null 2>&1 &&
            nsx "$NS_LAN" ping -c 1 -W 1 "$ROUTER_LAN_ADDR" >/dev/null 2>&1 && return 0
    done
    echo "警告: リンクが上がった後、到達性が戻らない" >&2
}
MAPEX_PID=""
if [ "$XDP" = 1 ]; then
    [ -x "$MAPEX_BIN" ] || die "mapex のバイナリがありません: $MAPEX_BIN（cargo build --release を実行する）"
    command -v ethtool >/dev/null || die "ethtool がありません"
    # 通常経路に残すのは末尾の 1 ブロック。XDP の NAT 表は残りを使う
    first=${CE_PORT_RANGES%% *}
    BLOCK=$((${first#*-} - ${first%-*} + 1))
    N=$((CE_PORT_COUNT - BLOCK))
    head -n "$N" "$TMP/portset" >"$TMP/portset.xdp"
    tail -n "$BLOCK" "$TMP/portset" >"$TMP/portset.kernel"
    cp "$TMP/portset.xdp" "$TMP/portset"
    in_kernel_portset() { grep -qx "$1" "$TMP/portset.kernel"; }
    XDP_CHANGED=1

    # veth では、送信側がチェックサムの計算を省略したパケット（CHECKSUM_PARTIAL）がそのまま XDP に届く。
    # 実機の NIC では起きないので、端末側の veth でオフロードを切って、計算済みのパケットを流す
    # 物理ポートでは NIC がチェックサムを計算してから送るので、切らない
    [ "$LAN_PHYS" = 1 ] || nsx "$NS_LAN" ethtool -K "$LAN_HOST_IF" tx off >/dev/null
    nsx "$NS_INET" ethtool -K "$INET_HOST_IF" tx off >/dev/null
    # veth への XDP_REDIRECT は、受け取る側（相手の veth）にも XDP プログラムが載っている必要がある
    # （物理ポートの相手側には載せない。MAPEX_VERIFY_NO_DUMMY=1 のときは veth の相手にも載せない）
    if [ "${MAPEX_VERIFY_NO_DUMMY:-0}" != 1 ]; then
        [ "$LAN_PHYS" = 1 ] || nsx "$NS_LAN" "$MAPEX_BIN" dummy --iface "$LAN_HOST_IF" >"$TMP/dummy-lan.log" 2>&1 &
        [ "$WAN_PHYS" = 1 ] || nsx "$NS_NGN" "$MAPEX_BIN" dummy --iface "$NGN_CE_IF" >"$TMP/dummy-ngn.log" 2>&1 &
    fi
    # 通常経路の SNAT は、残した 1 ブロックだけを使う
    if net_mode; then
        net_down >/dev/null || die "mapex net down に失敗しました"
        net_up xdp >"$TMP/net-up.log" 2>&1 || die "mapex net up に失敗しました: $(cat "$TMP/net-up.log")"
    else
        nsx "$NS_ROUTER" nft delete table ip mapex_ce
        CE_KERNEL_BLOCKS=1 "$TESTBED_DIR/lib/gen-ce-nft.sh" | nsx "$NS_ROUTER" nft -f -
    fi

    # mapex を起動し、WAN 側の MAC アドレスを学習するまで待つ
    mapex_start() {
        # タイムアウトは片付けの確認のために短くする（既定値は mapex run --help を参照）
        # MAPEX_RUN_EXTRA で mapex run の引数を追加できる（実験用）
        # shellcheck disable=SC2086
        # MAPEX_NET=1 の構成では、mapex net up と同じ設定ファイルを読む（タイムアウトだけ引数で上書きする）
        local -a conf
        if net_mode; then
            conf=(--config "$NET_CONFIG")
        else
            conf=(--lan-iface "$ROUTER_LAN_IF" --wan-iface "$ROUTER_WAN_IF"
                --rule-ipv6 "$RULE_V6" --rule-ipv4 "$RULE_V4" --ea-bits "$EA_LEN" --psid-offset "$PSID_OFFSET"
                --br-address "$BR_ADDR" --ce-address-format "$CE_ADDR_FORMAT" --prefix "$CE_PREFIX"
                --local-prefix "$LAN_NET" --reserved-ports "$BLOCK" --mss "$TCP_MSS" --tunnel-mtu "$TUN_MTU")
        fi
        ip netns exec "$NS_ROUTER" "$MAPEX_BIN" run "${conf[@]}" \
            --udp-timeout 3 --icmp-timeout 3 --tcp-established-timeout 30 --tcp-transitory-timeout 4 \
            --tcp-closed-timeout 2 --gc-interval-ms 500 ${MAPEX_WAN_SPREAD:+--wan-spread-cpus "$MAPEX_WAN_SPREAD"} ${MAPEX_RUN_EXTRA:-} >"$TMP/mapex.log" 2>&1 &
        MAPEX_PID=$!
        for _ in $(seq 40); do xdp_on "$ROUTER_LAN_IF" && xdp_on "$ROUTER_WAN_IF" && break; sleep 0.3; done
        xdp_on "$ROUTER_LAN_IF" && xdp_on "$ROUTER_WAN_IF" || die "mapex を起動できません: $(cat "$TMP/mapex.log")"
        wait_links
        local ifc
        for ifc in "$ROUTER_LAN_IF" "$ROUTER_WAN_IF"; do
            echo "XDP: $ifc $(nsx "$NS_ROUTER" ethtool -i "$ifc" 2>/dev/null | sed -n 's/^driver: //p') $(nsx "$NS_ROUTER" ip -o link show "$ifc" | grep -o ' xdp[a-z]* ' | tr -d ' ')"
        done
        echo "XDP: $(cat "$TMP/mapex.log")"
        echo "XDP: rp_filter all=$(nsx "$NS_ROUTER" sysctl -n net.ipv4.conf.all.rp_filter) $ROUTER_WAN_IF=$(nsx "$NS_ROUTER" sysctl -n "net.ipv4.conf.$ROUTER_WAN_IF.rp_filter")（変更していない）"

        # WAN 側の MAC アドレスは、BR から届いたパケットで学習する。学習するまでのパケットは通常経路を通る。
        # XDP を載せた直後は近隣探索のやり直しで応答が 1 秒ほど遅れることがあるので、XDP で処理されるまで繰り返す
        for _ in 1 2 3 4 5; do
            nat_before=$(xstat lan_nat)
            nsx "$NS_LAN" ping -c 1 -W 3 "$INET_HOST_ADDR" >/dev/null 2>&1
            [ "$(xstat lan_nat)" -gt "$nat_before" ] && break
        done
        [ "$(xstat lan_nat)" -gt 0 ] || die "WAN 側の MAC アドレスを学習できない: $(nsx "$NS_ROUTER" "$MAPEX_BIN" stats | tr '\n' ' ')"
    }
    mapex_start
    learned=$(xstat lan_pass_no_wan_l2)
    sleep 0.5
    nsx "$NS_ROUTER" conntrack -F >/dev/null 2>&1
    echo "XDP: 学習が済むまでに通常経路を通ったパケット $learned 個（以降の集計には含めない）"
    TUN_BEFORE=$(tun_pkts)
fi

# ------------------------------------------------------------------------
echo "[1] IPv6 の到達性"
check "router -> BR ($BR_ADDR) ping6" nsx "$NS_ROUTER" ping -6 -c 2 -W 2 "$BR_ADDR"

# ------------------------------------------------------------------------
echo "[2] ping とカプセル化"
cap "$NS_NGN" "$NGN_CE_IF" 5 "$TMP/ngn.txt" ip6
cap "$NS_INET" "$INET_HOST_IF" 5 "$TMP/inet-icmp.txt" 'icmp[icmptype] == icmp-echo'
check "lan -> inet ($INET_HOST_ADDR) ping" nsx "$NS_LAN" ping -c 3 -W 2 "$INET_HOST_ADDR"
sleep 1
joined "$TMP/ngn.txt" >"$TMP/ngn.j"
if grep -q "$CE_ADDR > $BR_ADDR: IP .* $CE_IPV4 > $INET_HOST_ADDR" "$TMP/ngn.j" &&
   grep -q "$BR_ADDR > $CE_ADDR: IP .* $INET_HOST_ADDR > $CE_IPV4" "$TMP/ngn.j"; then
    ok "NGN 上は IPv4-in-IPv6（CE <-> BR、内側の送信元は $CE_IPV4）"
else
    ng "NGN 上のカプセル化" "$(head -2 "$TMP/ngn.j")"
fi
if grep -q '192\.168\.' "$TMP/ngn.txt"; then ng "LAN のアドレスが NGN に出ている"; else ok "LAN のアドレスは NGN に出ていない"; fi
id=$(grep -o 'id [0-9]*, seq' "$TMP/inet-icmp.txt" | head -1 | awk '{print $2}' | tr -d ,)
if [ -n "$id" ] && in_portset "$id" && grep -q "$CE_IPV4 > $INET_HOST_ADDR" "$TMP/inet-icmp.txt"; then
    ok "inet 側で見える echo の ID ($id) はポートセット内"
else
    ng "echo の ID がポートセット外" "id=${id:-なし}"
fi

# ------------------------------------------------------------------------
echo "[3] TCP"
srv tcp 5201 iperf3 -s -p 5201
cap "$NS_INET" "$INET_HOST_IF" 6 "$TMP/syn.txt" 'tcp[tcpflags] & tcp-syn != 0 and tcp[tcpflags] & tcp-ack == 0'
if nsx "$NS_LAN" iperf3 -c "$INET_HOST_ADDR" -p 5201 -t 2 >"$TMP/iperf-tcp.txt" 2>&1; then
    ok "iperf3 TCP（lan -> inet）"
    info "$(grep -E 'sender|receiver' "$TMP/iperf-tcp.txt" | tail -1 | sed 's/^ *//')（veth 上の参考値。性能の主張には使わない）"
else
    ng "iperf3 TCP" "$(tail -2 "$TMP/iperf-tcp.txt")"
fi
check "iperf3 TCP 逆方向（inet -> lan、-R）" nsx "$NS_LAN" iperf3 -c "$INET_HOST_ADDR" -p 5201 -t 2 -R
sleep 0.5
if grep -q "mss $TCP_MSS" "$TMP/syn.txt"; then ok "SYN の MSS が $TCP_MSS に書き換わっている"; else ng "SYN の MSS" "$(grep -o 'mss [0-9]*' "$TMP/syn.txt" | head -1)"; fi

# ------------------------------------------------------------------------
echo "[4] UDP"
if nsx "$NS_LAN" iperf3 -c "$INET_HOST_ADDR" -p 5201 -u -b 20M -l 1200 -t 2 >"$TMP/iperf-udp.txt" 2>&1; then
    ok "iperf3 UDP（lan -> inet、20Mbit/s）"
    info "$(grep receiver "$TMP/iperf-udp.txt" | tail -1 | sed 's/^ *//')"
else
    ng "iperf3 UDP" "$(tail -2 "$TMP/iperf-udp.txt")"
fi

# ------------------------------------------------------------------------
echo "[5] MTU（トンネルは $TUN_MTU）"
fit=$((TUN_MTU - 28))
check "DF 付き ${TUN_MTU} バイトの ping は通る" nsx "$NS_LAN" ping -c 1 -W 2 -M do -s "$fit" "$INET_HOST_ADDR"
out=$(nsx "$NS_LAN" ping -c 1 -W 2 -M do -s $((fit + 1)) "$INET_HOST_ADDR" 2>&1)
if echo "$out" | grep -q "mtu = $TUN_MTU"; then
    ok "DF 付き $((TUN_MTU + 1)) バイトは Fragmentation Needed（mtu = $TUN_MTU）が返る"
else
    ng "Fragmentation Needed が返らない" "$(echo "$out" | sed -n 2p)"
fi

# ------------------------------------------------------------------------
echo "[6] 全 $N ポートの使用"
# XDP では、ここまでの通信の要素が片付いてから数える（通常経路では conntrack を消している）
[ "$XDP" = 1 ] && { wait_nat_empty || ng "NAT 表が空にならない"; }
# 多数の通信の確認に使うサーバーのポートは、--xdp と通常経路だけの確認で分ける。
# --xdp の確認の後は、サーバー側に終了待ち（LAST-ACK）の TCP の接続が残る。flows.py のクライアントは応答を受け取ると
# 終了し（FIN を送る）、サーバーは接続を閉じずに保持する。この確認は片方向の FIN のタイムアウトを 4 秒にしているので、
# サーバーを止める時点では NAT の要素が消えていて、サーバーの FIN は破棄される（wan_drop_no_entry。NAT としては通常の動作）。
# 直後に通常経路だけの確認を実行すると、同じ外側ポート・同じサーバーのポートの組に当たり、接続に失敗することがあった
# （MAPEX_NET=1 の構成で確認）
if [ "$XDP" = 1 ]; then MANY_PORT=9000; OVER_PORT=9001; else MANY_PORT=9010; OVER_PORT=9011; fi
srv udp "$MANY_PORT" python3 "$FLOWS" server udp "$INET_HOST_ADDR" "$MANY_PORT" "$TMP/udp-peers.txt"
res=$(nsx "$NS_LAN" python3 "$FLOWS" client udp "$INET_HOST_ADDR" "$MANY_PORT" "$N" 4)
[ "$res" = "ok=$N fail=0" ] && ok "UDP $N フロー同時: $res" || ng "UDP $N フロー同時" "$res"
awk '{print $2}' "$TMP/udp-peers.txt" >"$TMP/udp-ports.txt"
compare_ports "UDP" "$TMP/udp-ports.txt"

srv tcp "$MANY_PORT" python3 "$FLOWS" server tcp "$INET_HOST_ADDR" "$MANY_PORT" "$TMP/tcp-peers.txt"
res=$(nsx "$NS_LAN" python3 "$FLOWS" client tcp "$INET_HOST_ADDR" "$MANY_PORT" "$N" 6)
[ "$res" = "ok=$N fail=0" ] && ok "TCP $N 接続同時: $res" || ng "TCP $N 接続同時" "$res"
awk '{print $2}' "$TMP/tcp-peers.txt" >"$TMP/tcp-ports.txt"
compare_ports "TCP" "$TMP/tcp-ports.txt"
[ "$XDP" = 1 ] && wait_nat_empty

# 直前までの ping の conntrack が残っていると ID が足りなくなるので消してから測る
nsx "$NS_ROUTER" conntrack -D -p icmp >/dev/null 2>&1
cap "$NS_INET" "$INET_HOST_IF" 6 "$TMP/icmp-ids.txt" 'icmp[icmptype] == icmp-echo'
res=$(nsx "$NS_LAN" python3 "$FLOWS" client icmp "$INET_HOST_ADDR" "$N" 4)
[ "$res" = "ok=$N fail=0" ] && ok "ICMP echo $N 個（ID 別）: $res" || ng "ICMP echo $N 個" "$res"
sleep 1
grep -o 'id [0-9]*, seq' "$TMP/icmp-ids.txt" | awk '{print $2}' | tr -d , >"$TMP/icmp-ports.txt"
compare_ports "ICMP の ID" "$TMP/icmp-ports.txt"
nsx "$NS_ROUTER" conntrack -D -p icmp >/dev/null 2>&1

# ------------------------------------------------------------------------
echo "[7] $N 件を超えたときの挙動"
extra=20
[ "$XDP" = 1 ] && { wait_nat_empty || ng "NAT 表が空にならない"; full_before=$(xstat lan_drop_full_udp); new_before=$(xstat lan_new_udp); }
srv udp "$OVER_PORT" python3 "$FLOWS" server udp "$INET_HOST_ADDR" "$OVER_PORT" "$TMP/udp-over.txt"
res=$(nsx "$NS_LAN" python3 "$FLOWS" client udp "$INET_HOST_ADDR" "$OVER_PORT" $((N + extra)) 4)
if [ "$res" = "ok=$N fail=$extra" ]; then
    ok "同一宛先へ UDP $((N + extra)) フロー: $N 本だけ成立（$res）"
else
    ng "同一宛先へ UDP $((N + extra)) フロー" "$res"
fi

if [ "$XDP" = 1 ]; then
    full=$(($(xstat lan_drop_full_udp) - full_before))
    new=$(($(xstat lan_new_udp) - new_before))
    # 使用数（nat_used_udp）は、クライアントが応答を待つ 4 秒のあいだに片付けが始まるので、確保した数で確認する
    if [ "$full" -ge "$extra" ] && [ "$new" -eq "$N" ]; then
        ok "表が埋まった分は破棄して数えている（lan_new_udp +$new、lan_drop_full_udp +$full）"
    else
        ng "表が埋まったときの破棄" "lan_new_udp +$new、lan_drop_full_udp +$full"
    fi
fi

# ------------------------------------------------------------------------
echo "[8] 擬似BR のポート振り分け"
set -- $BR_EXTRA_CE_PREFIXES
eval "$(mapcalc "$1" OTHER_)"
other_port=${OTHER_PORT_RANGES%%-*}
own_port=${CE_PORT_RANGES%%-*}
br_counter() { nsx "$NS_BR" nft list counter ip mapex_br "$1" | awk '/packets/ {print $2}'; }
no_ce_before=$(br_counter no_ce)
cap "$NS_NGN" "$NGN_BR_IF" 4 "$TMP/br-out.txt" 'ip6 proto 4'
cap "$NS_ROUTER" "$ROUTER_WAN_IF" 4 "$TMP/router-in.txt" 'ip6 proto 4'
udp_from_inet() { nsx "$NS_INET" bash -c "echo x >/dev/udp/$CE_IPV4/$1" 2>/dev/null; }
udp_from_inet "$own_port"; udp_from_inet "$other_port"; udp_from_inet 80
sleep 1.5
joined "$TMP/br-out.txt" >"$TMP/br-out.j"
if grep -q "$BR_ADDR > $CE_ADDR: IP .*$CE_IPV4\.$own_port" "$TMP/br-out.j"; then
    ok "$CE_IPV4:$own_port（PSID $CE_PSID）宛 -> $CE_ADDR"
else
    ng "自分のポート宛が CE に向かない" "$(cat "$TMP/br-out.j")"
fi
if grep -q "$BR_ADDR > $OTHER_ADDR: IP .*$CE_IPV4\.$other_port" "$TMP/br-out.j"; then
    ok "$CE_IPV4:$other_port（PSID $OTHER_PSID）宛 -> 別の CE $OTHER_ADDR"
else
    ng "別 PSID 宛が別の CE に向かない" "$(cat "$TMP/br-out.j")"
fi
if grep -q "$CE_IPV4\.$other_port" "$TMP/router-in.txt"; then ng "別 PSID 宛が router に届いた"; else ok "別 PSID 宛は router に届かない"; fi
no_ce_after=$(br_counter no_ce)
[ $((no_ce_after - no_ce_before)) -eq 1 ] && ok "ポート 80（A=0）宛は BR が破棄（no_ce +1）" || ng "ポート 80 宛の破棄" "no_ce $no_ce_before -> $no_ce_after"

# ------------------------------------------------------------------------
echo "[9] 範囲外ポートの検査と後始末"
bad=$(br_counter bad_src)
[ "$bad" -eq 0 ] && ok "BR の上り検査: ポートセット外の送信元 0 件" || ng "BR の上り検査" "bad_src=$bad"
leak=$(nsx "$NS_ROUTER" nft list counter ip "$(ce_nft_table)" not_natted | awk '/packets/ {print $2}')
info "CE で SNAT されずに BR へ出ようとしたパケット: $leak"
veths=$(ip -o link show type veth 2>/dev/null | wc -l)
[ "$veths" -eq 0 ] && ok "名前空間の外に veth は無い" || ng "名前空間の外に veth がある" "$veths 本"

# ------------------------------------------------------------------------
if [ "$XDP" = 1 ]; then
    echo "[10] XDP で処理した数"
    lan_nat=$(xstat lan_nat); wan_nat=$(xstat wan_nat)
    tun_delta=$(($(tun_pkts) - TUN_BEFORE))
    # IPv4 の通信だけを数える（MAPEX_NET=1 の構成では、ルーター自身宛ての制限のために IPv6 も conntrack の対象になる）
    ct=$(nsx "$NS_ROUTER" conntrack -L -f ipv4 2>/dev/null | wc -l)
    if [ "${lan_nat:-0}" -gt 0 ] && [ "${wan_nat:-0}" -gt 0 ] && [ "$tun_delta" -eq 0 ] && [ "${ct:-1}" -eq 0 ]; then
        ok "行き・戻りとも XDP で処理（lan_nat=$lan_nat、wan_nat=$wan_nat、$ROUTER_TUN_IF の送受信 +$tun_delta、conntrack $ct 件）"
    else
        ng "XDP 以外を通った通信がある" "lan_nat=${lan_nat:-なし}、wan_nat=${wan_nat:-なし}、$ROUTER_TUN_IF の送受信 +$tun_delta、conntrack ${ct:-不明} 件"
    fi
    info "$(nsx "$NS_ROUTER" "$MAPEX_BIN" stats | awk '$2 > 0' | tr '\n' ' ')"

    # SYN と SYN+ACK の MSS。SYN は [3] で確認済み。SYN+ACK は LAN 側で見る
    clamped_before=$(xstat wan_mss_clamped)
    cap "$NS_LAN" "$LAN_HOST_IF" 4 "$TMP/synack.txt" 'tcp[tcpflags] & (tcp-syn|tcp-ack) == (tcp-syn|tcp-ack)'
    # [3] で起動した iperf3 のサーバーに接続だけする
    nsx "$NS_LAN" timeout 3 bash -c "exec 3<>/dev/tcp/$INET_HOST_ADDR/5201" 2>/dev/null
    sleep 1
    clamped=$(($(xstat wan_mss_clamped) - clamped_before))
    if grep -q "mss $TCP_MSS" "$TMP/synack.txt" && [ "$clamped" -ge 1 ]; then
        ok "SYN+ACK の MSS を XDP が $TCP_MSS に書き換えている（wan_mss_clamped +$clamped、lan_mss_clamped=$(xstat lan_mss_clamped)）"
    else
        ng "SYN+ACK の MSS" "$(grep -o 'mss [0-9]*' "$TMP/synack.txt" | head -1)、wan_mss_clamped +$clamped"
    fi

    echo "[11] EIM とフィルタリング、wan_ingress の破棄と PASS（mx-ngn から直接送り込む）"
    INJECT="$TESTBED_DIR/tools/inject.py"
    kernel_port=$(head -1 "$TMP/portset.kernel")
    # expect_stat <名前> <カウンター> <inject.py の引数...> … カウンターがちょうど 1 増えることを確認する
    expect_stat() {
        local name=$1 key=$2 before after; shift 2
        before=$(xstat "$key")
        nsx "$NS_NGN" python3 "$INJECT" "$@"
        sleep 0.3
        after=$(xstat "$key")
        [ $((after - before)) -eq 1 ] && ok "$name（$key +1）" || ng "$name" "$key $before -> $after"
    }
    # 同じ内側の (IP, ポート) から 2 つの宛先へ送る。inet 側には一時的に 2 つ目のアドレスを付ける
    INET_ADDR2=${INET_HOST_ADDR%.*}.11
    THIRD=${INET_HOST_ADDR%.*}.99
    nsx "$NS_INET" ip addr add "$INET_ADDR2/$INET_PLEN" dev "$INET_HOST_IF"
    SRV_ADDR=$INET_HOST_ADDR srv udp 9100 python3 "$FLOWS" server udp "$INET_HOST_ADDR" 9100 "$TMP/eim-peers1.txt"
    SRV_ADDR=$INET_ADDR2 srv udp 9100 python3 "$FLOWS" server udp "$INET_ADDR2" 9100 "$TMP/eim-peers2.txt"
    nsx "$NS_LAN" python3 "$TESTBED_DIR/tools/eim.py" 3 "$INET_HOST_ADDR:9100" "$INET_ADDR2:9100" >"$TMP/eim-seen.txt" &
    eim_pid=$!
    sleep 1
    eim_port=$(awk '{print $2}' "$TMP/eim-peers1.txt")
    eim_port2=$(awk '{print $2}' "$TMP/eim-peers2.txt")
    if [ -n "$eim_port" ] && [ "$eim_port" = "$eim_port2" ] && in_portset "$eim_port"; then
        ok "EIM：2 つの宛先（$INET_HOST_ADDR、$INET_ADDR2）から見た外側ポートが同じ（$eim_port）"
    else
        ng "EIM" "外側ポート: ${eim_port:-なし} と ${eim_port2:-なし}"
    fi
    # 送っていない相手（$THIRD）から、その外側ポート宛てに送り込む
    nsx "$NS_NGN" python3 "$INJECT" "$BR_ADDR" "$CE_ADDR" "$THIRD" "$CE_IPV4" "${eim_port:-1}"
    wait "$eim_pid"
    seen=$(sort "$TMP/eim-seen.txt" | tr '\n' ' ')
    if [ "$seen" = "$INET_HOST_ADDR $INET_ADDR2 $THIRD " ]; then
        ok "割り当て済みのポート宛ては、送っていない相手（$THIRD）からも端末に届く"
    else
        ng "フィルタリング" "届いた送信元: $seen"
    fi
    nsx "$NS_INET" ip addr del "$INET_ADDR2/$INET_PLEN" dev "$INET_HOST_IF"

    wait_nat_empty
    cap "$NS_LAN" "$LAN_HOST_IF" 5 "$TMP/lan-inject.txt" udp
    expect_stat "別 PSID のポート宛ては破棄" wan_drop_port \
        "$BR_ADDR" "$CE_ADDR" "$INET_HOST_ADDR" "$CE_IPV4" "$other_port"
    expect_stat "ポート 80（A=0）宛ては破棄" wan_drop_port \
        "$BR_ADDR" "$CE_ADDR" "$INET_HOST_ADDR" "$CE_IPV4" 80
    expect_stat "内側の宛先が LAN のアドレスなら破棄" wan_drop_inner_dst \
        "$BR_ADDR" "$CE_ADDR" "$INET_HOST_ADDR" "$LAN_HOST_ADDR" "$own_port"
    expect_stat "割り当てていないポート宛ては破棄" wan_drop_no_entry \
        "$BR_ADDR" "$CE_ADDR" "$INET_HOST_ADDR" "$CE_IPV4" "$own_port"
    expect_stat "送信元が BR でなければ XDP では処理しない" wan_pass_not_tunnel \
        "$NGN_BR_ADDR" "$CE_ADDR" "$INET_HOST_ADDR" "$CE_IPV4" "$own_port"
    expect_stat "通常経路に残したポート宛ては元のまま通常経路へ" wan_pass_kernel_port \
        "$BR_ADDR" "$CE_ADDR" "$INET_HOST_ADDR" "$CE_IPV4" "$kernel_port"
    sleep 1
    if grep -q '\.40000 >' "$TMP/lan-inject.txt"; then
        ng "送り込んだパケットが LAN に届いた" "$(head -2 "$TMP/lan-inject.txt")"
    else
        ok "送り込んだパケットは LAN に届いていない"
    fi

    echo "[12] 通常経路との併用（残した $BLOCK ポート）"
    kp_before=$(xstat wan_pass_kernel_port)
    cap "$NS_INET" "$INET_HOST_IF" 4 "$TMP/router-icmp.txt" 'icmp[icmptype] == icmp-echo'
    check "ルーター自身から inet への ping" nsx "$NS_ROUTER" ping -c 2 -W 2 "$INET_HOST_ADDR"
    sleep 1
    rid=$(grep -o 'id [0-9]*, seq' "$TMP/router-icmp.txt" | head -1 | awk '{print $2}' | tr -d ,)
    kp=$(($(xstat wan_pass_kernel_port) - kp_before))
    if [ -n "$rid" ] && in_kernel_portset "$rid" && [ "$kp" -ge 2 ]; then
        ok "ルーター自身の通信は、残したポート（ID $rid）で通常経路を通る（wan_pass_kernel_port +$kp）"
    else
        ng "ルーター自身の通信のポート" "id=${rid:-なし}、wan_pass_kernel_port +$kp"
    fi
    nsx "$NS_ROUTER" conntrack -F >/dev/null 2>&1

    echo "[13] 片付けと再利用"
    srv udp 9200 python3 "$FLOWS" server udp "$INET_HOST_ADDR" 9200 "$TMP/gc-peers1.txt"
    nsx "$NS_LAN" python3 "$FLOWS" client udp "$INET_HOST_ADDR" 9200 "$N" 4 >/dev/null
    used=$(xstat nat_used_udp)
    new_before=$(xstat lan_new_udp)
    if [ "$used" -eq "$N" ] && wait_nat_empty; then
        ok "タイムアウト後に UDP の $used 件がすべて片付いた（nat_used_udp=0）"
    else
        ng "片付け" "片付け前 nat_used_udp=$used、片付け後 $(xstat nat_used_udp)"
    fi
    res=$(nsx "$NS_LAN" python3 "$FLOWS" client udp "$INET_HOST_ADDR" 9200 "$N" 4)
    new=$(($(xstat lan_new_udp) - new_before))
    if [ "$res" = "ok=$N fail=0" ] && [ "$new" -eq "$N" ]; then
        ok "空いた slot を再利用して UDP $N フローが成立（lan_new_udp +$new）"
    else
        ng "slot の再利用" "$res、lan_new_udp +$new"
    fi

    # TCP は、終了（FIN・RST）を見たら成立中のタイムアウト（この確認では 30 秒）を待たずに片付ける
    nsx "$NS_LAN" timeout 3 bash -c "exec 3<>/dev/tcp/$INET_HOST_ADDR/5201" 2>/dev/null
    tcp_used=$(xstat nat_used_tcp)
    t0=$(date +%s)
    for _ in $(seq 20); do [ "$(xstat nat_used_tcp)" -eq 0 ] && break; sleep 0.5; done
    t1=$(date +%s)
    if [ "$tcp_used" -ge 1 ] && [ "$(xstat nat_used_tcp)" -eq 0 ] && [ $((t1 - t0)) -lt 10 ]; then
        ok "終了した TCP 接続は早めに片付く（nat_used_tcp $tcp_used -> 0、$((t1 - t0)) 秒）"
    else
        ng "TCP の早めの片付け" "nat_used_tcp $tcp_used -> $(xstat nat_used_tcp)、$((t1 - t0)) 秒"
    fi

    echo "[14] 使い回し（XDP の $N ポートがすべて使用中のとき）"
    wait_nat_empty || ng "NAT 表が空にならない"
    SHARE=100
    over=10
    # 送信元ポートは通信ごとに別のものを指定する（OS に任せると、直前の通信と同じ送信元ポートが
    # 選ばれることがあり、その分は同じ内側の (IP, ポート) として扱われて、数が変わる）
    # share_round <名前> … UDP で、$N ポートを埋めてから別の相手（同じアドレスの別のポート）へ送る
    share_round() {
        local name=$1 res1 res2 new0 sh0 lsh0 wsh0 full0
        new0=$(xstat lan_new_udp); sh0=$(xstat lan_new_shared_udp)
        lsh0=$(xstat lan_nat_shared); wsh0=$(xstat wan_nat_shared); full0=$(xstat lan_drop_full_udp)
        res1=$(nsx "$NS_LAN" python3 "$FLOWS" client udp "$INET_HOST_ADDR" 9300 "$N" 3 20000)
        res2=$(nsx "$NS_LAN" python3 "$FLOWS" client udp "$INET_HOST_ADDR" 9301 "$SHARE" 3 21000)
        local used conn sconn sports
        used=$(xstat nat_used_udp); conn=$(xstat nat_conn_udp)
        sconn=$(xstat nat_shared_conn_udp); sports=$(xstat nat_shared_ports_udp)
        if [ "$res1" = "ok=$N fail=0" ] && [ "$res2" = "ok=$SHARE fail=0" ] &&
            [ $(($(xstat lan_new_udp) - new0)) -eq "$N" ] &&
            [ $(($(xstat lan_new_shared_udp) - sh0)) -eq "$SHARE" ]; then
            ok "$name：$N ポートが使用中でも、別の相手への UDP $SHARE フローが成立（合計 $((N + SHARE)) 本、lan_new_shared_udp +$SHARE）"
        else
            ng "$name：使い回し" "1 回目 $res1、2 回目 $res2、lan_new_udp +$(($(xstat lan_new_udp) - new0))、lan_new_shared_udp +$(($(xstat lan_new_shared_udp) - sh0))"
        fi
        if [ "$used" -eq "$N" ] && [ "$conn" -eq $((N + SHARE)) ] && [ "$sconn" -eq "$SHARE" ] && [ "$sports" -ge 1 ]; then
            ok "$name：stats は使用中のポート $used、通信 $conn 本（うち使い回し $sconn 本、$sports ポート）"
        else
            ng "$name：stats の表示" "nat_used_udp=$used nat_conn_udp=$conn nat_shared_conn_udp=$sconn nat_shared_ports_udp=$sports"
        fi
        local lsh wsh
        lsh=$(($(xstat lan_nat_shared) - lsh0)); wsh=$(($(xstat wan_nat_shared) - wsh0))
        if [ "$lsh" -ge "$SHARE" ] && [ "$wsh" -ge "$SHARE" ] && [ $(($(xstat lan_drop_full_udp) - full0)) -eq 0 ]; then
            ok "$name：使い回しの経路で処理した数を別に数えている（lan_nat_shared +$lsh、wan_nat_shared +$wsh）"
        else
            ng "$name：使い回しのカウンター" "lan_nat_shared +$lsh、wan_nat_shared +$wsh、lan_drop_full_udp +$(($(xstat lan_drop_full_udp) - full0))"
        fi
    }
    srv udp 9300 python3 "$FLOWS" server udp "$INET_HOST_ADDR" 9300 "$TMP/share-peers1.txt"
    srv udp 9301 python3 "$FLOWS" server udp "$INET_HOST_ADDR" 9301 "$TMP/share-peers2.txt"
    share_round "1 回目"
    # 外側ポートは増えていない（2 つ目の相手から見えるポートは、1 つ目の相手が見たポートの一部）
    extra_ports=$(awk '{print $2}' "$TMP/share-peers2.txt" | sort -u | grep -vxFf <(awk '{print $2}' "$TMP/share-peers1.txt" | sort -u) | wc -l)
    if [ "$(wc -l <"$TMP/share-peers2.txt")" -eq "$SHARE" ] && [ "$extra_ports" -eq 0 ]; then
        ok "使い回しの通信は、使用中の外側ポートを使っている（新しいポート 0 個）"
    else
        ng "使い回しの外側ポート" "2 つ目の相手が見た送信元 $(wc -l <"$TMP/share-peers2.txt") 個、うち 1 つ目の相手が見ていないポート $extra_ports 個"
    fi

    # 同じ相手（IP・ポート）へは、外側ポートの数（$N）までしか割り当てられない。
    # 9301 番へは $SHARE 本が使用中なので、あと $((N - SHARE)) 本。それを超えた分は破棄して数える
    full0=$(xstat lan_drop_full_udp); sh0=$(xstat lan_new_shared_udp)
    res=$(nsx "$NS_LAN" python3 "$FLOWS" client udp "$INET_HOST_ADDR" 9301 $((N - SHARE + over)) 2 22000)
    full=$(($(xstat lan_drop_full_udp) - full0)); sh=$(($(xstat lan_new_shared_udp) - sh0))
    if [ "$res" = "ok=$((N - SHARE)) fail=$over" ] && [ "$sh" -eq $((N - SHARE)) ] && [ "$full" -eq "$over" ]; then
        ok "同じ相手へは $N 本まで。超えた分は破棄して数える（$res、lan_new_shared_udp +$sh、lan_drop_full_udp +$full）"
    else
        ng "同じ相手への上限" "$res、lan_new_shared_udp +$sh、lan_drop_full_udp +$full"
    fi

    # 片付け：使い回しの通信も持ち主もタイムアウトで消え、外側ポートが空く
    if wait_nat_empty && [ "$(xstat nat_conn_udp)" -eq 0 ] && [ "$(xstat nat_shared_conn_udp)" -eq 0 ]; then
        ok "タイムアウト後に、使い回しの通信を含めてすべて片付いた（nat_used_udp=0、nat_conn_udp=0）"
    else
        ng "使い回しの片付け" "nat_used_udp=$(xstat nat_used_udp) nat_conn_udp=$(xstat nat_conn_udp) nat_shared_conn_udp=$(xstat nat_shared_conn_udp)"
    fi
    share_round "片付け後"

    # TCP：$N 接続で埋めてから、別のポートへ接続する
    wait_nat_empty
    srv tcp 9300 python3 "$FLOWS" server tcp "$INET_HOST_ADDR" 9300 "$TMP/share-tcp1.txt"
    srv tcp 9301 python3 "$FLOWS" server tcp "$INET_HOST_ADDR" 9301 "$TMP/share-tcp2.txt"
    sh0=$(xstat lan_new_shared_tcp)
    res1=$(nsx "$NS_LAN" python3 "$FLOWS" client tcp "$INET_HOST_ADDR" 9300 "$N" 4 23000)
    res2=$(nsx "$NS_LAN" python3 "$FLOWS" client tcp "$INET_HOST_ADDR" 9301 50 4 24000)
    sh=$(($(xstat lan_new_shared_tcp) - sh0))
    if [ "$res1" = "ok=$N fail=0" ] && [ "$res2" = "ok=50 fail=0" ] && [ "$sh" -eq 50 ]; then
        ok "TCP：$N 接続が使用中でも、別の相手への 50 接続が成立（lan_new_shared_tcp +$sh）"
    else
        ng "TCP の使い回し" "1 回目 $res1、2 回目 $res2、lan_new_shared_tcp +$sh"
    fi

    # ICMP echo：相手はアドレスだけで区別する。inet 側に一時的に 2 つ目のアドレスを付ける
    wait_nat_empty
    nsx "$NS_INET" ip addr add "$INET_ADDR2/$INET_PLEN" dev "$INET_HOST_IF"
    sh0=$(xstat lan_new_shared_icmp)
    res1=$(nsx "$NS_LAN" python3 "$FLOWS" client icmp "$INET_HOST_ADDR" "$N" 3)
    res2=$(nsx "$NS_LAN" python3 "$FLOWS" client icmp "$INET_ADDR2" 50 3 5000)
    sh=$(($(xstat lan_new_shared_icmp) - sh0))
    if [ "$res1" = "ok=$N fail=0" ] && [ "$res2" = "ok=50 fail=0" ] && [ "$sh" -eq 50 ]; then
        ok "ICMP echo：$N 個の ID が使用中でも、別の相手への 50 個が成立（lan_new_shared_icmp +$sh）"
    else
        ng "ICMP echo の使い回し" "1 回目 $res1、2 回目 $res2、lan_new_shared_icmp +$sh"
    fi
    nsx "$NS_INET" ip addr del "$INET_ADDR2/$INET_PLEN" dev "$INET_HOST_IF"
    info "$(nsx "$NS_ROUTER" "$MAPEX_BIN" stats | grep -E 'shared|drop_race|drop_error|drop_full' | awk '$2 > 0' | tr '\n' ' ')"

    echo "[15] 使い回しの詳細（ICMP エラー、フィルタリング、持ち主が別の相手へ送る場合）"
    wait_nat_empty || ng "NAT 表が空にならない"
    NATCHECK="$TESTBED_DIR/tools/natcheck.py"
    CLOSED=9499   # mx-inet で待ち受けていないポート（ICMP の port unreachable が返る）
    srv udp 9402 python3 "$NATCHECK" server "$INET_HOST_ADDR" "$TMP/nc-server.txt" 9400 9401 9402
    # mx-lan の natcheck.py client に、名前付きパイプでコマンドを送る
    mkfifo "$TMP/nc.ctl"
    nsx "$NS_LAN" python3 "$NATCHECK" client <"$TMP/nc.ctl" >"$TMP/nc.out" 2>"$TMP/nc.err" &
    exec 9>"$TMP/nc.ctl"
    NC_SEQ=0
    # nc <コマンド...> … コマンドを送り、終わるまで待つ
    nc() {
        local i
        NC_SEQ=$((NC_SEQ + 1))
        echo "$*" >&9
        for ((i = 0; i < 200; i++)); do grep -qx "done $NC_SEQ" "$TMP/nc.out" && return 0; sleep 0.1; done
        echo "警告: natcheck.py が応答しない: $*" >&2
        return 1
    }
    # 直前のコマンドの出力
    nc_last() { awk -v a="done $((NC_SEQ - 1))" -v b="done $NC_SEQ" 'BEGIN {on = (a == "done 0")} $0 == b {exit} on {print} $0 == a {on = 1}' "$TMP/nc.out"; }
    # rx_ports <内容> … その内容のパケットが届いたソケット（送信元ポート）の一覧
    rx_ports() { awk -v t="$1" '$1 == "rx" && $5 == t {print $2}' "$TMP/nc.out" | tr '\n' ' '; }
    # inject_udp <相手の IP> <相手のポート> <外側ポート> <内容> … 相手から外側ポート宛ての UDP を mx-ngn から送り込む
    inject_udp() { nsx "$NS_NGN" python3 "$INJECT" "$BR_ADDR" "$CE_ADDR" "$1" "$CE_IPV4" "$3" "$2" "$4"; }

    # ICMP エラー（配列の通信）：表が空の状態で、待ち受けていないポートへ送る
    ie0=$(xstat wan_nat_icmp_error); ws0=$(xstat wan_nat_shared)
    nc send 29000 1 "$INET_HOST_ADDR" "$CLOSED" 3
    res=$(nc_last | grep -v '^result')
    ie=$(($(xstat wan_nat_icmp_error) - ie0)); ws=$(($(xstat wan_nat_shared) - ws0))
    if [ "$res" = "err 29000 $INET_HOST_ADDR $CLOSED 3 3" ] && [ "$ie" -ge 1 ] && [ "$ws" -eq 0 ]; then
        ok "配列の通信：相手が返した ICMP エラー（port unreachable）が端末のソケットに届く（wan_nat_icmp_error +$ie）"
    else
        ng "配列の通信の ICMP エラー" "${res:-応答なし}、wan_nat_icmp_error +$ie、wan_nat_shared +$ws"
    fi
    wait_nat_empty

    # $N ポートを埋めて（持ち主。相手は 9400 番）、別のソケットから 9401 番へ送る（使い回しの通信）
    nc send 30000 "$N" "$INET_HOST_ADDR" 9400 4
    res=$(nc_last | grep '^result')
    nc keep 30000 "$N"
    nc send 31000 1 "$INET_HOST_ADDR" 9401 3
    nc keep 31000 1
    P=$(awk '$1 == "map" && $2 == 31000 {print $5}' "$TMP/nc.out")
    O=$(awk -v p="${P:-x}" '$1 == "map" && $4 == 9400 && $5 == p {print $2}' "$TMP/nc.out")
    if [ "$res" = "result ok=$N err=0 fail=0" ] && [ -n "$P" ] && [ -n "$O" ] && [ "$(xstat nat_shared_conn_udp)" -eq 1 ]; then
        ok "前提：$N ポートが使用中で、別の通信（内側 31000 番 → 9401 番）が外側ポート $P を使い回している（持ち主は内側 $O 番 → 9400 番）"
    else
        ng "使い回しの前提" "$res、外側ポート ${P:-なし}、持ち主 ${O:-なし}、nat_shared_conn_udp=$(xstat nat_shared_conn_udp)"
    fi
    P=${P:-1}; O=${O:-30000}

    # フィルタリング
    inject_udp "$INET_HOST_ADDR" 9401 "$P" inj-a
    inject_udp "$THIRD" 40000 "$P" inj-b
    inject_udp "$INET_HOST_ADDR" 9400 "$P" inj-b2
    nc recv 0.7
    [ "$(rx_ports inj-a)" = "31000 " ] && ok "使い回しの通信の相手（9401 番）からのパケットは、その通信の端末にだけ届く" ||
        ng "使い回しの通信の相手からのパケット" "届いたソケット: $(rx_ports inj-a)"
    [ "$(rx_ports inj-b)" = "$O " ] && ok "どの通信にも一致しない相手（$THIRD）からのパケットは、持ち主にだけ届く" ||
        ng "一致しない相手からのパケット" "届いたソケット: $(rx_ports inj-b)（持ち主は $O）"
    [ "$(rx_ports inj-b2)" = "$O " ] && ok "持ち主の最初の相手（9400 番）からのパケットは、持ち主にだけ届く" ||
        ng "持ち主の最初の相手からのパケット" "届いたソケット: $(rx_ports inj-b2)（持ち主は $O）"

    # 使い回されている外側ポートの持ち主が、別の相手へ送る
    sh0=$(xstat lan_new_shared_udp)
    nc send "$O" 1 "$INET_HOST_ADDR" 9402 3
    same=$(nc_last | awk '$1 == "map" {print $5}')
    nc send "$O" 1 "$INET_HOST_ADDR" 9401 3
    other=$(nc_last | awk '$1 == "map" {print $5}')
    sh=$(($(xstat lan_new_shared_udp) - sh0))
    if [ "$same" = "$P" ] && [ "$sh" -ge 1 ]; then
        ok "持ち主が別の相手（9402 番）へ送る：通信が成立し、外側ポートは同じ（$same）"
    else
        ng "持ち主が別の相手へ送る（同じ外側ポート）" "外側ポート ${same:-応答なし}（持ち主のポートは $P）、lan_new_shared_udp +$sh"
    fi
    if [ -n "$other" ] && [ "$other" != "$P" ] && in_portset "$other" && [ "$sh" -eq 2 ]; then
        ok "持ち主が、使い回しの通信と同じ相手（9401 番）へ送る：通信が成立し、外側ポートは別（$other）"
    else
        ng "持ち主が別の相手へ送る（別の外側ポート）" "外側ポート ${other:-応答なし}（$P は 9401 番との通信で使用中）、lan_new_shared_udp +$sh"
    fi

    # ICMP エラー（使い回しの通信）：$N ポートが使用中の状態で、待ち受けていないポートへ送る
    ie0=$(xstat wan_nat_icmp_error); sh0=$(xstat lan_new_shared_udp)
    nc send 31001 1 "$INET_HOST_ADDR" "$CLOSED" 3
    res=$(nc_last | grep -v '^result')
    ie=$(($(xstat wan_nat_icmp_error) - ie0)); sh=$(($(xstat lan_new_shared_udp) - sh0))
    if [ "$res" = "err 31001 $INET_HOST_ADDR $CLOSED 3 3" ] && [ "$ie" -ge 1 ] && [ "$sh" -eq 1 ]; then
        ok "使い回しの通信：相手が返した ICMP エラーが、その通信の端末のソケットに届く（wan_nat_icmp_error +$ie）"
    else
        ng "使い回しの通信の ICMP エラー" "${res:-応答なし}、wan_nat_icmp_error +$ie、lan_new_shared_udp +$sh"
    fi

    # 持ち主がいなくなった外側ポート：持ち主の送信を止め、使い回しの通信（31000 番）だけ続ける
    nc unkeep 30000 "$N"
    for _ in $(seq 40); do
        # 通信が消えた後、持ち主がいない外側ポートが空くのは次の片付けなので、使用中のポートの数も待つ
        [ "$(xstat nat_conn_udp)" -eq 1 ] && [ "$(xstat nat_used_udp)" -eq 1 ] && break
        sleep 0.5
    done
    used=$(xstat nat_used_udp); conn=$(xstat nat_conn_udp); sconn=$(xstat nat_shared_conn_udp)
    if [ "$used" -eq 1 ] && [ "$conn" -eq 1 ] && [ "$sconn" -eq 1 ]; then
        ok "持ち主がタイムアウトで消えても、使い回しの通信は残る（nat_used_udp=$used、nat_shared_conn_udp=$sconn）"
    else
        ng "持ち主がいない外側ポート" "nat_used_udp=$used nat_conn_udp=$conn nat_shared_conn_udp=$sconn"
    fi
    expect_stat "持ち主がいない外側ポートでは、一致しない相手からのパケットは破棄" wan_drop_no_entry \
        "$BR_ADDR" "$CE_ADDR" "$THIRD" "$CE_IPV4" "$P" 40000 inj-c
    inject_udp "$INET_HOST_ADDR" 9401 "$P" inj-d
    nc recv 0.7
    if [ -z "$(rx_ports inj-c)" ] && [ "$(rx_ports inj-d)" = "31000 " ]; then
        ok "破棄したパケットは LAN に届かず、使い回しの通信の相手からのパケットは届く"
    else
        ng "持ち主がいない外側ポートのフィルタリング" "一致しない相手: $(rx_ports inj-c)、使い回しの相手: $(rx_ports inj-d)"
    fi
    nc quit
    exec 9>&-
    if wait_nat_empty && [ "$(xstat nat_conn_udp)" -eq 0 ]; then
        ok "通信が終わると、持ち主がいない外側ポートも片付く（nat_used_udp=0）"
    else
        ng "持ち主がいない外側ポートの片付け" "nat_used_udp=$(xstat nat_used_udp) nat_conn_udp=$(xstat nat_conn_udp)"
    fi

    echo "[15b] TCP・ICMP echo の通信に対する ICMP エラー、Fragmentation Needed、フィルタリング"
    wait_nat_empty || ng "NAT 表が空にならない"
    # mx-inet で、特定の TCP ポートと特定のアドレス宛ての echo request に ICMP エラー（host unreachable）を返させる
    REJ_ADDR=${INET_HOST_ADDR%.*}.12
    nsx "$NS_INET" ip addr add "$REJ_ADDR/$INET_PLEN" dev "$INET_HOST_IF"
    nsx "$NS_INET" nft -f - <<NFT
table ip mapex_verify {
    chain input {
        type filter hook input priority 0;
        tcp dport 9601 reject with icmp type host-unreachable
        icmp type echo-request ip daddr $REJ_ADDR reject with icmp type host-unreachable
    }
}
NFT
    icmp_err() { echo $(($(xstat wan_nat_icmp_error) - $1)); }
    # TCP：接続の途中（SYN の後）に ICMP エラーが返ると、connect が EHOSTUNREACH（113）で終わる
    ie0=$(xstat wan_nat_icmp_error)
    res=$(nsx "$NS_LAN" python3 -c '
import socket, sys
s = socket.socket(); s.settimeout(3)
try:
    s.connect((sys.argv[1], 9601)); print("connected")
except OSError as e:
    print("errno", e.errno)' "$INET_HOST_ADDR" 2>&1)
    [ "$res" = "errno 113" ] && [ "$(icmp_err "$ie0")" -ge 1 ] &&
        ok "TCP：相手が返した ICMP エラー（host unreachable）が端末の接続に届く（wan_nat_icmp_error +$(icmp_err "$ie0")）" ||
        ng "TCP の通信に対する ICMP エラー" "$res、wan_nat_icmp_error +$(icmp_err "$ie0")"
    # ICMP echo：相手が返すエラーと、途中のルーター（擬似BR）が返す TTL 切れ
    ie0=$(xstat wan_nat_icmp_error)
    out=$(nsx "$NS_LAN" ping -c 1 -W 2 "$REJ_ADDR" 2>&1)
    echo "$out" | grep -q "From $REJ_ADDR .*Destination Host Unreachable" && [ "$(icmp_err "$ie0")" -ge 1 ] &&
        ok "ICMP echo：相手が返した ICMP エラー（host unreachable）が端末の ping に届く" ||
        ng "ICMP echo の通信に対する ICMP エラー" "$(echo "$out" | sed -n 2p)、wan_nat_icmp_error +$(icmp_err "$ie0")"
    ie0=$(xstat wan_nat_icmp_error)
    out=$(nsx "$NS_LAN" ping -c 1 -W 2 -t 2 "$INET_HOST_ADDR" 2>&1)
    echo "$out" | grep -q "From $BR_INET_ADDR .*Time to live exceeded" && [ "$(icmp_err "$ie0")" -ge 1 ] &&
        ok "ICMP echo：途中のルーター（擬似BR）が返した TTL 切れが端末の ping に届く" ||
        ng "TTL 切れの ICMP エラー" "$(echo "$out" | sed -n 2p)、wan_nat_icmp_error +$(icmp_err "$ie0")"

    # Fragmentation Needed の往復：トンネルより先（擬似BR の inet 側）の MTU を小さくする。
    # トンネルの MTU には収まるパケットが BR で転送できず、BR が Fragmentation Needed を返す
    PMTU=1400
    nsx "$NS_BR" ip link set "$BR_INET_IF" mtu "$PMTU"
    nsx "$NS_LAN" ip route flush cache
    ie0=$(xstat wan_nat_icmp_error)
    out=$(nsx "$NS_LAN" ping -c 1 -W 2 -M do -s $((TUN_MTU - 28)) "$INET_HOST_ADDR" 2>&1)
    echo "$out" | grep -q "mtu = $PMTU" && [ "$(icmp_err "$ie0")" -ge 1 ] &&
        ok "ICMP echo：トンネルより先の Fragmentation Needed（mtu = $PMTU）が端末に届く" ||
        ng "Fragmentation Needed（ICMP echo）" "$(echo "$out" | sed -n 2p)、wan_nat_icmp_error +$(icmp_err "$ie0")"
    nsx "$NS_LAN" ip route flush cache
    # TCP：MSS は $TCP_MSS に書き換えられるので、端末は最初に $TUN_MTU バイトのパケットを送る。
    # Fragmentation Needed が届けば、端末が大きさを下げて送り直し、最後まで届く
    srv tcp 9602 python3 -c '
import socket, sys
s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind((sys.argv[1], 9602)); s.listen(1)
c, _ = s.accept(); n = 0
while True:
    d = c.recv(65536)
    if not d: break
    n += len(d)
c.sendall(str(n).encode()); c.close()' "$INET_HOST_ADDR"
    ie0=$(xstat wan_nat_icmp_error)
    res=$(nsx "$NS_LAN" python3 -c '
import socket, sys
s = socket.create_connection((sys.argv[1], 9602), timeout=5); s.settimeout(10)
s.sendall(b"x" * 300000); s.shutdown(socket.SHUT_WR); print(s.recv(64).decode())' "$INET_HOST_ADDR" 2>&1 | tail -1)
    cache=$(nsx "$NS_LAN" ip route get "$INET_HOST_ADDR" | grep -o 'mtu [0-9]*')
    [ "$res" = 300000 ] && [ "$cache" = "mtu $PMTU" ] && [ "$(icmp_err "$ie0")" -ge 1 ] &&
        ok "TCP：Fragmentation Needed が端末に届き、大きさを下げて 300000 バイトを送りきる（端末の経路の $cache）" ||
        ng "Fragmentation Needed（TCP）" "届いたバイト数: $res、端末の経路: ${cache:-mtu なし}、wan_nat_icmp_error +$(icmp_err "$ie0")"
    nsx "$NS_LAN" ip route flush cache
    # UDP（DF 付き）：1 個目は送れる。Fragmentation Needed が届くと、次の送信は EMSGSIZE（90）になる
    ie0=$(xstat wan_nat_icmp_error)
    res=$(nsx "$NS_LAN" python3 -c '
import socket, sys, time
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.setsockopt(socket.IPPROTO_IP, 10, 2)  # IP_MTU_DISCOVER = IP_PMTUDISC_DO
s.connect((sys.argv[1], 9603))
out = []
for i in range(2):
    try:
        s.send(b"x" * int(sys.argv[2])); out.append("sent")
    except OSError as e:
        out.append("errno %d mtu %d" % (e.errno, s.getsockopt(socket.IPPROTO_IP, 14)))  # IP_MTU
    time.sleep(0.5)
print(" / ".join(out))' "$INET_HOST_ADDR" $((TUN_MTU - 28)) 2>&1 | tail -1)
    [ "$res" = "sent / errno 90 mtu $PMTU" ] && [ "$(icmp_err "$ie0")" -ge 1 ] &&
        ok "UDP：Fragmentation Needed が端末のソケットに届く（2 個目の送信が EMSGSIZE、mtu $PMTU）" ||
        ng "Fragmentation Needed（UDP）" "$res、wan_nat_icmp_error +$(icmp_err "$ie0")"
    nsx "$NS_BR" ip link set "$BR_INET_IF" mtu 1500
    nsx "$NS_LAN" ip route flush cache
    nsx "$NS_INET" nft delete table ip mapex_verify
    nsx "$NS_INET" ip addr del "$REJ_ADDR/$INET_PLEN" dev "$INET_HOST_IF"

    # フィルタリング（TCP）：成立した接続の外側ポート宛てに、送っていない相手（$THIRD）から送り込む
    wait_nat_empty || ng "NAT 表が空にならない"
    inject_kind() { nsx "$NS_NGN" python3 "$INJECT" "$BR_ADDR" "$CE_ADDR" "$THIRD" "$CE_IPV4" "$2" 40000 inj "$1"; sleep 0.3; }
    srv tcp 9604 python3 "$FLOWS" server tcp "$INET_HOST_ADDR" 9604 "$TMP/f-tcp-peers.txt"
    # 接続して 7 秒そのままにし（その間に送り込む）、その後で 1 回送る
    nsx "$NS_LAN" python3 -c '
import socket, sys, time
s = socket.create_connection((sys.argv[1], 9604), timeout=5); s.recv(8)
time.sleep(7); s.settimeout(2)
try:
    s.sendall(b"ping"); print("sent")
except OSError as e:
    print("errno", e.errno)
time.sleep(1)' "$INET_HOST_ADDR" >"$TMP/f-tcp-client.txt" 2>&1 &
    ftcp_pid=$!
    for _ in $(seq 30); do [ -s "$TMP/f-tcp-peers.txt" ] && break; sleep 0.1; done
    fport=$(awk '{print $2}' "$TMP/f-tcp-peers.txt")
    cap "$NS_LAN" "$LAN_HOST_IF" 9 "$TMP/f-lan.txt" src host "$THIRD"
    n0=$(xstat wan_nat); nosyn0=$(xstat lan_pass_tcp_no_syn)
    inject_kind tcp-ack "${fport:-1}"
    [ "$(($(xstat wan_nat) - n0))" -eq 1 ] && ok "TCP：割り当て済みのポート宛ては、送っていない相手からのセグメント（ACK）も端末へ通す（wan_nat +1）" ||
        ng "TCP のフィルタリング（ACK）" "外側ポート ${fport:-なし}、wan_nat +$(($(xstat wan_nat) - n0))"
    s0=$(xstat wan_drop_tcp_syn)
    inject_kind tcp-syn "${fport:-1}"
    [ "$(($(xstat wan_drop_tcp_syn) - s0))" -eq 1 ] && ok "TCP：外から始まる SYN は、割り当て済みのポート宛てでも破棄（wan_drop_tcp_syn +1）" ||
        ng "TCP のフィルタリング（SYN）" "wan_drop_tcp_syn +$(($(xstat wan_drop_tcp_syn) - s0))"
    # 送っていない相手からの RST・FIN では、割り当ての TCP の状態を変えない。
    # 変えると、終了後のタイムアウト（この確認では 2 秒）で割り当てが消え、通信中の接続が切れる
    inject_kind tcp-rst "${fport:-1}"
    inject_kind tcp-fin "${fport:-1}"
    sleep 4
    used=$(xstat nat_used_tcp)
    wait "$ftcp_pid"
    nosyn=$(($(xstat lan_pass_tcp_no_syn) - nosyn0))
    if [ "$used" -ge 1 ] && [ "$(cat "$TMP/f-tcp-client.txt")" = sent ] && [ "$nosyn" -eq 0 ]; then
        ok "TCP：送っていない相手からの RST・FIN では割り当てが消えず、接続が続く（4 秒後も nat_used_tcp=$used）"
    else
        ng "送っていない相手からの RST・FIN" "nat_used_tcp=$used、端末: $(cat "$TMP/f-tcp-client.txt")、lan_pass_tcp_no_syn +$nosyn"
    fi
    sleep 1.2
    [ "$(grep -c "$THIRD.40000 > $LAN_HOST_ADDR" "$TMP/f-lan.txt")" -ge 1 ] && ! grep -q 'Flags \[S\]' "$TMP/f-lan.txt" &&
        ok "TCP：送り込んだ ACK は端末に届き、SYN は届いていない" ||
        ng "TCP のフィルタリング（LAN 側の取得）" "$(grep -c . "$TMP/f-lan.txt") 個: $(grep 'Flags' "$TMP/f-lan.txt" | head -3 | tr '\n' ' ')"

    # フィルタリング（ICMP echo）：ping の外側の ID 宛てに、送っていない相手から echo reply・echo request を送り込む
    wait_nat_empty || ng "NAT 表が空にならない"
    cap "$NS_INET" "$INET_HOST_IF" 5 "$TMP/f-inet-echo.txt" 'icmp[icmptype] = 8'
    cap "$NS_LAN" "$LAN_HOST_IF" 6 "$TMP/f-lan-echo.txt" icmp and src host "$THIRD"
    nsx "$NS_LAN" ping -c 4 -i 1 -W 2 "$INET_HOST_ADDR" >/dev/null 2>&1 &
    fping_pid=$!
    for _ in $(seq 30); do grep -q 'echo request, id' "$TMP/f-inet-echo.txt" && break; sleep 0.1; done
    fid=$(grep -o 'echo request, id [0-9]*' "$TMP/f-inet-echo.txt" | head -1 | awk '{print $4}')
    d0=$(xstat wan_drop_icmp)
    inject_kind echo-reply "${fid:-1}"
    inject_kind echo-request "${fid:-1}"
    dropped=$(($(xstat wan_drop_icmp) - d0))
    wait "$fping_pid"
    sleep 1.5
    if in_portset "${fid:-0}" && grep -q "$THIRD > $LAN_HOST_ADDR: ICMP echo reply" "$TMP/f-lan-echo.txt" &&
        ! grep -q 'echo request' "$TMP/f-lan-echo.txt" && [ "$dropped" -eq 1 ]; then
        ok "ICMP echo：割り当て済みの ID 宛ての echo reply は、送っていない相手からも端末へ通し、echo request は破棄（wan_drop_icmp +1）"
    else
        ng "ICMP echo のフィルタリング" "外側の ID ${fid:-なし}、wan_drop_icmp +$dropped、LAN 側: $(grep ICMP "$TMP/f-lan-echo.txt" | head -2 | tr '\n' ' ')"
    fi

    echo "[16] 複数 CPU からの同時の割り当て"
    # veth の受信キューは既定で 1 本なので、lan_ingress は同時に 1 個の CPU でしか動かない。
    # キューを増やして、送信するプロセスの CPU ごとに lan_ingress が動くようにする。
    # XDP を載せた後で増やしたキューでは XDP が動かなかった（通常経路を通った）ので、mapex を止めてから増やす
    # LAN 側が物理ポートのときは、NIC の受信キュー（RSS）のままで確認する（キューの数は変えない）
    wait_nat_empty || ng "NAT 表が空にならない"
    QUEUES=$(nproc); [ "$QUEUES" -gt 8 ] && QUEUES=8
    if [ "$LAN_PHYS" = 1 ]; then
        rxq=$(nsx "$NS_ROUTER" ethtool -l "$ROUTER_LAN_IF" | awk '/^Combined:/ {v = $2} END {print v}')
        # 相手ごとに送信元アドレスが同じなので、UDP のポートも RSS のハッシュに入れる（確認後に戻す）
        udp4_hash=$(nsx "$NS_ROUTER" ethtool -n "$ROUTER_LAN_IF" rx-flow-hash udp4 | grep -c 'L4 bytes')
        if [ "$udp4_hash" -eq 0 ]; then UDP4_CHANGED=1; nsx "$NS_ROUTER" ethtool -N "$ROUTER_LAN_IF" rx-flow-hash udp4 sdfn; fi
    else
        kill "$MAPEX_PID" 2>/dev/null
        for _ in $(seq 20); do xdp_on "$ROUTER_LAN_IF" || xdp_on "$ROUTER_WAN_IF" || break; sleep 0.3; done
        qmax=$(nsx "$NS_ROUTER" ethtool -l "$ROUTER_LAN_IF" 2>/dev/null | awk '/^RX:/ {print $2; exit}')
        [ "${qmax:-1}" -lt "$QUEUES" ] && QUEUES=${qmax:-1}
        QUEUES_CHANGED=1
        nsx "$NS_ROUTER" ethtool -L "$ROUTER_LAN_IF" rx "$QUEUES" 2>"$TMP/ethtool-l.err"
        nsx "$NS_LAN" ethtool -L "$LAN_HOST_IF" tx "$QUEUES" 2>>"$TMP/ethtool-l.err"
        mapex_start
        sleep 0.5
        rxq=$(nsx "$NS_ROUTER" ethtool -l "$ROUTER_LAN_IF" | awk '/^RX:/ {v = $2} END {print v}')
    fi
    nsx "$NS_ROUTER" conntrack -F >/dev/null 2>&1
    tun0=$(tun_pkts)
    PROCS=$QUEUES
    PER=$((N / PROCS)); TOTAL=$((PROCS * PER))
    percpu() { nsx "$NS_ROUTER" "$MAPEX_BIN" stats --per-cpu | awk -v k="$1" '$1 == k {$1 = ""; print}'; }
    # 増えた CPU の数（--per-cpu の出力 2 つを比べる）
    cpus_changed() {
        awk 'BEGIN { n = split(ARGV[1], a, " "); for (i = 1; i <= n; i++) { split(a[i], kv, "="); before[kv[1]] = kv[2] }
                     m = split(ARGV[2], b, " "); for (i = 1; i <= m; i++) { split(b[i], kv, "="); if (kv[2] > before[kv[1]] + 0) c++ }
                     print c + 0 }' "$1" "$2"
    }
    race0=$(xstat lan_drop_race); err0=$(xstat lan_drop_error); full0=$(xstat lan_drop_full_udp); retry0=$(xstat lan_race_retry)
    # veth が XDP の前で落とした数（受信側のリングが満杯のとき、送信側の tx_dropped に数えられる）
    veth_drops() { echo $(($(nsx "$NS_LAN" cat "/sys/class/net/$LAN_HOST_IF/statistics/tx_dropped") + $(nsx "$NS_NGN" cat "/sys/class/net/$NGN_CE_IF/statistics/tx_dropped"))); }
    vdrop0=$(veth_drops)
    burst_log=""
    new_cpu0=$(percpu lan_new_udp); sh_cpu0=$(percpu lan_new_shared_udp)
    srv udp 9501 python3 "$NATCHECK" server "$INET_HOST_ADDR" "$TMP/burst-server.txt" 9500 9501 9502
    ROUNDS=3
    burst_fail=""
    # mapex を起動し直した直後の最初の通信は、応答が 0.3 秒を超えて送り直しになることがあった
    # （mapex・veth の破棄のカウンターは増えていない）。数を分けるため、先に少数の通信を流しておく
    warm=$(nsx "$NS_LAN" python3 "$NATCHECK" burst "$PROCS" 4 29000 4 0 "$INET_HOST_ADDR:9500")
    burst_resent=0
    for round in $(seq "$ROUNDS"); do
        base=$((30000 + round * 3000))
        wait_nat_empty || burst_fail+=" ${round}回目:表が空にならない"
        new0=$(xstat lan_new_udp); sh0=$(xstat lan_new_shared_udp)
        # (1) 空の状態から、$TOTAL 本を同じ相手へ同時に始める（空き slot の確保が重なる）
        nsx "$NS_LAN" python3 "$NATCHECK" burst "$PROCS" "$PER" "$base" 4 6 "$INET_HOST_ADDR:9500" >"$TMP/burst1.txt" &
        b1=$!
        for _ in $(seq 60); do grep -q '^ok=' "$TMP/burst1.txt" && break; sleep 0.1; done
        r1=$(cat "$TMP/burst1.txt")
        # (2) その通信が続いているあいだに、別の相手へ $TOTAL 本を同時に始める（使い回しの割り当てが重なる）
        r2=$(nsx "$NS_LAN" python3 "$NATCHECK" burst "$PROCS" "$PER" $((base + 1000)) 4 0 "$INET_HOST_ADDR:9501")
        new=$(($(xstat lan_new_udp) - new0)); sh=$(($(xstat lan_new_shared_udp) - sh0))
        wait "$b1"
        d12=$(python3 "$NATCHECK" dups "$TMP/burst-server.txt" "$base" $((base + 2000)))
        # $TOTAL が $N より少ない分は、(2) でも空き slot を確保する
        [[ "$r1" == "ok=$TOTAL fail=0 "* ]] && [[ "$r2" == "ok=$TOTAL fail=0 "* ]] &&
            [[ "$d12" == "flows=$((TOTAL * 2)) "*" dup=0" ]] &&
            [ $((new + sh)) -eq $((TOTAL * 2)) ] && [ "$sh" -ge $((TOTAL * 2 - N)) ] && [ "$sh" -ge 1 ] ||
            burst_fail+=" ${round}回目(1)(2): $r1 / $r2 / $d12 / lan_new_udp +$new lan_new_shared_udp +$sh"
        # (3) 空の状態から、2 つの相手へ合計 $((TOTAL * 2)) 本を同時に始める（確保と使い回しが重なる）
        wait_nat_empty || burst_fail+=" ${round}回目:表が空にならない"
        r3=$(nsx "$NS_LAN" python3 "$NATCHECK" burst "$PROCS" $((PER * 2)) $((base + 2000)) 4 0 "$INET_HOST_ADDR:9500" "$INET_HOST_ADDR:9501")
        d3=$(python3 "$NATCHECK" dups "$TMP/burst-server.txt" $((base + 2000)) $((base + 3000)))
        [[ "$r3" == "ok=$((TOTAL * 2)) fail=0 "* ]] && [[ "$d3" == "flows=$((TOTAL * 2)) "*" dup=0" ]] ||
            burst_fail+=" ${round}回目(3): $r3 / $d3"
        for r in "$r1" "$r2" "$r3"; do burst_resent=$((burst_resent + ${r##*resent=})); done
        burst_log+=" [$r1 / $r2 / $r3]"
    done
    race=$(($(xstat lan_drop_race) - race0)); err=$(($(xstat lan_drop_error) - err0)); full=$(($(xstat lan_drop_full_udp) - full0))
    retry=$(($(xstat lan_race_retry) - retry0))
    new_cpu1=$(percpu lan_new_udp); sh_cpu1=$(percpu lan_new_shared_udp)
    ncpu_new=$(cpus_changed "$new_cpu0" "$new_cpu1"); ncpu_sh=$(cpus_changed "$sh_cpu0" "$sh_cpu1")
    tun_delta=$(($(tun_pkts) - tun0))
    if [ -z "$burst_fail" ] && [ "$err" -eq 0 ] && [ "$tun_delta" -eq 0 ]; then
        ok "$PROCS プロセスから同時に始めた通信がすべて成立し、同じ外側ポートを同じ相手との 2 つの通信に割り当てていない（$ROUNDS 回、1 回あたり $((TOTAL * 4)) 本、重複 0）"
    else
        ng "同時の割り当て" "$burst_fail、lan_drop_error +$err、$ROUTER_TUN_IF の送受信 +$tun_delta"
    fi
    info "$ROUTER_LAN_IF の受信キュー $rxq 本。割り当てを行った CPU の数：空き slot の確保 $ncpu_new 個、使い回し $ncpu_sh 個"
    [ "$race" -eq 0 ] && ok "割り当てが重なっても破棄していない（lan_drop_race +0。やり直した回数 lan_race_retry +$retry）" ||
        ng "割り当てが重なって破棄した" "lan_drop_race +$race、lan_race_retry +$retry"
    info "空きが無く破棄した数 lan_drop_full_udp +$full、送り直した回数 $burst_resent"
    info "計測の前に流した通信（$((PROCS * 4)) 本。集計には含めない）: $warm"
    info "各回の結果（(1) / (2) / (3)）:$burst_log"
    info "veth が XDP の前で落とした数（mx-lan と mx-ngn の送信側の tx_dropped）+$(($(veth_drops) - vdrop0))"
    info "破棄・PASS のカウンター（mapex を起動してからの合計。veth では [16] で起動し直している）: $(nsx "$NS_ROUTER" "$MAPEX_BIN" stats | grep -E '_(drop|pass)_' | awk '$2 > 0' | tr '\n' ' ')"
    info "lan_new_udp（CPU ごと）:$new_cpu1"
    info "lan_new_shared_udp（CPU ごと）:$sh_cpu1"
    [ "$ncpu_new" -ge 2 ] || info "注意：lan_ingress が 1 個の CPU でしか動いていない。同時の割り当ての確認になっていない"

    # 同じ内側の (IP, ポート) の最初のパケットが、複数の CPU で同時に処理される場合。
    # 1 つのソケットから、CPU を分けた $PROCS 個のプロセスが同時に 1 個ずつ送る（送り直しはしない）
    SK_ROUNDS=40
    # (4) 空きがある状態：すべて届き、相手が違っても外側ポートは 1 つ（EIM）
    wait_nat_empty || ng "NAT 表が空にならない"
    race0=$(xstat lan_drop_race); retry0=$(xstat lan_race_retry)
    r4=$(nsx "$NS_LAN" python3 "$NATCHECK" samekey "$PROCS" "$SK_ROUNDS" 45000 500000 "$INET_HOST_ADDR:9500" "$INET_HOST_ADDR:9501")
    c4=$(python3 "$NATCHECK" samekey-check "$TMP/burst-server.txt" 500000 "$PROCS" "$SK_ROUNDS")
    race=$(($(xstat lan_drop_race) - race0)); retry4=$(($(xstat lan_race_retry) - retry0))
    if [ "$r4" = "sent=$((PROCS * SK_ROUNDS)) replied=$((PROCS * SK_ROUNDS))" ] && [ "$race" -eq 0 ] &&
        [ "$c4" = "rounds=$SK_ROUNDS complete=$SK_ROUNDS same_port=$SK_ROUNDS missing=0" ]; then
        ok "同じ内側の (IP, ポート) から $PROCS 個の CPU で同時に送った最初のパケットが、すべて届き、外側ポートは 1 つ（$SK_ROUNDS 回、lan_drop_race +0、lan_race_retry +$retry4）"
    else
        ng "同じ内側の (IP, ポート) の同時の割り当て" "$r4 / $c4 / lan_drop_race +$race lan_race_retry +$retry4"
    fi
    # (5) 空きが無い状態（使い回しの割り当てが、同じ通信どうしで重なる）：すべて届く
    wait_nat_empty || ng "NAT 表が空にならない"
    nsx "$NS_LAN" python3 "$NATCHECK" burst "$PROCS" "$PER" 46000 4 12 "$INET_HOST_ADDR:9500" >"$TMP/burst5.txt" &
    b5=$!
    for _ in $(seq 60); do grep -q '^ok=' "$TMP/burst5.txt" && break; sleep 0.1; done
    race0=$(xstat lan_drop_race); retry0=$(xstat lan_race_retry); sh0=$(xstat lan_new_shared_udp); full0=$(xstat lan_drop_full_udp)
    r5=$(nsx "$NS_LAN" python3 "$NATCHECK" samekey "$PROCS" "$SK_ROUNDS" 48000 600000 "$INET_HOST_ADDR:9501" "$INET_HOST_ADDR:9502")
    c5=$(python3 "$NATCHECK" samekey-check "$TMP/burst-server.txt" 600000 "$PROCS" "$SK_ROUNDS")
    race=$(($(xstat lan_drop_race) - race0)); retry5=$(($(xstat lan_race_retry) - retry0)); sh5=$(($(xstat lan_new_shared_udp) - sh0))
    full5=$(($(xstat lan_drop_full_udp) - full0))
    wait "$b5"
    if [ "$r5" = "sent=$((PROCS * SK_ROUNDS)) replied=$((PROCS * SK_ROUNDS))" ] && [ "$race" -eq 0 ] && [ "$sh5" -ge 1 ] &&
        [[ "$c5" == "rounds=$SK_ROUNDS complete=$SK_ROUNDS "*" missing=0" ]]; then
        ok "空きが無い状態でも、同じ内側の (IP, ポート) から同時に送った最初のパケットがすべて届く（使い回しの割り当て +$sh5、lan_drop_race +0、lan_race_retry +$retry5）"
    else
        ng "空きが無い状態での、同じ内側の (IP, ポート) の同時の割り当て" "$r5 / $c5 / $(cat "$TMP/burst5.txt") / lan_new_shared_udp +$sh5 lan_drop_race +$race lan_race_retry +$retry5 lan_drop_full_udp +$full5"
    fi
    # (6) 使い回しの割り当てが、別々の通信どうしで重なる場合（やり直しで次の slot へ進む経路）。
    # 使い回せる slot を少数（$SH_FREE 個前後）に絞る：ほとんどの slot の持ち主を 9501 番と通信させておくと、
    # 9501 番への新しい通信が使い回せるのは、持ち主が別の相手（9500 番）と通信している slot だけになる。
    # そこへ $PROCS 個の CPU から同時に 1 本ずつ始めると、どの通信も最初の候補が重なりやすい
    wait_nat_empty || ng "NAT 表が空にならない"
    SH_FREE=16
    PER6=$(((N - SH_FREE) / PROCS)); REST6=$((N - PROCS * PER6))
    nsx "$NS_LAN" python3 "$NATCHECK" burst "$PROCS" "$PER6" 50000 4 22 "$INET_HOST_ADDR:9501" >"$TMP/burst6a.txt" &
    b6a=$!
    for _ in $(seq 60); do grep -q '^ok=' "$TMP/burst6a.txt" && break; sleep 0.1; done
    nsx "$NS_LAN" python3 "$NATCHECK" burst 1 "$REST6" 51000 4 22 "$INET_HOST_ADDR:9500" >"$TMP/burst6b.txt" &
    b6b=$!
    for _ in $(seq 60); do grep -q '^ok=' "$TMP/burst6b.txt" && break; sleep 0.1; done
    race0=$(xstat lan_drop_race); retry0=$(xstat lan_race_retry); sh0=$(xstat lan_new_shared_udp); full0=$(xstat lan_drop_full_udp)
    r6=""; ok6=0; resent6=0; dup6=0
    for cycle in 1 2 3; do
        # 1 巡で 2 回（合計 $((PROCS * 2)) 本）。使い回せる slot が空くまで、次の巡の前に待つ
        for half in 0 1; do
            r=$(nsx "$NS_LAN" python3 "$NATCHECK" burst "$PROCS" 1 $((52000 + cycle * 100 + half * 10)) 2 0 "$INET_HOST_ADDR:9501")
            r6+=" [$r]"
            [[ "$r" == "ok=$PROCS fail=0 "* ]] && ok6=$((ok6 + 1))
            resent6=$((resent6 + ${r##*resent=}))
        done
        # この巡の通信と、通信中の持ち主のあいだで、同じ外側ポートを同じ相手との 2 つの通信に割り当てていないこと
        # （巡ごとに調べる。前の巡の通信は期限切れで消えていて、同じ外側ポートが使われる）
        d=$(python3 "$NATCHECK" dups "$TMP/burst-server.txt" 50000 52000 $((52000 + cycle * 100)) $((52100 + cycle * 100)))
        [[ "$d" == *" dup=0" ]] || dup6=$((dup6 + 1))
        [ "$cycle" = 3 ] || sleep 4.5
    done
    race=$(($(xstat lan_drop_race) - race0)); retry6=$(($(xstat lan_race_retry) - retry0)); sh6=$(($(xstat lan_new_shared_udp) - sh0))
    full6=$(($(xstat lan_drop_full_udp) - full0))
    if [ "$ok6" -eq 6 ] && [ "$race" -eq 0 ] && [ "$full6" -eq 0 ] && [ "$sh6" -eq $((PROCS * 6)) ] && [ "$retry6" -ge 1 ] && [ "$dup6" -eq 0 ]; then
        ok "使い回せる slot が少ない状態で、$PROCS 個の CPU から同時に始めた別々の通信がすべて成立する（6 回、使い回しの割り当て +$sh6、やり直し lan_race_retry +$retry6、lan_drop_race +0、重複 0）"
    else
        ng "使い回しの割り当ての重なり" "成立した回 $ok6/6$r6 / $(cat "$TMP/burst6a.txt") / $(cat "$TMP/burst6b.txt") / 重複があった巡 $dup6 / lan_new_shared_udp +$sh6 lan_race_retry +$retry6 lan_drop_race +$race lan_drop_full_udp +$full6"
    fi
    info "(6) 持ち主 $((PROCS * PER6)) 個が 9501 番、$REST6 個が 9500 番と通信中。各回の結果:$r6、送り直した回数 $resent6"
    kill "$b6a" "$b6b" 2>/dev/null; wait "$b6a" "$b6b" 2>/dev/null
    # (7) 片付けと割り当てが重なる場合。通信ごとに「1 個送って応答を待つ → タイムアウト（3 秒）の前後の時間だけ休む」を
    # 繰り返すと、片付けの最中や直後に、同じ通信の次のパケットと別の通信の割り当てが重なる。
    # 応答は自分が送った番号のものだけを数える（別の通信の応答が届けば wrong に数える）
    wait_nat_empty || ng "NAT 表が空にならない"
    # 配列に余裕がある場合：片付けの途中の slot は 1 巡のあいだ空かないので、同時に使う数は配列の半分以下にする
    PER7=$((N / 2 / PROCS))
    race0=$(xstat lan_drop_race); err0=$(xstat lan_drop_error); full0=$(xstat lan_drop_full_udp); new0=$(xstat lan_new_udp)
    r7=$(nsx "$NS_LAN" python3 "$NATCHECK" churn "$PROCS" "$PER7" 54000 16 3.2 4.2 "$INET_HOST_ADDR:9500")
    race=$(($(xstat lan_drop_race) - race0)); err=$(($(xstat lan_drop_error) - err0)); full7=$(($(xstat lan_drop_full_udp) - full0)); new7=$(($(xstat lan_new_udp) - new0))
    if [[ "$r7" == *" lost=0 wrong=0" ]] && [ "$new7" -gt $((PROCS * PER7)) ] && [ "$race" -eq 0 ] && [ "$err" -eq 0 ] && [ "$full7" -eq 0 ]; then
        ok "片付けと割り当てが重なっても、応答は送った通信に届く（$((PROCS * PER7)) 本、$r7、割り当て直し lan_new_udp +$new7、破棄 0）"
    else
        ng "片付けと割り当ての重なり" "$r7 / lan_new_udp +$new7 lan_drop_race +$race lan_drop_error +$err lan_drop_full_udp +$full7"
    fi
    # 配列の数を超える場合（使い回しを含む。相手は 2 つ）：別の通信の応答が届かないこと。
    # 応答が無かった数は、表が埋まって破棄した数（lan_drop_full_udp）と一致すること
    wait_nat_empty || ng "NAT 表が空にならない"
    PER8=$(((N + N / 3) / PROCS))
    race0=$(xstat lan_drop_race); err0=$(xstat lan_drop_error); full0=$(xstat lan_drop_full_udp); sh0=$(xstat lan_new_shared_udp); retry0=$(xstat lan_race_retry)
    r8=$(nsx "$NS_LAN" python3 "$NATCHECK" churn "$PROCS" "$PER8" 56000 16 3.2 4.2 "$INET_HOST_ADDR:9500" "$INET_HOST_ADDR:9501")
    race=$(($(xstat lan_drop_race) - race0)); err=$(($(xstat lan_drop_error) - err0)); full8=$(($(xstat lan_drop_full_udp) - full0)); sh8=$(($(xstat lan_new_shared_udp) - sh0))
    lost8=${r8#*lost=}; lost8=${lost8%% *}
    if [[ "$r8" == *" wrong=0" ]] && [ "$lost8" = "$full8" ] && [ "$sh8" -ge 1 ] && [ "$race" -eq 0 ] && [ "$err" -eq 0 ]; then
        ok "配列の数を超える通信（使い回しを含む）で片付けと割り当てが重なっても、別の通信の応答は届かない（$((PROCS * PER8)) 本、$r8、使い回しの割り当て +$sh8、やり直し lan_race_retry +$(($(xstat lan_race_retry) - retry0))、lan_drop_full_udp +$full8）"
    else
        ng "片付けと割り当ての重なり（使い回しを含む）" "$r8 / lan_new_shared_udp +$sh8 lan_drop_race +$race lan_drop_error +$err lan_drop_full_udp +$full8"
    fi
    queues_restore

    # WAN の受信の振り分け（MAPEX_WAN_SPREAD=<CPU,...> を付けたときだけ。mapex run --wan-spread-cpus）
    if [ -n "${MAPEX_WAN_SPREAD:-}" ]; then
        echo "[16b] WAN の受信の振り分け（cpumap、CPU $MAPEX_WAN_SPREAD）"
        check "lan -> inet ping（振り分けた先の CPU で処理）" nsx "$NS_LAN" ping -c 3 -W 2 "$INET_HOST_ADDR"
        spread=$(xstat wan_spread); spread_pass=$(xstat wan_spread_pass)
        grep -q "WAN の受信を CPU .* へ振り分けます" "$TMP/mapex.log" && [ "$spread" -gt 0 ] && [ "$spread_pass" = 0 ] &&
            ok "受信キューの CPU が、別の CPU へ渡している（wan_spread $spread、渡せなかった数 0）" ||
            ng "振り分けていない" "wan_spread=$spread wan_spread_pass=$spread_pass $(cat "$TMP/mapex.log")"
        # デカプセル化と NAT の戻し（wan_nat・wan_nat_shared）を数えた CPU が、指定した CPU だけであること
        nat_cpus=$(nsx "$NS_ROUTER" "$MAPEX_BIN" stats --per-cpu | awk '$1 == "wan_nat" || $1 == "wan_nat_shared" { for (i = 2; i <= NF; i++) { split($i, kv, "="); if (kv[2] > 0) seen[substr(kv[1], 4)] = 1 } }
            END { for (c in seen) print c }' | sort -n | tr '\n' ',' | sed 's/,$//')
        outside=$(echo "$nat_cpus" | tr ',' '\n' | grep -vx -e "$(echo "$MAPEX_WAN_SPREAD" | sed 's/,/\\|/g')" | wc -l)
        nused=$(echo "$nat_cpus" | tr ',' '\n' | grep -c .)
        want=$(echo "$MAPEX_WAN_SPREAD" | tr ',' '\n' | grep -c .)
        [ "$outside" = 0 ] && [ "$nused" = "$want" ] && ok "戻り方向の処理は、指定した CPU だけで行われ、すべての CPU が使われている（CPU $nat_cpus）" ||
            ng "戻り方向を処理した CPU が指定と違う" "処理した CPU: $nat_cpus、指定: $MAPEX_WAN_SPREAD"
        dropq=$(xstat wan_spread_drop_queue)
        [ "$dropq" = 0 ] && ok "ここまでの確認で、渡す先の CPU のキューが満杯になっての破棄は無い（wan_spread_drop_queue 0）" ||
            ng "cpumap のキューで破棄があった" "wan_spread_drop_queue=$dropq"
        # キューの長さを 1 にして起動し直し、戻り方向に UDP を続けて流す。キューが満杯で破棄された数が
        # wan_spread_drop_queue に出て、渡した数から引いた値が、渡した先の CPU で処理した数と一致すること
        kill "$MAPEX_PID" 2>/dev/null
        for _ in $(seq 20); do xdp_on "$ROUTER_LAN_IF" || xdp_on "$ROUTER_WAN_IF" || break; sleep 0.3; done
        MAPEX_RUN_EXTRA="${MAPEX_RUN_EXTRA:-} --wan-spread-queue 1" mapex_start >/dev/null
        sleep 0.5
        srv tcp 5202 iperf3 -s -p 5202
        nsx "$NS_LAN" iperf3 -c "$INET_HOST_ADDR" -p 5202 -u -R -b 0 -l 200 -t 2 >"$TMP/iperf-spread.txt" 2>&1
        sleep 1
        nsx "$NS_ROUTER" "$MAPEX_BIN" stats >"$TMP/spread-stats.txt"
        sstat() { awk -v k="$1" '$1 == k {print $2}' "$TMP/spread-stats.txt"; }
        spread=$(sstat wan_spread); dropq=$(sstat wan_spread_drop_queue)
        done_cpu=$(awk '$1 == "wan_nat" || $1 == "wan_nat_shared" || $1 ~ /^wan_(pass|drop)_/ {s += $2} END {print s + 0}' "$TMP/spread-stats.txt")
        if [ "$dropq" -gt 0 ] && [ $((spread - dropq)) -eq "$done_cpu" ]; then
            ok "キューの長さ 1 では破棄が起き、その数が数えられている（渡した数 $spread − wan_spread_drop_queue $dropq ＝ 渡した先で処理した数 $done_cpu）"
        else
            ng "cpumap のキューでの破棄の数" "wan_spread=$spread wan_spread_drop_queue=$dropq 渡した先で処理した数=$done_cpu $(grep -c . "$TMP/iperf-spread.txt") $(tail -3 "$TMP/iperf-spread.txt" | tr '\n' ' ') $(grep 警告 "$TMP/mapex.log")"
        fi
    fi

    echo "[17] フォールバック（XDP を外すと通常経路に戻る）"
    kill "$MAPEX_PID" 2>/dev/null
    pids=$(ip netns pids "$NS_ROUTER" 2>/dev/null)
    # shellcheck disable=SC2086
    [ -n "$pids" ] && kill $pids 2>/dev/null
    for _ in $(seq 20); do xdp_on "$ROUTER_LAN_IF" || xdp_on "$ROUTER_WAN_IF" || break; sleep 0.3; done
    if xdp_on "$ROUTER_LAN_IF" || xdp_on "$ROUTER_WAN_IF"; then
        ng "XDP が外れない"
    else
        ok "mapex を止めると $ROUTER_LAN_IF と $ROUTER_WAN_IF から XDP が外れる"
    fi
    xdp_restore
    wait_links
    nsx "$NS_ROUTER" conntrack -F >/dev/null 2>&1
    rx_before=$(tun_rx)
    check "XDP なしで lan -> inet ping" nsx "$NS_LAN" ping -c 3 -W 2 "$INET_HOST_ADDR"
    rx_delta=$(($(tun_rx) - rx_before))
    [ "$rx_delta" -ge 3 ] && ok "戻り方向は ip6tnl が処理（$ROUTER_TUN_IF の受信 +$rx_delta）" || ng "戻り方向が ip6tnl を通っていない" "+$rx_delta"
fi

echo
echo "結果: PASS $pass / FAIL $fail"
# 項目数：通常経路だけは 24、--xdp は 85
if [ "$XDP" = 1 ]; then expected=85; else expected=24; fi
# WAN の受信の振り分けの確認（[16b]）は 5 項目
[ "$XDP" = 1 ] && [ -n "${MAPEX_WAN_SPREAD:-}" ] && expected=$((expected + 5))
testbed_finish "$pass" "$fail" "$expected" && KEEP_LOG=0
[ "$KEEP_LOG" = 0 ]
