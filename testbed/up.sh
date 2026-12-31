#!/usr/bin/env bash
# mapex testbed を作成する。
#
#   [mx-lan] --veth-- [mx-router] --veth-- [mx-ngn] --veth-- [mx-br] --veth-- [mx-inet]
#   192.168.1.10       CE (ip6tnl+nft)      IPv6のみ          擬似BR            203.0.113.10
#
# 作成するのは名前空間 5 つと、その中の veth・ip6tnl・nftables・経路だけ。
# veth は最初から名前空間の中に作るので、実行元（ホスト／コンテナ）の
# ネットワーク設定には何も追加しない。削除は down.sh。
#
# veth の一部を物理ポートに置き換えるときは、環境変数で指定する（lib/common.sh を参照）。
#   PHYS_WAN=<router 側の IF>:<ngn 側の IF> testbed/up.sh       router の WAN 側を物理ポートにする
#   PHYS_LAN=<router 側の IF>:<lan-host 側の IF> testbed/up.sh  router の LAN 側を物理ポートにする
# 指定した物理ポートは名前空間に移して使う。down.sh（または名前空間の削除）でホストに戻る。
# ホストで UP になっている IF と、アドレスが付いている IF は移さない（使用中の IF を誤って指定した場合の保護）。
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib/common.sh"
require_linux_root

testbed_begin create
# MAPEX_NET=1：router の通常経路を mapex net up に設定させる（lib/common.sh を参照）
NET=${MAPEX_NET:-0}
rm -f "$NET_CONFIG" "$NET_STATE"
if [ "$NET" = 1 ]; then
    [ -x "$MAPEX_BIN" ] || die "mapex のバイナリがありません: $MAPEX_BIN（cargo build --release を実行する）"
fi

# 作成者を記録する（これ以降、別の利用者のスクリプトはこの testbed を操作しない）
testbed_mark_owner

# 物理ポートの指定を確認する
PHYS_WAN=$ENV_PHYS_WAN; PHYS_LAN=$ENV_PHYS_LAN
phys_ifs=""
for pair in "$PHYS_WAN" "$PHYS_LAN"; do
    [ -n "$pair" ] || continue
    [[ "$pair" == ?*:?* ]] || die "物理ポートは <router 側の IF>:<相手側の IF> の形で指定してください: $pair"
    phys_ifs+=" ${pair%%:*} ${pair##*:}"
done
for ifc in $phys_ifs; do
    [ "$(echo "$phys_ifs" | tr ' ' '\n' | grep -cx "$ifc")" = 1 ] || die "同じ IF を 2 回指定しています: $ifc"
    [ -e "/sys/class/net/$ifc/device" ] || die "物理ポートがありません: $ifc"
    [ $(($(cat "/sys/class/net/$ifc/flags") & 1)) = 0 ] || die "$ifc はホストで UP になっています。使用中の IF は移しません"
    [ -z "$(ip -o addr show dev "$ifc")" ] || die "$ifc にはアドレスが付いています。使用中の IF は移しません"
done
if [ -n "$phys_ifs" ]; then
    printf 'PHYS_WAN=%s\nPHYS_LAN=%s\n' "$PHYS_WAN" "$PHYS_LAN" >"$PHYS_STATE"
    phys_apply
    echo "物理ポート:${PHYS_WAN:+ WAN 側 $PHYS_WAN}${PHYS_LAN:+ LAN 側 $PHYS_LAN}"
else
    rm -f "$PHYS_STATE"
fi

eval "$(mapcalc "$CE_PREFIX" CE_)"
echo "CE: prefix=$CE_PREFIX ipv4=$CE_IPV4 psid=$CE_PSID addr=$CE_ADDR ports=$CE_PORT_COUNT ($CE_ADDR_FORMAT)"

# 途中で失敗したら作りかけを残さない
cleanup_on_error() { echo "up.sh: 失敗したため削除します" >&2; "$TESTBED_DIR/down.sh" >/dev/null 2>&1 || true; }
trap cleanup_on_error ERR
# die は exit で終わるので、ERR とは別に EXIT でも削除する（成功したら最後に外す）
trap '[ $? = 0 ] || cleanup_on_error' EXIT

# ---- 名前空間 ----------------------------------------------------------
for ns in $ALL_NS; do
    ip netns add "$ns"
    # RA は受け取らない（アドレスと経路はすべて静的に設定する）
    nsx "$ns" sysctl -qw net.ipv6.conf.all.accept_ra=0 net.ipv6.conf.default.accept_ra=0
    nsx "$ns" ip link set lo up
done

# ---- veth（両端とも名前空間の中に直接作る） ----------------------------
# 物理ポートを指定したリンクは、veth を作らずに物理ポートを名前空間へ移す
if [ -n "$PHYS_LAN" ]; then
    ip link set "$LAN_HOST_IF" netns "$NS_LAN"
    ip link set "$ROUTER_LAN_IF" netns "$NS_ROUTER"
else
    ip link add "$LAN_HOST_IF" netns "$NS_LAN"    type veth peer name "$ROUTER_LAN_IF" netns "$NS_ROUTER"
fi
if [ -n "$PHYS_WAN" ]; then
    ip link set "$ROUTER_WAN_IF" netns "$NS_ROUTER"
    ip link set "$NGN_CE_IF" netns "$NS_NGN"
else
    ip link add "$ROUTER_WAN_IF" netns "$NS_ROUTER" type veth peer name "$NGN_CE_IF"   netns "$NS_NGN"
fi
ip link add "$NGN_BR_IF" netns "$NS_NGN"      type veth peer name "$BR_NGN_IF"     netns "$NS_BR"
ip link add "$BR_INET_IF" netns "$NS_BR"      type veth peer name "$INET_HOST_IF"  netns "$NS_INET"

up() { nsx "$1" ip link set "$2" mtu "$LINK_MTU" up; }
up "$NS_LAN" "$LAN_HOST_IF";   up "$NS_ROUTER" "$ROUTER_LAN_IF"
up "$NS_ROUTER" "$ROUTER_WAN_IF"; up "$NS_NGN" "$NGN_CE_IF"
up "$NS_NGN" "$NGN_BR_IF";     up "$NS_BR" "$BR_NGN_IF"
up "$NS_BR" "$BR_INET_IF";     up "$NS_INET" "$INET_HOST_IF"
if [ -n "$PHYS_LAN" ]; then wait_carrier "$NS_ROUTER" "$ROUTER_LAN_IF" || die "$ROUTER_LAN_IF がリンクしません"; fi
if [ -n "$PHYS_WAN" ]; then wait_carrier "$NS_ROUTER" "$ROUTER_WAN_IF" || die "$ROUTER_WAN_IF がリンクしません"; fi

# ---- mx-lan（LAN の端末） ----------------------------------------------
nsx "$NS_LAN" ip addr add "$LAN_HOST_ADDR/$LAN_PLEN" dev "$LAN_HOST_IF"
nsx "$NS_LAN" ip route add default via "$ROUTER_LAN_ADDR"

# ---- mx-inet（IPv4 インターネット上のサーバー） ------------------------
nsx "$NS_INET" ip addr add "$INET_HOST_ADDR/$INET_PLEN" dev "$INET_HOST_IF"
nsx "$NS_INET" ip route add default via "$BR_INET_ADDR"
# IPv6 のサーバーとしても使う（LAN 側へのネイティブ IPv6 の確認用）
nsx "$NS_INET" ip -6 addr add "$INET6_HOST_ADDR/$INET6_PLEN" dev "$INET_HOST_IF" nodad
nsx "$NS_INET" ip -6 route add default via "$BR_INET6_ADDR"

# ---- mx-ngn（IPv6 網。IPv4 は持たない） --------------------------------
nsx "$NS_NGN" sysctl -qw net.ipv6.conf.all.forwarding=1
nsx "$NS_NGN" ip -6 addr add "$NGN_CE_LL/64" dev "$NGN_CE_IF" nodad
nsx "$NS_NGN" ip -6 addr add "$NGN_BR_ADDR/$NGN_BR_PLEN" dev "$NGN_BR_IF" nodad
nsx "$NS_NGN" ip -6 route add "$CE_PREFIX" via "$ROUTER_WAN_LL" dev "$NGN_CE_IF"
nsx "$NS_NGN" ip -6 route add "$BR_ADDR/128" via "$BR_NGN_ADDR"
# IPv6 のインターネット（inet-host）への経路。mx-br が、BR の役割とは別に、IPv6 を転送する
nsx "$NS_NGN" ip -6 route add "$INET6_NET" via "$BR_NGN_ADDR"

# ---- mx-router（CE。通常の Linux 機能による基準構成） ------------------
nsx "$NS_ROUTER" ip -6 addr add "$ROUTER_WAN_LL/64" dev "$ROUTER_WAN_IF" nodad
nsx "$NS_ROUTER" ip -6 route add default via "$NGN_CE_LL" dev "$ROUTER_WAN_IF"
if [ "$NET" = 1 ]; then
    # 管理用の IF と、その先の端末。通常経路（LAN のアドレス、CE アドレス、ip6tnl、nftables、経路）は
    # mapex net up が設定する。実回線では RA で決まる IPv6 の既定の経路だけ、上で静的に入れている
    ip netns add "$NS_MGMT"
    nsx "$NS_MGMT" ip link set lo up
    ip link add "$ROUTER_MGMT_IF" netns "$NS_ROUTER" type veth peer name "$MGMT_HOST_IF" netns "$NS_MGMT"
    up "$NS_ROUTER" "$ROUTER_MGMT_IF"; up "$NS_MGMT" "$MGMT_HOST_IF"
    nsx "$NS_ROUTER" ip addr add "$ROUTER_MGMT_ADDR/$MGMT_PLEN" dev "$ROUTER_MGMT_IF"
    nsx "$NS_MGMT" ip addr add "$MGMT_HOST_ADDR/$MGMT_PLEN" dev "$MGMT_HOST_IF"
    nsx "$NS_MGMT" ip route add default via "$ROUTER_MGMT_ADDR"
    net_up fallback
else
    nsx "$NS_ROUTER" sysctl -qw net.ipv4.ip_forward=1 net.ipv6.conf.all.forwarding=1
    nsx "$NS_ROUTER" ip addr add "$ROUTER_LAN_ADDR/$LAN_PLEN" dev "$ROUTER_LAN_IF"
    nsx "$NS_ROUTER" ip -6 addr add "$CE_ADDR/128" dev "$ROUTER_WAN_IF" nodad
    nsx "$NS_ROUTER" ip -6 tunnel add "$ROUTER_TUN_IF" mode ipip6 \
        local "$CE_ADDR" remote "$BR_ADDR" encaplimit none
    nsx "$NS_ROUTER" ip link set "$ROUTER_TUN_IF" mtu "$TUN_MTU" up
    nsx "$NS_ROUTER" ip addr add "$CE_IPV4/32" dev "$ROUTER_TUN_IF"
    nsx "$NS_ROUTER" ip route add default dev "$ROUTER_TUN_IF"
    "$TESTBED_DIR/lib/gen-ce-nft.sh" | nsx "$NS_ROUTER" nft -f -
fi

# ---- mx-br（擬似BR） ---------------------------------------------------
nsx "$NS_BR" sysctl -qw net.ipv4.ip_forward=1 net.ipv6.conf.all.forwarding=1 \
    net.ipv4.conf.all.rp_filter=0 net.ipv4.conf.default.rp_filter=0
nsx "$NS_BR" ip -6 addr add "$BR_NGN_ADDR/$NGN_BR_PLEN" dev "$BR_NGN_IF" nodad
nsx "$NS_BR" ip -6 addr add "$BR_ADDR/128" dev lo nodad
nsx "$NS_BR" ip -6 route add "$RULE_V6" via "$NGN_BR_ADDR"
nsx "$NS_BR" ip addr add "$BR_INET_ADDR/$INET_PLEN" dev "$BR_INET_IF"
nsx "$NS_BR" ip -6 addr add "$BR_INET6_ADDR/$INET6_PLEN" dev "$BR_INET_IF" nodad

# CE ごとに ip6tnl と専用の経路表を作る。どの CE に送るかは nftables が
# 宛先 IPv4 とポート（EAビット）から決めて fwmark で指示する。
i=0
for pfx in $CE_PREFIX $BR_EXTRA_CE_PREFIXES; do
    eval "$(mapcalc "$pfx" X_)"
    tun="ce$i"; table=$((1000 + i)); mark=$((0x10000 | X_EA))
    nsx "$NS_BR" ip -6 tunnel add "$tun" mode ipip6 \
        local "$BR_ADDR" remote "$X_ADDR" encaplimit none
    nsx "$NS_BR" ip link set "$tun" mtu "$TUN_MTU" up
    nsx "$NS_BR" sysctl -qw "net.ipv4.conf.$tun.rp_filter=0"
    nsx "$NS_BR" ip route add default dev "$tun" table "$table"
    nsx "$NS_BR" ip rule add fwmark "$mark" lookup "$table"
    echo "BR: $tun -> $X_ADDR (ipv4=$X_IPV4 psid=$X_PSID mark=$(printf '%#x' "$mark"))"
    i=$((i + 1))
done
# BR 自身が ICMP エラー（TTL 切れ、inet 側の MTU を超えたときの Fragmentation Needed）を返すには、
# CE の IPv4 アドレスへの経路が main の経路表に要る（無いと、カーネルは ICMP エラーを作らない）。
# 実際の送り先の CE は、nftables の output のチェーンが fwmark で決め直す（gen-br-nft.sh）
nsx "$NS_BR" ip route add "$RULE_V4" dev ce0
"$TESTBED_DIR/lib/gen-br-nft.sh" | nsx "$NS_BR" nft -f -

trap - ERR EXIT
echo "testbed を作成しました。確認: testbed/verify.sh  削除: testbed/down.sh"
