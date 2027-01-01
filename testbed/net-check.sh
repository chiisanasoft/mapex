#!/usr/bin/env bash
# mapex net（通常経路とルーター自身宛ての通信の制限の設定）の確認。
#
# 前提：MAPEX_NET=1 testbed/up.sh で作った testbed（物理ポートの構成 PHYS_WAN・PHYS_LAN とも組み合わせられる）。
# 確認すること：
#   [1] net down で、net up の前の状態に戻る（アドレス・経路・ip rule・nftables・sysctl・RSS）
#   [2] 二重の net up を拒否する。net plan は何も変更しない
#   [3] 途中で失敗した場合に、そこまでの変更が元に戻る
#   [4] XDP を載せていない状態で、通常経路（残したポートだけ）で通信できる
#   [5] ルーター自身宛ての通信の制限（WAN 側・トンネル・管理用の IF・LAN 側）と、転送の制限
# 終了時は、up.sh の直後と同じ状態（net up fallback）に戻す。
set -uo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib/common.sh"
require_linux_root
testbed_begin use
net_mode || die "MAPEX_NET=1 testbed/up.sh で作った testbed で実行してください"
[ -x "$MAPEX_BIN" ] || die "mapex のバイナリがありません: $MAPEX_BIN"
eval "$(mapcalc "$CE_PREFIX" CE_)"

PASS=0; FAIL=0
ok() { PASS=$((PASS + 1)); echo "  PASS $1"; }
ng() { FAIL=$((FAIL + 1)); echo "  FAIL $1"; [ -n "${2:-}" ] && echo "$2" | sed 's/^/       /'; }
R() { nsx "$NS_ROUTER" "$@"; }
TMP=$(mktemp -d /tmp/mapex-net-check.XXXX)
PIDS=()
cleanup() {
    kill "${PIDS[@]}" 2>/dev/null
    R nft delete table ip "$CONFLICT_TABLE" 2>/dev/null
    # up.sh の直後と同じ状態に戻す
    net_down >/dev/null 2>&1
    net_up fallback >/dev/null 2>&1 || echo "警告: net up fallback に失敗しました" >&2
    rm -rf "$TMP"
    testbed_exit_guard
}
CONFLICT_TABLE=mapex_nat
trap cleanup EXIT

# router の名前空間の設定の一覧（比較用）
snapshot() {
    {
        echo "== addr"; R ip -o addr | awk '{$1 = ""; print}' | sed 's/ valid_lft.*//' | sort
        echo "== link"; R ip -o link | awk '{print $2, $3}' | sort
        echo "== route"; R ip route show table all | sort
        echo "== route6"; R ip -6 route show table all | sed 's/ expires [0-9]*sec//' | sort
        echo "== rule"; R ip rule; R ip -6 rule
        # カウンターの値は、流れている通信で変わるので比較しない
        echo "== nft"; R nft list ruleset | sed 's/packets [0-9]* bytes [0-9]*/packets N bytes N/'
        echo "== sysctl"; R sysctl net.ipv4.ip_forward net.ipv6.conf.all.forwarding
        echo "== rss"; R ethtool -n "$ROUTER_LAN_IF" rx-flow-hash udp4 2>&1
    } >"$1"
}
# tcp <ns> <宛先> <ポート> … 接続できれば成功（2 秒で打ち切る）
tcp() {
    nsx "$1" python3 -c 'import socket, sys
socket.create_connection((sys.argv[1], int(sys.argv[2])), timeout=2).close()' "$2" "$3" 2>/dev/null
}
fw_counter() { R nft list counter inet mapex_fw "$1" 2>/dev/null | awk '/packets/ {print $2}'; }
expect_ok() { local d=$1; shift; if "$@" >/dev/null 2>&1; then ok "$d"; else ng "$d"; fi; }
expect_fail() { local d=$1; shift; if "$@" >/dev/null 2>&1; then ng "$d（通ってしまった）"; else ok "$d"; fi; }

# ------------------------------------------------------------------------
echo "[1] net down で元の状態に戻る"
net_down >"$TMP/down0.log" 2>&1 || ng "最初の net down" "$(cat "$TMP/down0.log")"
# リンクローカルアドレスの重複検出が終わるまで待つ（up.sh の直後は tentative で、比較の差分になる）
for _ in $(seq 50); do R ip -6 addr | grep -q tentative || break; sleep 0.1; done
snapshot "$TMP/s0"
if grep -q "mapex_\|$ROUTER_TUN_IF\|lookup 100" "$TMP/s0"; then ng "net down の後に設定が残っている" "$(grep "mapex_\|$ROUTER_TUN_IF\|lookup 100" "$TMP/s0")"; else ok "net down の後、テーブル・トンネル・ip rule は残っていない"; fi
[ -e "$NET_STATE" ] && ng "状態ファイルが残っている" || ok "状態ファイルは消えている"
if net_up xdp >"$TMP/up1.log" 2>&1; then ok "net up（xdp）"; else ng "net up（xdp）" "$(cat "$TMP/up1.log")"; fi
snapshot "$TMP/s1"
[ "$(stat -c %a "$NET_STATE")" = 600 ] && ok "状態ファイルの権限は 600" || ng "状態ファイルの権限" "$(stat -c %a "$NET_STATE")"
R ip route show table main | grep -q '^default' && ng "main の経路表に既定の経路が追加されている" || ok "main の経路表に既定の経路を追加していない"
kernel_first=$(mapcalc_ports "$CE_PREFIX" | sort -n | tail -n 16 | head -1)
kernel_last=$(mapcalc_ports "$CE_PREFIX" | sort -n | tail -1)
snat=$(R nft list table ip mapex_nat | grep -c "snat to $CE_IPV4:$kernel_first-$kernel_last")
all_snat=$(R nft list table ip mapex_nat | grep -c "snat to")
[ "$snat" = 3 ] && [ "$all_snat" = 3 ] && ok "SNAT は残した 16 ポート（$kernel_first-$kernel_last）だけ" || ng "SNAT の範囲" "$(R nft list table ip mapex_nat | grep 'snat to')"
if is_phys "$NS_ROUTER" "$ROUTER_LAN_IF"; then
    R ethtool -n "$ROUTER_LAN_IF" rx-flow-hash udp4 | grep -q 'L4 bytes 2 & 3' && ok "LAN 側の UDP の RSS の対象にポートが入った" || ng "LAN 側の UDP の RSS"
else
    grep -q "rx-flow-hash udp4 sdfn.*確認できない" "$TMP/up1.log" && ok "veth では RSS の設定を変更しない（確認できない NIC として扱う）" || ng "RSS の手順の表示" "$(grep rx-flow-hash "$TMP/up1.log")"
fi

# ------------------------------------------------------------------------
echo "[2] 二重の net up、net plan"
if net_up xdp >"$TMP/up2.log" 2>&1; then ng "2 回目の net up が成功した"; else
    grep -q "すでに適用済み" "$TMP/up2.log" && ok "2 回目の net up は拒否される" || ng "2 回目の net up のエラー" "$(cat "$TMP/up2.log")"
fi
R "$MAPEX_BIN" net plan --config "$NET_CONFIG" >"$TMP/plan.log" 2>&1
snapshot "$TMP/s1b"
if grep -q "ip -6 tunnel add" "$TMP/plan.log" && cmp -s "$TMP/s1" "$TMP/s1b"; then ok "net plan は手順を表示し、何も変更しない"; else ng "net plan" "$(diff "$TMP/s1" "$TMP/s1b"; head -3 "$TMP/plan.log")"; fi

# ------------------------------------------------------------------------
echo "[4] XDP を載せていない状態の通信（通常経路、残したポートだけ）"
R conntrack -F >/dev/null 2>&1   # 前の確認の通信を数えない
expect_ok "lan -> inet の ping" nsx "$NS_LAN" ping -c 2 -W 2 "$INET_HOST_ADDR"
# 止める対象のプロセス ID を得るため、nsx（シェル関数）を使わずに起動する
ip netns exec "$NS_INET" python3 -m http.server 8088 --bind "$INET_HOST_ADDR" >/dev/null 2>&1 &
PIDS+=($!); sleep 0.5
expect_ok "lan -> inet の TCP" tcp "$NS_LAN" "$INET_HOST_ADDR" 8088
expect_ok "ルーター自身 -> inet の ping（専用の経路表を使う）" R ping -c 2 -W 2 "$INET_HOST_ADDR"
R conntrack -L -f ipv4 2>/dev/null >"$TMP/ct.txt"
bad=$(grep -o 'dst=192\.0\.2\.66 [^ ]* *[^ ]* *\(dport\|id\)=[0-9]*' "$TMP/ct.txt" | grep -o '[0-9]*$' | awk -v lo="$kernel_first" -v hi="$kernel_last" '$1 < lo || $1 > hi' | wc -l)
n=$(grep -c "dst=$CE_IPV4" "$TMP/ct.txt")
[ "$n" -ge 3 ] && [ "$bad" = 0 ] && ok "外側ポート（ICMP は ID）は、すべて残したポートの範囲（conntrack $n 件）" || ng "外側ポートの範囲" "$(cat "$TMP/ct.txt")"

# ------------------------------------------------------------------------
echo "[5] ルーター自身宛ての通信の制限"
for port in 22 8080 "$kernel_first"; do
    ip netns exec "$NS_ROUTER" python3 -c 'import socket, sys, time
s = socket.socket(socket.AF_INET6); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0); s.bind(("::", int(sys.argv[1]))); s.listen(16)
while True: s.accept()[0].close()' "$port" >/dev/null 2>&1 &
    PIDS+=($!)
done
sleep 0.5
# 管理用の IF：SSH と ping だけ
expect_ok "mgmt -> ルーター：ping は通る" nsx "$NS_MGMT" ping -c 1 -W 2 "$ROUTER_MGMT_ADDR"
expect_ok "mgmt -> ルーター：SSH（TCP 22）は通る" tcp "$NS_MGMT" "$ROUTER_MGMT_ADDR" 22
before=$(fw_counter mgmt_dropped)
expect_fail "mgmt -> ルーター：TCP 8080 は破棄" tcp "$NS_MGMT" "$ROUTER_MGMT_ADDR" 8080
nsx "$NS_MGMT" python3 -c 'import socket; socket.socket(socket.AF_INET, socket.SOCK_DGRAM).sendto(b"x", ("'"$ROUTER_MGMT_ADDR"'", 161))'
sleep 0.2
[ $(($(fw_counter mgmt_dropped) - before)) -ge 2 ] && ok "mgmt -> ルーター：UDP 161 も破棄（mgmt_dropped +$(($(fw_counter mgmt_dropped) - before))）" || ng "mgmt_dropped が増えない" "$(fw_counter mgmt_dropped)"
# LAN 側：制限しない
expect_ok "lan -> ルーター：ping は通る" nsx "$NS_LAN" ping -c 1 -W 2 "$ROUTER_LAN_ADDR"
expect_ok "lan -> ルーター：SSH（TCP 22）は通る" tcp "$NS_LAN" "$ROUTER_LAN_ADDR" 22
expect_ok "lan -> ルーター：TCP 8080 は通る（LAN 側は制限しない）" tcp "$NS_LAN" "$ROUTER_LAN_ADDR" 8080
# WAN 側：IPv6 で CE アドレス宛て
before=$(fw_counter wan_dropped)
expect_fail "WAN（ngn）-> CE アドレス：SSH（TCP 22）は破棄" tcp "$NS_NGN" "$CE_ADDR" 22
expect_fail "WAN（ngn）-> CE アドレス：ping は破棄" nsx "$NS_NGN" ping -6 -c 1 -W 1 "$CE_ADDR"
[ $(($(fw_counter wan_dropped) - before)) -ge 2 ] && ok "WAN 側の破棄を数えている（wan_dropped +$(($(fw_counter wan_dropped) - before))）" || ng "wan_dropped が増えない"
expect_ok "WAN 側の近隣探索と、BR とのトンネルは通る（lan -> inet の ping）" nsx "$NS_LAN" ping -c 1 -W 2 "$INET_HOST_ADDR"
# トンネル経由（IPv4）：外から、残したポート宛てに始まる通信
before=$(fw_counter tunnel_dropped)
expect_fail "inet -> 共有 IPv4 の残したポート（$kernel_first）：外から始まる TCP は破棄" tcp "$NS_INET" "$CE_IPV4" "$kernel_first"
[ $(($(fw_counter tunnel_dropped) - before)) -ge 1 ] && ok "トンネルから届いたルーター自身宛ての通信の破棄を数えている（tunnel_dropped +$(($(fw_counter tunnel_dropped) - before))）" || ng "tunnel_dropped が増えない（BR から届いていない可能性）" "$(fw_counter tunnel_dropped)"
# トンネル経由（IPv4）：外から、LAN の端末のアドレス宛てに始まる通信（BR のアドレスを送信元にした IPv4-in-IPv6 を、
# mx-ngn から直接送り込む。内側の宛先は LAN の端末）。XDP を載せていない状態では、通常経路の転送に届く
ip netns exec "$NS_LAN" python3 -c 'import socket, sys
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.bind((sys.argv[1], 9999))
while True: print(s.recvfrom(256)[0].decode(), flush=True)' "$LAN_HOST_ADDR" >"$TMP/lan-udp.txt" 2>&1 &
PIDS+=($!); sleep 0.3
before=$(fw_counter forward_tunnel_dropped)
nsx "$NS_NGN" python3 "$TESTBED_DIR/tools/inject.py" "$BR_ADDR" "$CE_ADDR" "$INET_HOST_ADDR" "$LAN_HOST_ADDR" 9999 40000 from-outside
nsx "$NS_NGN" python3 "$TESTBED_DIR/tools/inject.py" "$BR_ADDR" "$CE_ADDR" "$INET_HOST_ADDR" "$LAN_HOST_ADDR" 9999 40000 x tcp-syn
sleep 0.5
if grep -q from-outside "$TMP/lan-udp.txt"; then ng "トンネルから LAN の端末宛てに始まる通信が、端末に届いた" "$(cat "$TMP/lan-udp.txt")"
else ok "トンネルから LAN の端末宛てに始まる通信は、端末に届かない"; fi
[ $(($(fw_counter forward_tunnel_dropped) - ${before:-0})) -eq 2 ] && ok "トンネルからの新しい通信の転送の破棄を数えている（forward_tunnel_dropped +2）" ||
    ng "forward_tunnel_dropped" "前 ${before:-なし} 後 $(fw_counter forward_tunnel_dropped)"
# LAN から始まった通信の戻りは、引き続き通る（UDP の往復と、TCP）
ip netns exec "$NS_INET" python3 -c 'import socket, sys
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.bind((sys.argv[1], 7077))
while True:
    d, p = s.recvfrom(256); s.sendto(d, p)' "$INET_HOST_ADDR" >/dev/null 2>&1 &
PIDS+=($!); sleep 0.3
expect_ok "LAN から始まった UDP の戻りは通る" nsx "$NS_LAN" python3 -c 'import socket, sys
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.settimeout(2); s.sendto(b"x", (sys.argv[1], 7077)); s.recvfrom(64)' "$INET_HOST_ADDR"
expect_ok "LAN から始まった TCP は通る" tcp "$NS_LAN" "$INET_HOST_ADDR" 8088
# 転送の制限
before=$(fw_counter forward_dropped)
expect_fail "mgmt -> inet：管理用の IF からの転送は破棄" nsx "$NS_MGMT" ping -c 1 -W 1 "$INET_HOST_ADDR"
[ $(($(fw_counter forward_dropped) - before)) -ge 1 ] && ok "転送の破棄を数えている（forward_dropped +$(($(fw_counter forward_dropped) - before))）" || ng "forward_dropped が増えない"
expect_fail "lan -> mgmt の端末：LAN から管理用のネットワークへは届かない" nsx "$NS_LAN" ping -c 1 -W 1 "$MGMT_HOST_ADDR"

# ------------------------------------------------------------------------
echo "[1'] net down で元に戻る（[1] の続き）"
if net_down >"$TMP/down1.log" 2>&1; then ok "net down"; else ng "net down" "$(cat "$TMP/down1.log")"; fi
snapshot "$TMP/s2"
if cmp -s "$TMP/s0" "$TMP/s2"; then ok "net up の前と同じ状態（アドレス・経路・ip rule・nftables・sysctl・RSS）"; else ng "net up の前と違う" "$(diff "$TMP/s0" "$TMP/s2")"; fi
expect_ok "net down の後も、mgmt -> ルーターの SSH は通る" tcp "$NS_MGMT" "$ROUTER_MGMT_ADDR" 22
if net_down >"$TMP/down2.log" 2>&1 && grep -q "適用されていない" "$TMP/down2.log"; then ok "適用されていない状態の net down は何もしない"; else ng "2 回目の net down" "$(cat "$TMP/down2.log")"; fi

# ------------------------------------------------------------------------
echo "[3] 途中で失敗した場合"
# 最後の手順（NAT のテーブルの追加）を失敗させる：同じ名前のテーブルを先に作っておく
R nft add table ip "$CONFLICT_TABLE"
R nft add chain ip "$CONFLICT_TABLE" keep
snapshot "$TMP/s3"
if net_up xdp >"$TMP/up3.log" 2>&1; then ng "失敗するはずの net up が成功した"; else
    grep -q "ここまでの変更は元に戻した" "$TMP/up3.log" && ok "最後の手順で失敗し、元に戻したと表示する" || ng "失敗時の表示" "$(tail -5 "$TMP/up3.log")"
fi
snapshot "$TMP/s4"
if cmp -s "$TMP/s3" "$TMP/s4"; then ok "失敗の後、net up の前と同じ状態（先に作ってあった同名のテーブルは消していない）"; else ng "失敗の後の状態が違う" "$(diff "$TMP/s3" "$TMP/s4")"; fi
[ -e "$NET_STATE" ] && ng "失敗の後に状態ファイルが残っている" || ok "失敗の後、状態ファイルは残っていない"
expect_ok "失敗の後も、mgmt -> ルーターの SSH は通る" tcp "$NS_MGMT" "$ROUTER_MGMT_ADDR" 22
R nft delete table ip "$CONFLICT_TABLE"
# 設定ファイルの誤りは、何も変更せずにエラーになる
snapshot "$TMP/s5"
sed -i 's/^ea_bits = .*/ea_bits = 99/' "$NET_CONFIG"
if R "$MAPEX_BIN" net up --config "$NET_CONFIG" --state "$NET_STATE" >"$TMP/up4.log" 2>&1; then ng "誤った設定で net up が成功した"; else
    snapshot "$TMP/s6"
    cmp -s "$TMP/s5" "$TMP/s6" && [ ! -e "$NET_STATE" ] && ok "設定ファイルの誤りは、何も変更せずにエラー（$(head -1 "$TMP/up4.log" | cut -c1-60)…）" || ng "誤った設定で状態が変わった" "$(cat "$TMP/up4.log")"
fi
# 実行の途中で SIGTERM を受けた場合（systemd が、起動の途中の unit を止めた場合に当たる）：手順の区切りで元に戻してから終わる
net_write_config xdp
snapshot "$TMP/s7"
ip netns exec "$NS_ROUTER" "$MAPEX_BIN" net up --config "$NET_CONFIG" --state "$NET_STATE" >"$TMP/up5.log" 2>&1 &
UP_PID=$!
for _ in $(seq 100); do [ -e "$NET_STATE" ] && break; sleep 0.02; done
kill -TERM "$UP_PID"
wait "$UP_PID"; rc=$?
snapshot "$TMP/s8"
[ "$rc" != 0 ] && grep -q "中断された。.*元に戻した" "$TMP/up5.log" && ok "net up の途中で SIGTERM を受けると、途中で終わらずに、元に戻してから失敗で終わる" || ng "SIGTERM の後の表示" "rc=$rc $(tail -4 "$TMP/up5.log")"
if cmp -s "$TMP/s7" "$TMP/s8" && [ ! -e "$NET_STATE" ]; then ok "中断の後、net up の前と同じ状態（状態ファイルも残っていない）"; else ng "中断の後の状態が違う" "$(diff "$TMP/s7" "$TMP/s8"; ls "$NET_STATE" 2>&1)"; fi
if net_up xdp >"$TMP/up6.log" 2>&1; then ok "中断の後、net up をやり直せる"; net_down >/dev/null 2>&1; else ng "中断の後の net up" "$(tail -3 "$TMP/up6.log")"; fi
# 設定の IF がまだ無い場合（起動の直後に、NIC の IF が作られる前に実行された場合に当たる）：現れるのを待つ。
# 後から現れる IF は、設定に足したセグメントの IF（dummy）で作る
net_write_config xdp
printf '\n[[segments]]\nname = "late"\niface = "late0"\naddress = "192.168.77.1/30"\n' >>"$NET_CONFIG"
snapshot "$TMP/s9"
if R "$MAPEX_BIN" net up --config "$NET_CONFIG" --state "$NET_STATE" --iface-wait 2 >"$TMP/up7.log" 2>&1; then ng "IF が無いのに net up が成功した"; else
    snapshot "$TMP/s10"
    grep -q "IF late0 が 2 秒待っても現れない。何も変更していない" "$TMP/up7.log" && cmp -s "$TMP/s9" "$TMP/s10" && [ ! -e "$NET_STATE" ] &&
        ok "設定の IF が現れなければ、待った後に、何も変更せずにエラー" || ng "IF が無い場合" "$(cat "$TMP/up7.log"; diff "$TMP/s9" "$TMP/s10")"
fi
ip netns exec "$NS_ROUTER" "$MAPEX_BIN" net up --config "$NET_CONFIG" --state "$NET_STATE" --iface-wait 20 >"$TMP/up8.log" 2>&1 &
UP_PID=$!
sleep 2
[ ! -e "$NET_STATE" ] && grep -q "IF late0 が現れるのを待つ" "$TMP/up8.log" && ok "IF が無いあいだは、何も変更せずに待つ" || ng "待っていない" "$(cat "$TMP/up8.log")"
R ip link add late0 type dummy
wait "$UP_PID"; rc=$?
[ "$rc" = 0 ] && grep -q "IF が現れた" "$TMP/up8.log" && R ip -o addr show dev late0 | grep -q "192.168.77.1/30" &&
    ok "IF が後から現れると、net up を続けて成功する" || ng "IF が後から現れた場合" "rc=$rc $(tail -4 "$TMP/up8.log")"
net_down >/dev/null 2>&1
R ip link del late0
snapshot "$TMP/s11"
if cmp -s "$TMP/s9" "$TMP/s11"; then ok "net down の後、net up の前と同じ状態"; else ng "net down の後の状態が違う" "$(diff "$TMP/s9" "$TMP/s11")"; fi

echo "結果: PASS $PASS / FAIL $FAIL"
testbed_finish "$PASS" "$FAIL" 49
