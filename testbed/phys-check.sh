#!/usr/bin/env bash
# 物理ポートを使う構成（up.sh の PHYS_WAN または PHYS_LAN）で、NIC と XDP の関係を調べて表示する。
# verify.sh のような合否の判定ではなく、観測した結果をそのまま出力する（実機の NIC ごとに結果が変わるため）。
#
#   [A] NIC の設定（ドライバ、キューの数、オフロード）
#   [B] XDP を載せるとき・外すときにリンクが落ちるか、その時間
#   [C] XDP_REDIRECT の送り先に XDP プログラムが必要か
#         veth へ送る場合：相手の veth の dummy を止めて確認する
#         物理ポートへ送る場合：物理ポートの XDP プログラムを外して確認し、dummy を載せて確認する
#   [D] XDP を載せた後でキューの数を変えた場合に XDP が動くか。受信が何個の CPU に分かれるか
#   [E] LRO を有効にした状態で XDP が載るか
#
# 変更した設定（キューの数、RSS のハッシュの対象、LRO、nftables、veth のオフロード）は終了時に元へ戻す。
# 物理ポートの XDP プログラムを外すのに bpftool を使う。mapex のバイナリは MAPEX_BIN。
set -uo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib/common.sh"
require_linux_root
for ns in $ALL_NS; do ns_exists "$ns" || die "名前空間 $ns がありません。先に testbed/up.sh を実行してください"; done
testbed_begin use
[ -n "$PHYS_WAN" ] && [ -n "$PHYS_LAN" ] && die "PHYS_WAN と PHYS_LAN の両方を指定した構成には対応していません"
if [ -n "$PHYS_WAN" ]; then
    SIDE=wan; P=$ROUTER_WAN_IF; PPEER_NS=$NS_NGN; PPEER=$NGN_CE_IF
    V=$ROUTER_LAN_IF; VPEER_NS=$NS_LAN; VPEER=$LAN_HOST_IF
    P_PROG=wan_ingress; P_STAT=wan_nat
elif [ -n "$PHYS_LAN" ]; then
    SIDE=lan; P=$ROUTER_LAN_IF; PPEER_NS=$NS_LAN; PPEER=$LAN_HOST_IF
    V=$ROUTER_WAN_IF; VPEER_NS=$NS_NGN; VPEER=$NGN_CE_IF
    P_PROG=lan_ingress; P_STAT=lan_nat
else
    die "物理ポートを使う構成ではありません（up.sh に PHYS_WAN か PHYS_LAN を指定する）"
fi
command -v bpftool >/dev/null || die "bpftool がありません"
[ -x "$MAPEX_BIN" ] || die "mapex のバイナリがありません: $MAPEX_BIN"
eval "$(mapcalc "$CE_PREFIX" CE_)"
TMP=$(mktemp -d /tmp/mapex-phys-check.XXXX)
NATCHECK="$TESTBED_DIR/tools/natcheck.py"
INJECT="$TESTBED_DIR/tools/inject.py"

MAPEX_PID=""; DUMMY_V_PID=""; DUMMY_P_PID=""; MON_PID=""
ORIG_COMBINED=$(nsx "$NS_ROUTER" ethtool -l "$P" | awk '/^Combined:/ {v = $2} END {print v}')
ORIG_UDP4=$(nsx "$NS_ROUTER" ethtool -n "$P" rx-flow-hash udp4 | grep -c 'L4 bytes')
ORIG_LRO=$(nsx "$NS_ROUTER" ethtool -k "$P" | awk '/^large-receive-offload:/ {print $2}')
nsx "$NS_ROUTER" ethtool -k "$P" >"$TMP/ethk.before"

stop() { [ -n "$1" ] && kill "$1" 2>/dev/null; }
xdp_on() { nsx "$NS_ROUTER" ip link show "$1" | grep -q 'prog/xdp'; }
mapex_stop() {
    stop "$MAPEX_PID"; MAPEX_PID=""
    local i
    for ((i = 0; i < 30; i++)); do xdp_on "$ROUTER_LAN_IF" || xdp_on "$ROUTER_WAN_IF" || break; sleep 0.2; done
}
cleanup() {
    stop "$MON_PID"; stop "$DUMMY_P_PID"; stop "$DUMMY_V_PID"; mapex_stop
    local ns pids
    for ns in $ALL_NS; do
        pids=$(ip netns pids "$ns" 2>/dev/null)
        # shellcheck disable=SC2086
        [ -n "$pids" ] && kill $pids 2>/dev/null
    done
    nsx "$NS_ROUTER" ethtool -K "$P" lro "$ORIG_LRO" >/dev/null 2>&1
    [ "$(nsx "$NS_ROUTER" ethtool -l "$P" | awk '/^Combined:/ {v = $2} END {print v}')" = "$ORIG_COMBINED" ] ||
        nsx "$NS_ROUTER" ethtool -L "$P" combined "$ORIG_COMBINED" >/dev/null 2>&1
    [ "$ORIG_UDP4" -eq 0 ] && nsx "$NS_ROUTER" ethtool -N "$P" rx-flow-hash udp4 sd >/dev/null 2>&1
    nsx "$NS_ROUTER" nft delete table ip mapex_ce 2>/dev/null
    "$TESTBED_DIR/lib/gen-ce-nft.sh" | nsx "$NS_ROUTER" nft -f -
    is_phys "$NS_LAN" "$LAN_HOST_IF" || nsx "$NS_LAN" ethtool -K "$LAN_HOST_IF" tx on >/dev/null 2>&1
    nsx "$NS_INET" ethtool -K "$INET_HOST_IF" tx on >/dev/null 2>&1
    nsx "$NS_ROUTER" conntrack -F >/dev/null 2>&1
    wait_carrier "$NS_ROUTER" "$P" 30
    nsx "$NS_ROUTER" ethtool -k "$P" >"$TMP/ethk.after"
    if diff -q "$TMP/ethk.before" "$TMP/ethk.after" >/dev/null &&
        [ "$(nsx "$NS_ROUTER" ethtool -l "$P" | awk '/^Combined:/ {v = $2} END {print v}')" = "$ORIG_COMBINED" ] &&
        [ "$(nsx "$NS_ROUTER" ethtool -n "$P" rx-flow-hash udp4 | grep -c 'L4 bytes')" = "$ORIG_UDP4" ]; then
        echo "終了：$P の設定（オフロード、キューの数、RSS のハッシュの対象）は開始前と同じ"
    else
        echo "終了：$P の設定が開始前と違う"; diff "$TMP/ethk.before" "$TMP/ethk.after"
    fi
    rm -rf "$TMP"
}
trap cleanup EXIT

xstat() { nsx "$NS_ROUTER" "$MAPEX_BIN" stats 2>/dev/null | awk -v k="$1" '$1 == k {print $2}'; }
percpu() { nsx "$NS_ROUTER" "$MAPEX_BIN" stats --per-cpu | awk -v k="$1" '$1 == k {$1 = ""; print}'; }
tun_pkts() {
    echo $(($(nsx "$NS_ROUTER" cat "/sys/class/net/$ROUTER_TUN_IF/statistics/rx_packets") +
            $(nsx "$NS_ROUTER" cat "/sys/class/net/$ROUTER_TUN_IF/statistics/tx_packets")))
}
peer_rx() { nsx "$PPEER_NS" ethtool -S "$PPEER" | awk '$1 == "rx_packets:" {print $2}'; }
# リンクが上がり、近隣探索が済むまで待つ
settle() {
    sleep 0.5
    wait_carrier "$NS_ROUTER" "$P" 30 || echo "  警告: $P のリンクが上がらない"
    local i
    for ((i = 0; i < 20; i++)); do
        nsx "$NS_ROUTER" ping -6 -c 1 -W 1 "$BR_ADDR" >/dev/null 2>&1 &&
            nsx "$NS_LAN" ping -c 1 -W 1 "$ROUTER_LAN_ADDR" >/dev/null 2>&1 && return 0
    done
    echo "  警告: 到達性が戻らない"
}
# carrier の変化を記録する（20 ミリ秒ごとに読む）
mon_start() {
    # （バックグラウンドで起動するものは、止められるように nsx ではなく ip netns exec を直接使う）
    ip netns exec "$NS_ROUTER" bash -c 'last=""; while :; do c=$(cat /sys/class/net/'"$P"'/carrier 2>/dev/null); if [ "$c" != "$last" ]; then echo "$(date +%s.%N) ${c:-x}"; last=$c; fi; sleep 0.02; done' >"$1" &
    MON_PID=$!
    sleep 0.3
}
# mon_report <記録> <基準の時刻> … リンクが落ちていた区間を表示する
mon_report() {
    stop "$MON_PID"; MON_PID=""
    awk -v t0="$2" 'NR == 1 {next}
        $2 != "1" && down == "" {down = $1}
        $2 == "1" && down != "" {printf "  リンクが落ちた：%.2f 秒後から %.2f 秒間\n", down - t0, $1 - down; n++; down = ""}
        END {if (down != "") printf "  リンクが落ちたまま（%.2f 秒後から）\n", down - t0; else if (!n) print "  リンクは落ちなかった"}' "$1"
}
# mapex_start … 起動して XDP が載るまで待つ。載らなければ 1 を返す
mapex_start() {
    ip netns exec "$NS_ROUTER" "$MAPEX_BIN" run --lan-iface "$ROUTER_LAN_IF" --wan-iface "$ROUTER_WAN_IF" \
        --rule-ipv6 "$RULE_V6" --rule-ipv4 "$RULE_V4" --ea-bits "$EA_LEN" --psid-offset "$PSID_OFFSET" \
        --br-address "$BR_ADDR" --ce-address-format "$CE_ADDR_FORMAT" --prefix "$CE_PREFIX" \
        --local-prefix "$LAN_NET" --mss "$TCP_MSS" --tunnel-mtu "$TUN_MTU" "$@" >"$TMP/mapex.log" 2>&1 &
    MAPEX_PID=$!
    local i
    for ((i = 0; i < 100; i++)); do
        xdp_on "$ROUTER_LAN_IF" && xdp_on "$ROUTER_WAN_IF" && return 0
        kill -0 "$MAPEX_PID" 2>/dev/null || { MAPEX_PID=""; return 1; }
        sleep 0.1
    done
    return 1
}
# WAN 側の MAC アドレスを学習させる（XDP で処理されるまで ping を繰り返す）
learn() {
    local i before
    for ((i = 0; i < 8; i++)); do
        before=$(xstat lan_nat)
        nsx "$NS_LAN" ping -c 1 -W 2 "$INET_HOST_ADDR" >/dev/null 2>&1
        [ "$(xstat lan_nat)" -gt "${before:-0}" ] && return 0
    done
    echo "  警告: XDP で処理されない: $(nsx "$NS_ROUTER" "$MAPEX_BIN" stats | awk '$2 > 0' | tr '\n' ' ')"
}
# probe <名前> … ping 5 回の結果と、XDP・通常経路で処理した数を表示する
probe() {
    local l0 w0 t0 got
    l0=$(xstat lan_nat); w0=$(xstat wan_nat); t0=$(tun_pkts)
    got=$(nsx "$NS_LAN" ping -c 5 -i 0.2 -W 1 "$INET_HOST_ADDR" 2>/dev/null | sed -n 's/.* \([0-9]*\) received.*/\1/p')
    echo "  $1：ping 5 回中 ${got:-0} 回成功（lan_nat +$(($(xstat lan_nat) - l0))、wan_nat +$(($(xstat wan_nat) - w0))、$ROUTER_TUN_IF の送受信 +$(($(tun_pkts) - t0))）"
}
dummy_v_start() {
    ip netns exec "$VPEER_NS" "$MAPEX_BIN" dummy --iface "$VPEER" >"$TMP/dummy-v.log" 2>&1 &
    DUMMY_V_PID=$!
    local i
    for ((i = 0; i < 30; i++)); do nsx "$VPEER_NS" ip link show "$VPEER" | grep -q 'prog/xdp' && break; sleep 0.1; done
}

echo "構成：router の ${SIDE^^} 側が物理ポート（$P ↔ $PPEER）、反対側は veth（$V ↔ $VPEER）"
echo "[A] NIC の設定"
echo "  $P：$(nsx "$NS_ROUTER" ethtool -i "$P" | sed -n 's/^driver: //p')、$(nsx "$NS_ROUTER" ethtool "$P" | sed -n 's/^\s*Speed: //p')、キュー（combined）$ORIG_COMBINED 本、CPU $(nproc) 個"
echo "  オフロード：$(nsx "$NS_ROUTER" ethtool -k "$P" | grep -E '^(rx-checksumming|tx-checksumming|scatter-gather|tcp-segmentation-offload|generic-segmentation-offload|generic-receive-offload|large-receive-offload|rx-vlan-offload|tx-vlan-offload|receive-hashing):' | sed 's/ \[.*//' | tr '\n' ' ')"
echo "  RSS のハッシュの対象（UDP/IPv4）：$([ "$ORIG_UDP4" -eq 0 ] && echo 'アドレスだけ' || echo 'アドレスとポート')"

# 通常経路の SNAT は残した 1 ブロックだけ。veth の端末はチェックサムのオフロードを切る（verify.sh --xdp と同じ）
nsx "$NS_ROUTER" nft delete table ip mapex_ce
CE_KERNEL_BLOCKS=1 "$TESTBED_DIR/lib/gen-ce-nft.sh" | nsx "$NS_ROUTER" nft -f -
is_phys "$NS_LAN" "$LAN_HOST_IF" || nsx "$NS_LAN" ethtool -K "$LAN_HOST_IF" tx off >/dev/null
nsx "$NS_INET" ethtool -K "$INET_HOST_IF" tx off >/dev/null
nsx "$NS_ROUTER" conntrack -F >/dev/null 2>&1

# 確認する項目（既定は全部。MAPEX_PHYS_SECTIONS="D" のように絞れる）
SECTIONS=${MAPEX_PHYS_SECTIONS:-B C D E}
want() { case " $SECTIONS " in *" $1 "*) return 0 ;; esac; return 1; }
dummy_v_start
ip netns exec "$NS_INET" python3 "$NATCHECK" server "$INET_HOST_ADDR" "$TMP/server.txt" 9400 9401 >/dev/null 2>&1 &
sleep 0.5

if want B; then
echo "[B] XDP を載せるとき・外すときのリンク"
mon_start "$TMP/mon-attach.txt"
t0=$(date +%s.%N)
mapex_start || die "mapex を起動できません: $(cat "$TMP/mapex.log")"
echo "  $P に $P_PROG が載った：$(nsx "$NS_ROUTER" ip -o link show "$P" | grep -o ' xdp[a-z]* ' | tr -d ' ')（xdp = ネイティブ、xdpgeneric = 汎用）、起動から $(awk -v a="$t0" -v b="$(date +%s.%N)" 'BEGIN {printf "%.2f", b - a}') 秒"
sleep 12
echo "  載せるとき"
mon_report "$TMP/mon-attach.txt" "$t0"
settle; learn
probe "載せた後"
mon_start "$TMP/mon-detach.txt"
t0=$(date +%s.%N)
mapex_stop
sleep 12
echo "  外すとき"
mon_report "$TMP/mon-detach.txt" "$t0"
settle
fi

if want C; then
echo "[C] XDP_REDIRECT の送り先に XDP プログラムが必要か"
mapex_start || die "mapex を起動できません: $(cat "$TMP/mapex.log")"
settle; learn
probe "物理ポートに $P_PROG、veth の相手（$VPEER）に dummy あり"
echo "  (1) veth（$V）へ送る場合：相手（$VPEER）の dummy を止める"
stop "$DUMMY_V_PID"; DUMMY_V_PID=""
for ((i = 0; i < 30; i++)); do nsx "$VPEER_NS" ip link show "$VPEER" | grep -q 'prog/xdp' || break; sleep 0.1; done
probe "dummy なし（$VPEER の XDP：$(nsx "$VPEER_NS" ip link show "$VPEER" | grep -q 'prog/xdp' && echo あり || echo なし)）"
dummy_v_start
probe "dummy を戻した後"

echo "  (2) 物理ポート（$P）へ送る場合：$P の $P_PROG を外す"
# 物理ポートへ REDIRECT するパケットを 100 個流し、相手のポート（$PPEER）の受信数で届いたかを確認する
EXT=""
if [ "$SIDE" = lan ]; then
    # 戻り方向（wan_ingress → 物理ポート）。先に通信を 1 本作り、その外側ポート宛てに mx-ngn から送り込む
    EXT=$(echo "send 35000 1 $INET_HOST_ADDR 9400 3" | nsx "$NS_LAN" python3 "$NATCHECK" client | awk '$1 == "map" {print $5}')
    [ -n "$EXT" ] || echo "  警告: 確認用の通信を作れない"
fi
redirect_probe() {
    local r0 s0 i key
    [ "$SIDE" = wan ] && key=lan_nat || key=wan_nat
    r0=$(peer_rx); s0=$(xstat "$key")
    if [ "$SIDE" = wan ]; then
        nsx "$NS_LAN" python3 "$TESTBED_DIR/tools/flows.py" client udp "$INET_HOST_ADDR" 9777 100 0.5 36000 >/dev/null
    else
        for ((i = 0; i < 100; i++)); do
            nsx "$NS_NGN" python3 "$INJECT" "$BR_ADDR" "$CE_ADDR" "$INET_HOST_ADDR" "$CE_IPV4" "${EXT:-1}" 9400 probe
        done
    fi
    sleep 0.5
    echo "  $1：XDP が $P へ REDIRECT した数（$key）+$(($(xstat "$key") - s0))、相手のポート $PPEER の受信 +$(($(peer_rx) - r0))"
}
redirect_probe "$P に $P_PROG あり"
link_id=$(bpftool -j link show | python3 -c '
import json, subprocess, sys
want = sys.argv[1]
for l in json.load(sys.stdin):
    if l.get("type") != "xdp":
        continue
    p = json.loads(subprocess.run(["bpftool", "-j", "prog", "show", "id", str(l["prog_id"])], capture_output=True, text=True).stdout or "{}")
    if p.get("name") == want:
        print(l["id"])
        break
' "$P_PROG")
if [ -n "$link_id" ] && bpftool link detach id "$link_id" && ! xdp_on "$P"; then
    sleep 12; settle
    redirect_probe "$P に XDP プログラムなし"
    ip netns exec "$NS_ROUTER" "$MAPEX_BIN" dummy --iface "$P" >"$TMP/dummy-p.log" 2>&1 &
    DUMMY_P_PID=$!
    for ((i = 0; i < 50; i++)); do xdp_on "$P" && break; sleep 0.1; done
    sleep 12; settle
    redirect_probe "$P に dummy あり"
    stop "$DUMMY_P_PID"; DUMMY_P_PID=""
    for ((i = 0; i < 50; i++)); do xdp_on "$P" || break; sleep 0.1; done
else
    echo "  $P の $P_PROG を外せなかった（確認していない）"
fi
mapex_stop
sleep 12; settle
fi

if want D; then
echo "[D] XDP を載せた後でキューの数を変えた場合"
# 確認ごとに NAT 表を空にするため、UDP のタイムアウトを短くして起動する
mapex_start --udp-timeout 3 --icmp-timeout 3 --gc-interval-ms 500 || die "mapex を起動できません: $(cat "$TMP/mapex.log")"
sleep 12; settle; learn
[ "$ORIG_UDP4" -eq 0 ] && nsx "$NS_ROUTER" ethtool -N "$P" rx-flow-hash udp4 sdfn
# burst_probe <名前> … 6 プロセス × 30 本の UDP を同時に始め、XDP だけで処理されたかと、受信した CPU の数を表示する
BURST_BASE=40000
burst_probe() {
    local t0 c0 res c1 n i
    for ((i = 0; i < 40; i++)); do [ "$(xstat nat_conn_udp)" = 0 ] && break; sleep 0.5; done
    nsx "$NS_ROUTER" conntrack -F >/dev/null 2>&1
    t0=$(tun_pkts); c0=$(percpu "$P_STAT")
    res=$(nsx "$NS_LAN" python3 "$NATCHECK" burst 6 30 "$BURST_BASE" 3 0 "$INET_HOST_ADDR:9400" "$INET_HOST_ADDR:9401")
    BURST_BASE=$((BURST_BASE + 500))
    c1=$(percpu "$P_STAT")
    n=$(awk 'BEGIN { n = split(ARGV[1], a, " "); for (i = 1; i <= n; i++) { split(a[i], kv, "="); before[kv[1]] = kv[2] }
                     m = split(ARGV[2], b, " "); for (i = 1; i <= m; i++) { split(b[i], kv, "="); if (kv[2] > before[kv[1]] + 0) c++ }
                     print c + 0 }' "$c0" "$c1")
    echo "  $1：UDP 180 本 $res、$ROUTER_TUN_IF の送受信 +$(($(tun_pkts) - t0))、conntrack $(nsx "$NS_ROUTER" conntrack -C) 件、$P_PROG が動いた CPU $n 個"
    [ "${MAPEX_PHYS_DEBUG:-0}" = 1 ] && echo "    stats: $(nsx "$NS_ROUTER" "$MAPEX_BIN" stats | awk '$2 > 0' | tr '\n' ' ') / $P_STAT（CPU ごと）:$c1"
    return 0
}
burst_probe "キュー $ORIG_COMBINED 本（載せたときのまま）"
for q in 2 "$ORIG_COMBINED"; do
    mon_start "$TMP/mon-q.txt"
    t0=$(date +%s.%N)
    out=$(nsx "$NS_ROUTER" ethtool -L "$P" combined "$q" 2>&1); rc=$?
    echo "  ethtool -L $P combined $q：$([ $rc = 0 ] && echo 成功 || echo "失敗（$out）")、XDP は$(xdp_on "$P" && echo '載ったまま' || echo '外れた')"
    sleep 12
    mon_report "$TMP/mon-q.txt" "$t0"
    settle
    burst_probe "キュー $(nsx "$NS_ROUTER" ethtool -l "$P" | awk '/^Combined:/ {v = $2} END {print v}') 本に変えた後"
done
[ "$ORIG_UDP4" -eq 0 ] && nsx "$NS_ROUTER" ethtool -N "$P" rx-flow-hash udp4 sd
mapex_stop
sleep 12; settle
fi

if want E; then
echo "[E] LRO を有効にした状態で XDP が載るか（LRO の現在の設定：$ORIG_LRO）"
out=$(nsx "$NS_ROUTER" ethtool -K "$P" lro on 2>&1); rc=$?
lro=$(nsx "$NS_ROUTER" ethtool -k "$P" | awk '/^large-receive-offload:/ {print $2}')
echo "  ethtool -K $P lro on：$([ $rc = 0 ] && echo 成功 || echo "失敗（$out）")、設定は $lro"
if [ "$lro" = on ]; then
    sleep 8; settle
    if mapex_start; then
        echo "  LRO が on のままで XDP が載った（$(nsx "$NS_ROUTER" ethtool -k "$P" | awk '/^large-receive-offload:/ {print "載せた後の LRO は " $2}')）"
        sleep 12; settle; learn
        probe "LRO on"
        mapex_stop
    else
        echo "  LRO が on のままでは XDP が載らなかった：$(tail -3 "$TMP/mapex.log" | tr '\n' ' ')"
    fi
    nsx "$NS_ROUTER" ethtool -K "$P" lro "$ORIG_LRO"
    sleep 8; settle
fi
fi
