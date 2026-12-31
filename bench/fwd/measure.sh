#!/usr/bin/env bash
# 実機 1 台での転送の計測（1 回分）。X540 の 2 ポートを直結し、片方から送って、もう片方で受けて XDP で転送する。
#
# 前提：bench/fwd/up.sh で作った構成（mx-router に 2 ポート）。bench/fwd/build.sh でビルドした mapex。
#
#   sudo bench/fwd/measure.sh [名前=値 ...]
#     dir=lan|wan        方向。lan：LAN → WAN（lan_ingress）、wan：WAN → LAN（wan_ingress）。既定 lan
#     fwd=3              転送に使う CPU（カンマ区切り）。受信するポートの受信キューを、この数にして 1 個ずつ割り当てる
#     gen=0,1            送信ツールの CPU（カンマ区切り。1 個につき 1 スレッド）
#     spread=            wan のときだけ：cpumap で振り分ける先の CPU（mapex run --wan-spread-cpus）。既定は振り分けなし
#     flows=224          通信の数。XDP の配列の数（224）以内は配列の通信、超える分は使い回しの通信になる
#     set=all|array|shared   計測のあいだに送る通信。all：全部、array：配列の通信だけ、shared：使い回しの通信だけ
#     size=              フレームの長さ（FCS を除く）。lan は 60 以上（既定 60）、wan は外側の長さで 82 以上（既定 100）。
#                        lan の 60 が「64 バイトのパケット」（FCS 4 バイトを含めて 64）。wan の 100 は、その
#                        パケットを IPv6 で包んだ長さ（内側の IPv4 のパケットは 46 バイトで、lan の 60 と同じ）
#     secs=10            計測の秒数
#     rate=0             送信ツールの 1 スレッドあたりの上限（パケット/秒）。0 は上限なし
#     out=<ファイル>     結果を 1 行（タブ区切り）で追記するファイル。無ければ見出しの行も書く
#     label=<文字列>     結果の行に付ける名前
#     governor=<名前>    計測のあいだだけ、全 CPU の周波数の設定（scaling_governor）をこの値にする（例：performance）。
#                        終了時に元の値へ戻す。指定しなければ変更しない
#     perf=<CPU>         計測のあいだ、その CPU を perf で記録し、時間のかかっている関数の上位を表示する
#                        （perf の負荷がかかるので、この回の数字は結果のファイルに書かない）
#
# 送る側のポート（lan では WAN 用、wan では LAN 用）から送ったフレームを、もう片方のポートが受けて転送し、
# 送る側のポートへ REDIRECT して送信する。送り返されたフレームは、宛先 MAC アドレスがどのポートのものでもない
# 値なので、受けた側の NIC が捨てる（CPU を使わない）。
# 1 本のケーブルを、送信ツールのフレームと転送後のフレームが共有する。60 バイトのフレームでは、転送の数は
# どちらの方向も約 601 万パケット/秒が上限になる（回線の速さから計算した値。README を参照）。
set -uo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
. "$HERE/../../testbed/lib/common.sh"
require_linux_root
testbed_begin use

DIR=lan; FWD=3; GEN=0,1; SPREAD=""; FLOWS=224; SET=all; SIZE=""; SECS=10; RATE=0; OUT=""; LABEL=""; PERF=""; GOV=""
for arg in "$@"; do
    case "$arg" in
    dir=*) DIR=${arg#*=} ;; fwd=*) FWD=${arg#*=} ;; gen=*) GEN=${arg#*=} ;; spread=*) SPREAD=${arg#*=} ;;
    flows=*) FLOWS=${arg#*=} ;; set=*) SET=${arg#*=} ;; size=*) SIZE=${arg#*=} ;; secs=*) SECS=${arg#*=} ;;
    rate=*) RATE=${arg#*=} ;; out=*) OUT=${arg#*=} ;; label=*) LABEL=${arg#*=} ;; governor=*) GOV=${arg#*=} ;; perf=*) PERF=${arg#*=}; OUT_SKIP=1 ;;
    *) die "引数が分からない: $arg" ;;
    esac
done
[ "$DIR" = lan ] || [ "$DIR" = wan ] || die "dir は lan か wan"
[ -n "$SIZE" ] || SIZE=$([ "$DIR" = lan ] && echo 60 || echo 100)
[ -n "$PHYS_WAN" ] && ns_exists "$NS_ROUTER" || die "bench/fwd/up.sh で構成を作ってから実行してください"
A=${PHYS_WAN%%:*}   # WAN 用のポート
B=${PHYS_WAN##*:}   # LAN 用のポート
BENCH_BIN=${MAPEX_BENCH_BIN:-$HERE/../../target/bench/release/mapex}
"$BENCH_BIN" wanload --help 2>/dev/null | grep -q -- --offset || die "計測用の mapex がありません（bench/fwd/build.sh を実行する）: $BENCH_BIN"
X() { nsx "$NS_ROUTER" "$@"; }
eval "$(mapcalc "$CE_PREFIX" CE_)"
# 送る側（T）と受ける側（R）
if [ "$DIR" = lan ]; then T=$A; R=$B; else T=$B; R=$A; fi
MAC_A=$(X cat "/sys/class/net/$A/address"); MAC_B=$(X cat "/sys/class/net/$B/address")
# どのポートのものでもない MAC アドレス：WAN 側の次の宛先（BR 側）と、LAN の端末
MAC_BR=02:00:00:00:00:99
MAC_HOST=02:00:00:00:00:01
HOST_IP=${LAN_HOST_ADDR}
REMOTE_IP=${INET_HOST_ADDR}
NCPU=$(nproc)
IFS=, read -r -a FWD_CPUS <<<"$FWD"
NQ=${#FWD_CPUS[@]}
TMP=$(mktemp -d /tmp/mapex-bench.XXXX)
MAPEX_PID=""

irqs_of() { grep -E " $1-TxRx-[0-9]+\$" /proc/interrupts | awk '{sub(":", "", $1); print $1, $NF}'; }
# set_irqs <IF> <CPU の一覧（キューの順）> … キュー i の割り込みを、一覧の i 番目（足りなければ巡回）の CPU に割り当てる
set_irqs() {
    local ifc=$1; shift
    local -a cpus=("$@")
    local irq name q
    while read -r irq name; do
        q=${name##*-}
        echo "${cpus[q % ${#cpus[@]}]}" >"/proc/irq/$irq/smp_affinity_list" 2>/dev/null
    done < <(irqs_of "$ifc")
}
GOV_SAVE=""
gov_now() { cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2>/dev/null || echo -; }
restore() {
    # 周波数の設定を元へ戻す（CPU ごとに、変更の前の値）
    if [ -n "$GOV_SAVE" ]; then
        while read -r f v; do echo "$v" >"$f" 2>/dev/null; done <"$GOV_SAVE"
    fi
    [ -n "$MAPEX_PID" ] && kill "$MAPEX_PID" 2>/dev/null && wait "$MAPEX_PID" 2>/dev/null
    # NIC に残る設定を戻す：受信キューの数、RSS のハッシュの対象、割り込みの割り当て
    local ifc irq name
    for ifc in "$A" "$B"; do
        X ethtool -L "$ifc" combined "$NCPU" >/dev/null 2>&1
        X ethtool -N "$ifc" rx-flow-hash udp4 sd >/dev/null 2>&1
        while read -r irq name; do echo "0-$((NCPU - 1))" >"/proc/irq/$irq/smp_affinity_list" 2>/dev/null; done < <(irqs_of "$ifc")
    done
    wait_carrier "$NS_ROUTER" "$A" 30; wait_carrier "$NS_ROUTER" "$B" 30
    [ "${KEEP_TMP:-0}" = 1 ] || rm -rf "$TMP"
}
trap restore EXIT
xstat() { X "$BENCH_BIN" stats 2>/dev/null | awk -v k="$1" '$1 == k {print $2}'; }
nic() { X ethtool -S "$1" | awk -v k="$2:" '$1 == k {print $2}'; }

# ---- CPU の周波数の設定（指定したときだけ。変更の前の値を控えてから変える） ----
if [ -n "$GOV" ]; then
    grep -qw "$GOV" /sys/devices/system/cpu/cpu0/cpufreq/scaling_available_governors 2>/dev/null ||
        die "governor=$GOV は使えません（使える値：$(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_available_governors 2>/dev/null)）"
    for f in /sys/devices/system/cpu/cpu[0-9]*/cpufreq/scaling_governor; do echo "$f $(cat "$f")"; done >"$TMP/gov.save"
    GOV_SAVE=$TMP/gov.save
    for f in /sys/devices/system/cpu/cpu[0-9]*/cpufreq/scaling_governor; do echo "$GOV" >"$f" || die "governor を変更できません: $f"; done
fi

# ---- 受信キューと割り込み（mapex を起動する前に。キューの数を変えるとリンクが落ちる） ----
X ethtool -L "$R" combined "$NQ" >/dev/null || die "$R の受信キューの数を $NQ にできません"
X ethtool -L "$T" combined "$NCPU" >/dev/null 2>&1
# UDP のポートも RSS のハッシュの対象にする（通信が受信キューに分かれるように）
X ethtool -N "$R" rx-flow-hash udp4 sdfn >/dev/null || die "$R の RSS の設定を変えられません"
wait_carrier "$NS_ROUTER" "$A" 30 && wait_carrier "$NS_ROUTER" "$B" 30 || die "リンクが上がりません"

# ---- mapex ----
# タイムアウトは長くして、計測のあいだに通信が消えないようにする
SPREAD_ARGS=()
[ -n "$SPREAD" ] && SPREAD_ARGS=(--wan-spread-cpus "$SPREAD")
ip netns exec "$NS_ROUTER" "$BENCH_BIN" run --lan-iface "$B" --wan-iface "$A" \
    --rule-ipv6 "$RULE_V6" --rule-ipv4 "$RULE_V4" --ea-bits "$EA_LEN" --psid-offset "$PSID_OFFSET" \
    --br-address "$BR_ADDR" --ce-address-format "$CE_ADDR_FORMAT" --prefix "$CE_PREFIX" \
    --local-prefix "$LAN_NET" --udp-timeout 3600 "${SPREAD_ARGS[@]}" >"$TMP/mapex.log" 2>&1 &
MAPEX_PID=$!
xdp_on() { X ip -o link show "$1" | grep -q ' xdp'; }
for _ in $(seq 60); do xdp_on "$A" && xdp_on "$B" && break; sleep 0.5; done
xdp_on "$A" && xdp_on "$B" || die "mapex を起動できません: $(cat "$TMP/mapex.log")"
sleep 1
wait_carrier "$NS_ROUTER" "$A" 40 && wait_carrier "$NS_ROUTER" "$B" 40 || die "XDP を載せた後、リンクが上がりません"
sleep 1
# 割り込み：受ける側はキュー i → 転送の CPU の i 番目。送る側はキュー i → CPU i
# （XDP の送信は CPU ごとの送信キューを使う。送信の後始末が、送った CPU 自身で行われるようにする）
set_irqs "$R" "${FWD_CPUS[@]}"
# shellcheck disable=SC2046
set_irqs "$T" $(seq 0 $((NCPU - 1)))

# ---- WAN 側の MAC アドレスの学習：BR からのパケット（通常経路のポート宛て）を 1 個、WAN 用のポートへ送る ----
SLOTS=$(xstat nat_slots)
mapcalc_ports "$CE_PREFIX" | sort -n >"$TMP/ports.all"
KPORT=$(tail -n 1 "$TMP/ports.all")
seed=$(python3 "$HERE/frame.py" wan "$MAC_A" "$MAC_BR" "$BR_ADDR" "$CE_ADDR" "$REMOTE_IP" "$CE_IPV4" 82)
# 内側の UDP の宛先ポート（位置 76）を、通常経路に残したポートにする
seed=${seed:0:152}$(printf '%04x' "$KPORT")${seed:156}
k0=$(xstat wan_pass_kernel_port)
for _ in 1 2 3 4 5; do
    X python3 "$HERE/frame.py" send "$B" "$seed"; sleep 0.3
    [ "$(xstat wan_pass_kernel_port)" -gt "$k0" ] && break
done
[ "$(xstat wan_pass_kernel_port)" -gt "$k0" ] || die "WAN 側の MAC アドレスを学習させられません（BR からのパケットが届かない）"

# ---- 通信の一覧（送信ツールに渡す値は「送信元ポート × 65536 + 宛先ポート」） ----
# 行き方向：端末の送信元ポートは 20000 から。配列の数までは相手のポート 9000、超える分は相手のポート 9001
# （使い回しは、相手が違う通信にだけ割り当てられる）
[ "$FLOWS" -ge 1 ] && [ "$FLOWS" -le 4096 ] || die "flows は 1〜4096"
for ((i = 0; i < FLOWS; i++)); do
    if [ "$i" -lt "$SLOTS" ]; then echo $(((20000 + i) * 65536 + 9000)); else echo $(((20000 + i) * 65536 + 9001)); fi
done >"$TMP/lan.all"
head -n "$SLOTS" "$TMP/lan.all" >"$TMP/lan.array"
tail -n +$((SLOTS + 1)) "$TMP/lan.all" >"$TMP/lan.shared"
LAN_FRAME=$(python3 "$HERE/frame.py" lan "$MAC_B" "$MAC_HOST" "$HOST_IP" "$REMOTE_IP" "$([ "$DIR" = lan ] && echo "$SIZE" || echo 60)")
gen_lan() { X "$BENCH_BIN" wanload --iface "$A" --frame-hex "$LAN_FRAME" --ports "$1" --offset 34 --seconds "$2" --cpus "$3" --rate "$4"; }

# ---- 通信を作る：行き方向に短時間送る（配列の通信を先に、使い回しの通信を後に） ----
gen_lan "$TMP/lan.array" 1 "${GEN%%,*}" 20000 >/dev/null 2>&1 || die "送信ツールが動きません"
[ -s "$TMP/lan.shared" ] && gen_lan "$TMP/lan.shared" 1 "${GEN%%,*}" 20000 >/dev/null 2>&1
sleep 0.5
used=$(xstat nat_used_udp); sconn=$(xstat nat_shared_conn_udp)
want_array=$((FLOWS < SLOTS ? FLOWS : SLOTS)); want_shared=$((FLOWS > SLOTS ? FLOWS - SLOTS : 0))
[ "$used" = "$want_array" ] && [ "$sconn" = "$want_shared" ] ||
    die "通信を作れません（配列 $used / $want_array、使い回し $sconn / $want_shared）: $(X "$BENCH_BIN" stats | awk '$2 > 0' | tr '\n' ' ')"
[ "$SET" = shared ] && [ "$want_shared" -eq 0 ] && die "set=shared には、flows を $SLOTS より大きくする"

if [ "$DIR" = lan ]; then
    case "$SET" in all) LIST=$TMP/lan.all ;; array) LIST=$TMP/lan.array ;; shared) LIST=$TMP/lan.shared ;; *) die "set は all・array・shared" ;; esac
    run_gen() { gen_lan "$LIST" "$SECS" "$GEN" "$RATE"; }
    KEYS="lan_nat lan_nat_shared"
else
    # 戻り方向：配列の通信は、外側ポート宛て（相手のポートは 9000）。使い回しの通信は、2 段目の表
    # （NAT_REV2）から「相手のポート・slot」を読み、slot から外側ポートを計算する
    # 配列の通信の slot は、行き方向の表（NAT_FWD。値が slot）から読む
    X bpftool -j map dump name NAT_FWD >"$TMP/fwd.json" 2>/dev/null || die "bpftool で NAT_FWD を読めません"
    python3 - "$TMP/fwd.json" "$TMP/ports.all" >"$TMP/wan.array" <<'PY'
import json, sys
ports = [int(x) for x in open(sys.argv[2]).read().split()]
for e in json.load(open(sys.argv[1])):
    v = [int(x, 16) for x in e["value"]]
    print(9000 * 65536 + ports[v[0] | v[1] << 8])
PY
    [ "$(wc -l <"$TMP/wan.array")" = "$want_array" ] || die "配列の通信の一覧を作れません"
    : >"$TMP/wan.shared"
    if [ "$want_shared" -gt 0 ]; then
        X bpftool -j map dump name NAT_REV2 >"$TMP/rev2.json" 2>/dev/null || die "bpftool で NAT_REV2 を読めません"
        python3 - "$TMP/rev2.json" "$TMP/ports.all" >"$TMP/wan.shared" <<'PY'
import json, sys
ports = [int(x) for x in open(sys.argv[2]).read().split()]
for e in json.load(open(sys.argv[1])):
    k = [int(x, 16) for x in e["key"]]
    rport, slot = k[4] | k[5] << 8, k[6] | k[7] << 8
    print(rport * 65536 + ports[slot])
PY
        [ "$(wc -l <"$TMP/wan.shared")" = "$want_shared" ] || die "使い回しの通信の一覧を作れません（$(wc -l <"$TMP/wan.shared") / $want_shared）"
    fi
    cat "$TMP/wan.array" "$TMP/wan.shared" >"$TMP/wan.all"
    case "$SET" in all) LIST=$TMP/wan.all ;; array) LIST=$TMP/wan.array ;; shared) LIST=$TMP/wan.shared ;; *) die "set は all・array・shared" ;; esac
    WAN_FRAME=$(python3 "$HERE/frame.py" wan "$MAC_A" "$MAC_BR" "$BR_ADDR" "$CE_ADDR" "$REMOTE_IP" "$CE_IPV4" "$SIZE")
    run_gen() { X "$BENCH_BIN" wanload --iface "$B" --frame-hex "$WAN_FRAME" --ports "$LIST" --offset 74 --seconds "$SECS" --cpus "$GEN" --rate "$RATE"; }
    KEYS="wan_nat wan_nat_shared"
fi
[ -s "$LIST" ] || die "送る通信がありません（flows=$FLOWS set=$SET）"

# ---- 計測 ----
snap() {
    grep '^cpu[0-9]' /proc/stat >"$TMP/stat.$1"
    X "$BENCH_BIN" stats >"$TMP/mapex.$1" 2>/dev/null
    X "$BENCH_BIN" stats --per-cpu >"$TMP/percpu.$1" 2>/dev/null
    X ethtool -S "$T" >"$TMP/t.$1"; X ethtool -S "$R" >"$TMP/r.$1"
    date +%s.%N >"$TMP/time.$1"
}
# 送信ツールを 1 秒動かしてから計測を始める（始まりの立ち上がりを除く）
run_gen >"$TMP/gen.txt" 2>&1 &
GEN_PID=$!
sleep 1.5
snap 0
if [ -n "$PERF" ]; then
    perf record -q -C "$PERF" -o "$TMP/perf.data" -- sleep $((SECS - 3)) >/dev/null 2>&1
else
    sleep $((SECS - 3))
fi
snap 1
wait "$GEN_PID" || die "送信ツールが失敗しました: $(cat "$TMP/gen.txt")"

python3 - "$TMP" "$KEYS" "$FWD" "$GEN" "${SPREAD:--}" <<'PY' >"$TMP/result.txt"
import sys
tmp, keys, fwd, gen, spread = sys.argv[1], sys.argv[2].split(), sys.argv[3], sys.argv[4], sys.argv[5]
def table(name):
    d = {}
    for line in open(f"{tmp}/{name}"):
        a = line.replace(":", " ").split()
        if len(a) >= 2 and a[-1].lstrip("-").isdigit():
            d[a[0]] = int(a[-1])
    return d
dt = float(open(f"{tmp}/time.1").read()) - float(open(f"{tmp}/time.0").read())
m0, m1 = table("mapex.0"), table("mapex.1")
t0, t1, r0, r1 = table("t.0"), table("t.1"), table("r.0"), table("r.1")
def rate(a, b, k): return (b.get(k, 0) - a.get(k, 0)) / dt
fwd_pps = sum(rate(m0, m1, k) for k in keys)
busy = {}
for l0, l1 in zip(open(f"{tmp}/stat.0"), open(f"{tmp}/stat.1")):
    a, b = l0.split(), l1.split()
    tot = sum(int(x) for x in b[1:9]) - sum(int(x) for x in a[1:9])
    idle = int(b[4]) + int(b[5]) - int(a[4]) - int(a[5])
    busy[a[0][3:]] = 100 * (1 - idle / tot) if tot else 0
def cpus(s): return [c for c in s.split(",") if c and c != "-"]
fwd_busy = [busy[c] for c in cpus(fwd)]
spread_busy = [busy[c] for c in cpus(spread)]
drops = {k: m1[k] - m0.get(k, 0) for k in m1 if ("drop" in k or "pass" in k or "retry" in k) and m1[k] != m0.get(k, 0)}
nic_r = {k: r1[k] - r0.get(k, 0) for k in ("rx_missed_errors", "rx_no_dma_resources", "rx_no_buffer_count", "alloc_rx_page_failed") if r1.get(k, 0) != r0.get(k, 0)}
out = {
    "secs": f"{dt:.2f}",
    "fwd_pps": f"{fwd_pps:.0f}",
    "rx_pps": f"{rate(r0, r1, 'rx_packets'):.0f}",
    "rx_missed_pps": f"{rate(r0, r1, 'rx_missed_errors'):.0f}",
    "tx_pps": f"{rate(t0, t1, 'tx_packets'):.0f}",
    "tx_nic_pps": f"{rate(t0, t1, 'tx_pkts_nic'):.0f}",
    "rx_nic_pps": f"{rate(r0, r1, 'rx_pkts_nic'):.0f}",
    "fwd_tx_pps": f"{rate(t0, t1, 'tx_pkts_nic') - rate(r0, r1, 'rx_pkts_nic') - rate(r0, r1, 'rx_missed_errors'):.0f}",
    "fwd_busy": ",".join(f"{b:.0f}" for b in fwd_busy),
    "spread_busy": ",".join(f"{b:.0f}" for b in spread_busy) or "-",
    "gen_busy": ",".join(f"{busy[c]:.0f}" for c in cpus(gen)),
    "all_busy": ",".join(f"{busy[c]:.0f}" for c in sorted(busy, key=int)),
    "mapex_other": " ".join(f"{k}+{v}" for k, v in sorted(drops.items())) or "-",
    "nic_rx_other": " ".join(f"{k}+{v}" for k, v in sorted(nic_r.items())) or "-",
}
print("\t".join(out.keys())); print("\t".join(out.values()))
PY
GEN_PPS=$(sed -n 's/.* pps=\([0-9]*\).*/\1/p' "$TMP/gen.txt")
# IOMMU：off（無し）、passthrough（有効だが、カーネルのドライバーの DMA では変換しない）、on
IOMMU=off
if [ "$(ls /sys/class/iommu 2>/dev/null | wc -l)" -gt 0 ]; then
    IOMMU=on
    grep -qE '(^| )(iommu\.passthrough=1|iommu=pt)( |$)' /proc/cmdline && IOMMU=passthrough
fi
HEAD="label\tdir\tflows\tset\tsize\tfwd_cpus\tspread_cpus\tgen_cpus\trate\tgen_pps\t$(sed -n 1p "$TMP/result.txt")\tkernel\tiommu\tgovernor\tcommit"
LINE="${LABEL:--}\t$DIR\t$FLOWS\t$SET\t$SIZE\t$FWD\t${SPREAD:--}\t$GEN\t$RATE\t${GEN_PPS:--}\t$(sed -n 2p "$TMP/result.txt")\t$(uname -r)\t$IOMMU\t$(gov_now)\t$(git -C "$HERE" rev-parse --short HEAD 2>/dev/null || echo -)"
if [ -n "$OUT" ] && [ -z "${OUT_SKIP:-}" ]; then
    [ -s "$OUT" ] || printf '%b\n' "$HEAD" >"$OUT"
    printf '%b\n' "$LINE" >>"$OUT"
fi
printf '%b\n%b\n' "$HEAD" "$LINE" | python3 -c '
import sys
h, v = [l.rstrip("\n").split("\t") for l in sys.stdin]
for a, b in zip(h, v): print(f"{a:16} {b}")'
echo "転送した CPU（CPU ごとの数、計測のあいだ）:"
python3 - "$TMP" "$KEYS" <<'PY'
import sys
tmp, keys = sys.argv[1], sys.argv[2].split()
def table(name):
    d = {}
    for line in open(f"{tmp}/{name}"):
        a = line.split()
        d[a[0]] = {kv.split("=")[0]: int(kv.split("=")[1]) for kv in a[1:]}
    return d
a, b = table("percpu.0"), table("percpu.1")
for k in keys:
    diff = {c: v - a.get(k, {}).get(c, 0) for c, v in b.get(k, {}).items()}
    print(f"  {k}", " ".join(f"{c}={v}" for c, v in sorted(diff.items()) if v))
PY
if [ -n "$PERF" ]; then
    echo "CPU $PERF で時間のかかっている関数（perf）:"
    perf report -i "$TMP/perf.data" --stdio --no-children 2>/dev/null | grep -v '^#' | grep -v '^$' >"$TMP/perf.txt"
    head -25 "$TMP/perf.txt" | cut -c1-100
    # 内訳：関数の名前で分ける（XDP プログラム、ixgbe、IOMMU、アイドル、そのほか）
    echo "内訳（関数の名前で分けた割合）:"
    awk '{p = $1; sub("%", "", p); sym = $NF
        if (sym ~ /^bpf_prog_/) k = "mapex の XDP プログラム"
        else if (sym ~ /^ixgbe_/) k = "ixgbe（ドライバー）"
        else if (sym ~ /iommu|iova|dma_pte|domain_|^xas_|^xa_|clflush|^fq_/) k = "IOMMU"
        else if (sym ~ /idle|mwait|^poll_/) k = "アイドル"
        else k = "そのほか（カーネル）"
        t[k] += p} END {for (k in t) printf "  %5.1f%%  %s\n", t[k], k}' "$TMP/perf.txt" | sort -rn
fi
