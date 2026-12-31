# shellcheck shell=bash
# testbed の定義（名前・アドレス・MAPルール）。up.sh / down.sh / verify.sh が source する。
# ここにあるのはすべて学習用の仮の値。BIGLOBE の実際の値は入れない。

# ---- 名前空間 ----------------------------------------------------------
NS_LAN=mx-lan
NS_ROUTER=mx-router
NS_NGN=mx-ngn
NS_BR=mx-br
NS_INET=mx-inet
ALL_NS="$NS_LAN $NS_ROUTER $NS_NGN $NS_BR $NS_INET"
# 管理用のネットワークの端末。MAPEX_NET=1 の構成（mapex net up で通常経路を設定する）でだけ作る
NS_MGMT=mx-mgmt

# ---- インターフェース名（仮設定） --------------------------------------
# ルーターの IF は「論理名」で扱う。実機では config/mapex.example.toml の
# [interfaces] で物理 IF（ixgbe のポート）に対応付ける。HW 構築後に確定する。
ROUTER_LAN_IF=lan0
ROUTER_WAN_IF=wan0
ROUTER_TUN_IF=map0

LAN_HOST_IF=eth0
NGN_CE_IF=to-ce
NGN_BR_IF=to-br
BR_NGN_IF=ngn0
BR_INET_IF=inet0
INET_HOST_IF=eth0

# ---- MAPルール（学習用の仮ルール） -------------------------------------
RULE_V6=2001:db8::/40
RULE_V4=192.0.2.0/24
EA_LEN=16
PSID_OFFSET=4
# CE アドレスの形式: rfc7597 | draft03。既定は draft03（実回線の形式）。
# rfc7597 で確認するときは CE_ADDR_FORMAT=rfc7597 を up.sh・verify.sh の両方に付ける
CE_ADDR_FORMAT=${CE_ADDR_FORMAT:-draft03}

# testbed の CE（mx-router）が受け取るプレフィックス
CE_PREFIX=2001:db8:42:a700::/56
# 擬似BRだけが知っている「別の契約者」。実体は無い（ポート振り分けの確認用）。
# 同じ IPv4 192.0.2.66 を共有し、PSID は 168。
BR_EXTRA_CE_PREFIXES="2001:db8:42:a800::/56"

# ---- アドレス ----------------------------------------------------------
LAN_NET=192.168.1.0/24
LAN_HOST_ADDR=192.168.1.10
ROUTER_LAN_ADDR=192.168.1.1
LAN_PLEN=24

ROUTER_WAN_LL=fe80::2          # router wan0 のリンクローカル
NGN_CE_LL=fe80::1              # ngn to-ce のリンクローカル

NGN_BR_ADDR=2001:db8:ff00::1   # ngn <-> br のリンク
BR_NGN_ADDR=2001:db8:ff00::2
NGN_BR_PLEN=64
BR_ADDR=2001:db8:ffff::1       # BR のトンネル終端アドレス（仮）

BR_INET_ADDR=203.0.113.1
INET_HOST_ADDR=203.0.113.10
INET_PLEN=24

# ---- ネイティブ IPv6（LAN 側への提供の確認用。v6-check.sh） ------------
# inet-host の IPv6 アドレス（ドキュメント用）。mx-br が IPv6 のインターネットの代わりに転送する
INET6_NET=2001:db8:f00d::/64
INET6_HOST_ADDR=2001:db8:f00d::10
BR_INET6_ADDR=2001:db8:f00d::1
INET6_PLEN=64
# LAN 側に割り当てる /64 の番号（CE_PREFIX の中。0 は CE アドレスが使う）
LAN6_SUBNET_ID=1

# ---- 2 つ目の LAN 側のセグメント（seg-check.sh が作る。別のルーター向けの /30 と、その先のネットワーク） ----
NS_SEG=mx-seg                  # 別のルーターに当たる名前空間（その先のネットワークのアドレスも持つ）
ROUTER_SEG_IF=lan1
SEG_HOST_IF=eth0
SEG_ROUTER_ADDR=192.168.2.1
SEG_PEER_ADDR=192.168.2.2      # 別のルーター
SEG_PLEN=30
SEG_FAR_NET=192.168.3.0/24     # 別のルーターの先のネットワーク（静的経路の宛先）
SEG_FAR_ADDR=192.168.3.10
SEG_FAR_NET2=10.9.0.0/16
SEG_FAR_ADDR2=10.9.1.10

# ---- 予備の回線（backup-check.sh が作る） ----
NS_BK=mx-bk                    # 予備の回線のルーターに当たる名前空間（DHCP サーバーと masquerade）
ROUTER_BK_IF=bk0
BK_LAN_IF=eth0                 # mx-bk の、mx-router 側
BK_UP_IF=up0                   # mx-bk の、mx-inet 側
INET_BK_IF=bk0                 # mx-inet の、mx-bk 側
BK_GW_ADDR=192.168.100.1       # 予備の回線のルーター（DHCP で配る既定の経路と DNS）
BK_PLEN=24
BK_UP_ADDR=10.200.0.1          # mx-bk が masquerade で使うアドレス（相手から見える送信元）
BK_UP_PEER=10.200.0.2
BK_UP_PLEN=30

# ---- MTU ---------------------------------------------------------------
LINK_MTU=1500
TUN_MTU=1460                   # 1500 - IPv6ヘッダー40
TCP_MSS=1420                   # 1460 - IPv4 20 - TCP 20

# 管理用の IF（MAPEX_NET=1 の構成だけ）。アドレスはドキュメント用（198.51.100.0/24）
ROUTER_MGMT_IF=mgmt0
MGMT_HOST_IF=eth0
ROUTER_MGMT_ADDR=198.51.100.1
MGMT_HOST_ADDR=198.51.100.10
MGMT_PLEN=24
