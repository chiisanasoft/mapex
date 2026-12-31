#!/usr/bin/env bash
# 擬似BR（mx-br）の nftables ルールを標準出力に生成する。
#
# 本物の BR は「宛先 IPv4 + 宛先ポート → EAビット → CE の IPv6 アドレス」を
# 計算で求める。Linux の標準機能にはこの計算でカプセル化する機能が無いので、
# CE ごとの計算結果（mapcalc.py）をルールとして列挙して再現する。
#   下り: inet0 から来たパケットの宛先 IPv4 とポートを見て fwmark を付ける
#         → ip rule がその CE 向けの ip6tnl に送る
#   上り: ip6tnl から出てきたパケットの送信元 IPv4 とポートが、その CE の
#         ポートセットに入っているか検査する（範囲外は破棄して数える）
# conntrack は使わない（BR はステートレス）。
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/common.sh"

# ICMP エラーに含まれる元パケットの位置（ビット、ICMP ヘッダー先頭から）
#   8 バイト(ICMP) + 9 = 内側 IPv4 のプロトコル番号
#   8 + 20 = 内側 L4 の先頭（送信元ポート）。ICMP echo の ID はその 4 バイト後
INNER_PROTO="@th,136,8"
INNER_SPORT="@th,224,16"
INNER_ICMP_ID="@th,256,16"
ICMP_ERRORS="destination-unreachable, time-exceeded, parameter-problem"

down_rules=""
up_chains=""
jumps=""
i=0
for pfx in $CE_PREFIX $BR_EXTRA_CE_PREFIXES; do
    eval "$(mapcalc "$pfx" X_)"
    tun="ce$i"
    mark=$(printf '%#x' $((0x10000 | X_EA)))
    own() { echo "$1 >= $X_MIN_PORT $1 & $X_PORT_MASK == $X_PORT_MATCH"; }

    down_rules+="
        # $tun: $X_IPV4 psid=$X_PSID -> $X_ADDR
        ip daddr $X_IPV4 meta l4proto { tcp, udp } $(own "th dport") meta mark set $mark return
        ip daddr $X_IPV4 icmp type { echo-request, echo-reply } $(own "icmp id") meta mark set $mark return
        ip daddr $X_IPV4 icmp type { $ICMP_ERRORS } $INNER_PROTO { 6, 17 } $(own "$INNER_SPORT") meta mark set $mark return
        ip daddr $X_IPV4 icmp type { $ICMP_ERRORS } $INNER_PROTO 1 $(own "$INNER_ICMP_ID") meta mark set $mark return"

    up_chains+="
    chain up_$tun {
        ip saddr != $X_IPV4 counter name bad_src drop
        meta l4proto { tcp, udp } $(own "th sport") return
        icmp type { echo-request, echo-reply } $(own "icmp id") return
        icmp type { $ICMP_ERRORS } return
        counter name bad_src drop
    }"
    jumps+="
        iifname \"$tun\" jump up_$tun"
    i=$((i + 1))
done

cat <<EOF
table ip mapex_br {
    counter no_ce { }
    counter bad_src { }

    chain prerouting {
        type filter hook prerouting priority mangle; policy accept;
        iifname "$BR_INET_IF" ip daddr $RULE_V4 jump down$jumps
    }

    # BR 自身が返す ICMP エラー（TTL 切れ、inet 側の MTU を超えたときの Fragmentation Needed）も、
    # 同じ計算で CE へ送る。route の種類のチェーンなので、fwmark を付けると経路を選び直す
    chain output {
        type route hook output priority mangle; policy accept;
        ip daddr $RULE_V4 icmp type { $ICMP_ERRORS } jump down
    }

    chain down {$down_rules
        # どの CE のポートセットにも入らない宛先
        counter name no_ce drop
    }
$up_chains
}
EOF
