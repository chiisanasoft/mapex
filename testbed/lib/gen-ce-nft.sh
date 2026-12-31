#!/usr/bin/env bash
# CE（mx-router）の nftables ルールを標準出力に生成する。
#
# 送信元を「共有 IPv4 + 自分のポートセット」に SNAT する。ポートセットは
# 16 ポート × 15 か所に分かれているので、新しい接続ごとに numgen で 15 か所を
# 順番に選び、240 ポートすべてを使う（OpenWrt の標準設定は最初の 1 か所だけ）。
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/common.sh"
eval "$(mapcalc "$CE_PREFIX" CE_)"

# shellcheck disable=SC2206
ranges=($CE_PORT_RANGES)
# CE_KERNEL_BLOCKS=<数> を指定すると、末尾のその個数の範囲だけを使う。
# mapex（XDP）が残りのポートを NAT 表で使うとき、同じポートを二重に割り当てないようにする。
if [ -n "${CE_KERNEL_BLOCKS:-}" ]; then
    [ "$CE_KERNEL_BLOCKS" -ge 1 ] && [ "$CE_KERNEL_BLOCKS" -le "${#ranges[@]}" ] \
        || die "CE_KERNEL_BLOCKS は 1〜${#ranges[@]} で指定する"
    ranges=("${ranges[@]: -$CE_KERNEL_BLOCKS}")
fi
n=${#ranges[@]}

vmap=""
for ((i = 0; i < n; i++)); do
    vmap+="${vmap:+, }$i : jump ps$i"
done

cat <<EOF
table ip mapex_ce {
    counter not_natted { }

    chain postrouting {
        type nat hook postrouting priority srcnat; policy accept;
        oifname "$ROUTER_TUN_IF" meta l4proto { tcp, udp, icmp } numgen inc mod $n vmap { $vmap }
    }
EOF

for ((i = 0; i < n; i++)); do
    cat <<EOF
    chain ps$i {
        meta l4proto tcp snat to $CE_IPV4:${ranges[i]}
        meta l4proto udp snat to $CE_IPV4:${ranges[i]}
        meta l4proto icmp snat to $CE_IPV4:${ranges[i]}
    }
EOF
done

cat <<EOF
    chain forward {
        type filter hook forward priority mangle; policy accept;
        # トンネルの MTU は $TUN_MTU。SYN の MSS を $TCP_MSS 以下にする
        oifname "$ROUTER_TUN_IF" tcp flags syn tcp option maxseg size > $TCP_MSS tcp option maxseg size set $TCP_MSS
        iifname "$ROUTER_TUN_IF" tcp flags syn tcp option maxseg size > $TCP_MSS tcp option maxseg size set $TCP_MSS
        # NAT できないプロトコルは BR に送らない
        oifname "$ROUTER_TUN_IF" meta l4proto != { tcp, udp, icmp } drop
    }

    chain leak_guard {
        # SNAT されなかったパケット（LAN のアドレスのまま）を BR に送らない
        type filter hook postrouting priority srcnat + 10; policy accept;
        oifname "$ROUTER_TUN_IF" ip saddr != $CE_IPV4 counter name not_natted drop
    }
}
EOF
