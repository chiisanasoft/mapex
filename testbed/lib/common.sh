# shellcheck shell=bash
# up.sh / down.sh / verify.sh の共通処理。

TESTBED_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# shellcheck source=../env.sh
. "$TESTBED_DIR/env.sh"

die() { echo "error: $*" >&2; exit 1; }

require_linux_root() {
    [ "$(uname -s)" = Linux ] || die "Linux 上で実行してください（Mac では testbed/docker-run.sh を使う）"
    [ "$(id -u)" = 0 ] || die "root 権限が必要です（netns・veth・nftables を作成するため）"
}

# ---- 二重の実行の防止と、testbed の作成者の記録 ------------------------
# testbed は 1 台に 1 つだけ（名前空間の名前と /run のファイルが共通）。別の利用者（別の clone）が
# 作った testbed を操作しない・同時に実行しないために、次の 2 つを使う。
#   - 実行中の印（TESTBED_LOCK）：実行中のスクリプトの pid。スクリプトの実行中だけ有効（プロセスが無ければ無効）
#   - 作成者の印（TESTBED_OWNER_FILE）：up.sh が書く。既定は clone のパス（MAPEX_TESTBED_OWNER で変えられる）
TESTBED_LOCK=${MAPEX_TESTBED_LOCK:-/run/mapex-testbed.lock}
TESTBED_OWNER_FILE=${MAPEX_TESTBED_OWNER_FILE:-/run/mapex-testbed.owner}
TESTBED_OWNER=${MAPEX_TESTBED_OWNER:-$(cd "$TESTBED_DIR/.." && pwd -P)}
TESTBED_DONE=0

# プロセスの開始時刻（pid の使い回しと区別するため）
proc_start() { sed 's/.*) //' "/proc/$1/stat" 2>/dev/null | awk '{print $20}'; }
testbed_any_ns() { local ns; for ns in $ALL_NS $NS_MGMT; do ns_exists "$ns" && return 0; done; return 1; }
testbed_owner() { if [ -r "$TESTBED_OWNER_FILE" ]; then head -n 1 "$TESTBED_OWNER_FILE"; fi; }
testbed_mark_owner() { printf '%s\n%s\n' "$TESTBED_OWNER" "$(date '+%Y-%m-%d %H:%M:%S')" >"$TESTBED_OWNER_FILE"; }

# testbed_begin <create|use|down> … 各スクリプトの最初に呼ぶ
#   - ほかのスクリプトが実行中なら、何もせずにエラーで終わる
#   - create：testbed が既にあればエラー
#   - use・down：別の利用者が作った testbed なら、何もせずにエラーで終わる
testbed_begin() {
    local mode=$1 pid start rest owner fresh=0 p
    # このスクリプトを呼んだスクリプトが実行中の印を持っている場合は、そのまま使う
    { [ -r "$TESTBED_LOCK" ] && read -r pid start rest <"$TESTBED_LOCK"; } || pid=
    if [ -z "$pid" ] || [ "${MAPEX_TESTBED_LOCK_HOLDER:-}" != "$pid" ] || [ "$(proc_start "$pid")" != "$start" ]; then
        # 確認と書き込みを 1 つの排他の中で行う（fd はすぐ閉じるので、起動したプロセスには残らない）
        exec 8>"$TESTBED_LOCK.guard"
        flock 8
        { [ -r "$TESTBED_LOCK" ] && read -r pid start rest <"$TESTBED_LOCK"; } || pid=
        if [ -n "$pid" ] && [ -n "$start" ] && [ "$(proc_start "$pid")" = "$start" ]; then
            exec 8>&-
            die "testbed のスクリプトが実行中です（pid $pid、$rest）。終わってから実行してください"
        fi
        echo "$$ $(proc_start $$) $TESTBED_OWNER $(basename "$0")" >"$TESTBED_LOCK"
        exec 8>&-
        export MAPEX_TESTBED_LOCK_HOLDER=$$
        fresh=1
    fi
    owner=$(testbed_owner)
    if testbed_any_ns; then
        case "$mode" in
        create) die "testbed が既にあります（作成者: ${owner:-不明}）。自分の testbed なら、先に testbed/down.sh を実行してください" ;;
        *)
            if [ "$owner" != "$TESTBED_OWNER" ] && ! { [ "$mode" = down ] && [ "${MAPEX_TESTBED_FORCE_DOWN:-0}" = 1 ]; }; then
                die "別の利用者の testbed です（作成者: ${owner:-不明}、自分: $TESTBED_OWNER）。何も変更していません"
            fi ;;
        esac
        # 直前のスクリプトが XDP を外した直後でも、リンクが戻ってから始める
        if [ "$mode" = use ]; then
            # 前のスクリプトが残した mapex のプロセスがあると、結果が前の状態に左右される（呼び出し元が動かしている場合は見ない）
            if [ "$fresh" = 1 ]; then
                for p in $(ip netns pids "$NS_ROUTER" 2>/dev/null); do
                    [ "$(cat "/proc/$p/comm" 2>/dev/null)" = mapex ] &&
                        die "router の名前空間に mapex のプロセスが残っています（pid $p）。前の確認の残りなので、止めてから実行してください"
                done
            fi
            testbed_settle
        fi
    fi
}
# router の LAN・WAN の IF のリンクの復帰（物理ポートは、XDP を外すとリンクが数秒落ちる）と、IPv6 の重複検出の完了を待つ。
# 確認用のスクリプトは、開始時・終了時・状態の比較の前に呼ぶ（続けて実行したスクリプトが、リンクの落ちた状態から始まらないように）
testbed_settle() {
    local i
    ip netns exec "$NS_ROUTER" true 2>/dev/null || return 0
    wait_carrier "$NS_ROUTER" "$ROUTER_LAN_IF" 30; wait_carrier "$NS_ROUTER" "$ROUTER_WAN_IF" 30
    for ((i = 0; i < 50; i++)); do
        ip netns exec "$NS_ROUTER" ip -6 addr 2>/dev/null | grep -q tentative || break
        sleep 0.1
    done
    return 0
}

# testbed_finish <PASS の数> <FAIL の数> <期待する項目数> … 確認のスクリプトの最後に呼ぶ。戻り値が終了コード
#   - testbed が途中で消えた・別の利用者のものに替わった場合は失敗
#   - 項目数が期待と違う場合は失敗（確認が途中で飛ばされた）。MAPEX_EXPECT_ITEMS で期待する数を変えられる
testbed_finish() {
    local pass=$1 fail=$2 expected=${MAPEX_EXPECT_ITEMS:-$3} ns rc=0
    TESTBED_DONE=1
    for ns in $ALL_NS; do
        ns_exists "$ns" || { echo "error: 名前空間 $ns が途中で消えました（結果は無効）" >&2; rc=1; }
    done
    [ "$(testbed_owner)" = "$TESTBED_OWNER" ] || { echo "error: testbed の作成者が途中で変わりました（結果は無効）" >&2; rc=1; }
    if [ $((pass + fail)) -ne "$expected" ]; then
        echo "error: 項目数が期待と違います（実行 $((pass + fail))、期待 $expected）。確認の一部が実行されていません" >&2
        rc=1
    fi
    [ "$fail" -eq 0 ] || rc=1
    return $rc
}
# testbed_exit_guard … 確認のスクリプトの EXIT の処理の最後に呼ぶ。最後まで実行していなければ失敗で終わる
testbed_exit_guard() {
    testbed_settle
    # router の conntrack の項目を消す（通常経路に残したポートを使った通信の項目が残ると、続けて実行したスクリプトで
    # 残したポートが足りなくなることがある）。ほかのスクリプトから呼ばれた場合は、呼んだ側の通信を切らないよう消さない
    if [ "${MAPEX_TESTBED_LOCK_HOLDER:-}" = "$$" ]; then
        ip netns exec "$NS_ROUTER" conntrack -F >/dev/null 2>&1 || true
    fi
    [ "$TESTBED_DONE" = 1 ] && return 0
    echo "error: 最後まで実行されていません（結果は無効）" >&2
    exit 1
}

# 動いている dhcpcd があるか（終了済みで回収待ちのプロセスは数えない）
dhcpcd_running() { ps -eo stat=,comm= | awk '$1 !~ /^Z/ && $2 == "dhcpcd" {found = 1} END {exit !found}'; }

# 名前空間の中でコマンドを実行する
nsx() { local ns=$1; shift; ip netns exec "$ns" "$@"; }

# mapcalc <CEプレフィックス> <変数の接頭辞> … シェル変数の代入を出力する
mapcalc() {
    python3 "$TESTBED_DIR/lib/mapcalc.py" \
        --rule-v6 "$RULE_V6" --rule-v4 "$RULE_V4" \
        --ea-len "$EA_LEN" --psid-offset "$PSID_OFFSET" \
        --format "$CE_ADDR_FORMAT" --ce-prefix "$1" --prefix "$2"
}

mapcalc_ports() {
    python3 "$TESTBED_DIR/lib/mapcalc.py" \
        --rule-v6 "$RULE_V6" --rule-v4 "$RULE_V4" \
        --ea-len "$EA_LEN" --psid-offset "$PSID_OFFSET" \
        --format "$CE_ADDR_FORMAT" --ce-prefix "$1" --ports
}

ns_exists() { ip netns list 2>/dev/null | awk '{print $1}' | grep -qx "$1"; }

# ---- veth の一部を物理ポートに置き換える構成 ----------------------------
# up.sh に環境変数で指定する（既定は veth だけ）。IF 名は置き換えず、物理ポートの名前のまま使う。
#   PHYS_WAN=<router 側の IF>:<ngn 側の IF>      router の WAN 側のリンクを物理ポートにする
#   PHYS_LAN=<router 側の IF>:<lan-host 側の IF>  router の LAN 側のリンクを物理ポートにする
# up.sh が指定を PHYS_STATE に書き、verify.sh・down.sh などはそこから読む（環境変数は up.sh だけが見る）
PHYS_STATE=${MAPEX_PHYS_STATE:-/run/mapex-testbed.phys}
ENV_PHYS_WAN=${PHYS_WAN:-}
ENV_PHYS_LAN=${PHYS_LAN:-}
phys_apply() {
    if [ -n "$PHYS_WAN" ]; then ROUTER_WAN_IF=${PHYS_WAN%%:*}; NGN_CE_IF=${PHYS_WAN##*:}; fi
    if [ -n "$PHYS_LAN" ]; then ROUTER_LAN_IF=${PHYS_LAN%%:*}; LAN_HOST_IF=${PHYS_LAN##*:}; fi
}
PHYS_WAN=""; PHYS_LAN=""
if [ -r "$PHYS_STATE" ]; then
    PHYS_WAN=$(sed -n 's/^PHYS_WAN=//p' "$PHYS_STATE")
    PHYS_LAN=$(sed -n 's/^PHYS_LAN=//p' "$PHYS_STATE")
fi
phys_apply
# 名前空間の中の IF が物理ポートかどうか（veth などの仮想 IF には device が無い）
is_phys() { nsx "$1" test -e "/sys/class/net/$2/device"; }
# wait_carrier <ns> <IF> [秒] … リンクが上がるまで待つ（物理ポートは UP にしてからリンクするまで数秒かかる）
wait_carrier() {
    local i n=$(( ${3:-30} * 10 ))
    for ((i = 0; i < n; i++)); do
        [ "$(nsx "$1" cat "/sys/class/net/$2/carrier" 2>/dev/null)" = 1 ] && return 0
        sleep 0.1
    done
    return 1
}

# ---- mapex net up で通常経路を設定する構成 --------------------------------
# MAPEX_NET=1 testbed/up.sh で作る。router の通常経路（ip6tnl・nftables・経路）を up.sh が直接作らず、
# 設定ファイルを書いて mapex net up に設定させる。管理用の IF（mgmt0）と、その先の端末（mx-mgmt）も作る。
# up.sh が NET_CONFIG を書き、verify.sh・down.sh などはその有無で構成を判断する
MAPEX_BIN=${MAPEX_BIN:-${CARGO_TARGET_DIR:-$TESTBED_DIR/../target}/release/mapex}
NET_CONFIG=${MAPEX_NET_CONFIG:-/run/mapex-testbed.toml}
NET_STATE=${MAPEX_NET_STATE:-/run/mapex-testbed.net.state}
NET_PREFIX_STATE=${MAPEX_NET_PREFIX_STATE:-/run/mapex-testbed.prefix}
# 予備の回線の DHCP で受け取った内容の状態ファイル（backup-check.sh）
NET_BACKUP_STATE=${MAPEX_NET_BACKUP_STATE:-/run/mapex-testbed.backup}
net_mode() { [ -r "$NET_CONFIG" ]; }
# 通常経路の NAT のテーブル名（not_natted のカウンターを持つ）
ce_nft_table() { if net_mode; then echo mapex_nat; else echo mapex_ce; fi; }
# net_write_config <xdp|fallback> … testbed の値で設定ファイルを書く
# NET_PD=1 のときは、プレフィックスを固定せず、状態ファイル（DHCPv6-PD で受け取ったもの）を読む設定にする
# NET_LAN6=1 のときは、LAN 側へのネイティブ IPv6 の提供を有効にする（番号は NET_LAN6_SUBNET、既定は LAN6_SUBNET_ID）
# NET_SVC=1 のときは、LAN 側のサービス（DHCP・DNS の中継・時刻。NET_LAN6=1 と合わせると RA も）を有効にする。
# サービスのファイルは SVC_DIR に置く（lan-check.sh）
# NET_BACKUP=1 のときは、予備の回線（[backup]）を足す（backup-check.sh）。NET_DNS_DIR を指定すると、
# DNS の中継（[dns]）も有効にし、dnsmasq のファイルの場所をそこにする（上流の一覧の切り替えの確認用）
# NET_MON=1 のときは、ログの転送（[syslog]）と SNMP（[snmp]）を足す（mon-check.sh）。rsyslog の断片と snmpd の設定は
# MON_DIR に置き、rsyslog を起動し直すコマンドは空にする（ホストの /etc/rsyslog.d・/etc/snmp と、ホストのサービスは変更しない）
# NET_MON_LISTEN で、snmpd の待ち受けるアドレスを変えられる（例：'"192.168.1.1"'。swap-check.sh）
# NET_SEG=1 のときは、2 つ目の LAN 側のセグメント・静的経路・セグメント間の許可を足す（seg-check.sh）。
# NET_SEG_INTERNET・NET_SEG_XDP（true | false）で、セグメントの internet・xdp を変える
SVC_DIR=${MAPEX_SVC_DIR:-/run/mapex-testbed-svc}
MON_DIR=${MAPEX_MON_DIR:-/run/mapex-testbed-mon}
# 確認用の rsyslogd（mon-check.sh が名前空間の中で動かす）のファイルの場所：設定、入力のソケット、mapex net up が置く断片。
# AppArmor のプロファイルが rsyslogd に有効な機械（実機）では、プロファイルが読み書きを許す場所を指定する：
# MAPEX_MON_RSYSLOG_DIR=/var/spool/rsyslog/mapex-testbed（mon-check.sh が作り、終了時に消す）
MON_RSYSLOG_DIR=${MAPEX_MON_RSYSLOG_DIR:-$MON_DIR/rsyslog}
MON_COMMUNITY=testbed-comm
# 確認用の chronyd（lan-check.sh が名前空間の中で動かす）のファイルの場所。mapex net up は、chrony の設定の断片を
# ここに置く（testbed では、ホストの /etc/chrony は変更しない）。AppArmor のプロファイルが chronyd に有効な機械（実機）
# では、プロファイルが許す場所を指定する：MAPEX_SVC_CHRONY_DIR=/run/chrony MAPEX_SVC_CHRONY_DRIFT=/var/lib/chrony/mapex-testbed.drift
SVC_CHRONY_DIR=${MAPEX_SVC_CHRONY_DIR:-$SVC_DIR/chrony}
SVC_CHRONY_FRAGMENT=$SVC_CHRONY_DIR/mapex-testbed-fragment.conf
SVC_CHRONY_DRIFT=${MAPEX_SVC_CHRONY_DRIFT:-$SVC_CHRONY_DIR/drift}
SVC_RESOLVED_FRAGMENT=$SVC_DIR/resolved.conf.d/mapex-testbed.conf
SVC_FIXED_MAC=02:00:00:00:00:99
net_write_config() {
    local NET_PREFIX_LINE="prefix = \"$CE_PREFIX\""
    [ "${NET_PD:-0}" = 1 ] && NET_PREFIX_LINE="prefix_state = \"$NET_PREFIX_STATE\""
    cat >"$NET_CONFIG" <<EOF
# testbed/up.sh（MAPEX_NET=1）が生成した設定。学習用の仮ルール（ドキュメント用アドレス）
[interfaces]
wan0 = "$ROUTER_WAN_IF"
lan0 = "$ROUTER_LAN_IF"
mgmt0 = "$ROUTER_MGMT_IF"

[roles]
wan = "wan0"
lan = ["lan0"]
management = ["mgmt0", "lan"]

[map]
rule_ipv6 = "$RULE_V6"
rule_ipv4 = "$RULE_V4"
ea_bits = $EA_LEN
psid_offset = $PSID_OFFSET
br_address = "$BR_ADDR"
ce_address_format = "$CE_ADDR_FORMAT"
$NET_PREFIX_LINE

[lan]
address = "$ROUTER_LAN_ADDR/$LAN_PLEN"

[datapath]
mode = "$1"
xdp_mode = "native"
mss = $TCP_MSS
tunnel_mtu = $TUN_MTU
EOF
    if [ "${NET_LAN6:-0}" = 1 ]; then
        printf '\n[lan_ipv6]\nenabled = true\nsubnet_id = %s\n' "${NET_LAN6_SUBNET:-$LAN6_SUBNET_ID}" >>"$NET_CONFIG"
        [ "${NET_SVC:-0}" = 1 ] && echo "ra = true" >>"$NET_CONFIG"
    fi
    if [ "${NET_SVC:-0}" = 1 ]; then
        local lan3=${ROUTER_LAN_ADDR%.*}
        # NET_RESOLVED=1：ルーター自身の名前解決にも DNS の中継を使う（[dns] use_for_router）。systemd-resolved の
        # 断片は SVC_DIR に置かせ、読み直しのコマンドは空にする（ホストの systemd-resolved は変更しない）
        local use_for_router="" resolved=""
        if [ "${NET_RESOLVED:-0}" = 1 ]; then
            use_for_router="use_for_router = true"
            resolved="resolved_fragment = \"$SVC_RESOLVED_FRAGMENT\"
resolved_reload = []"
        fi
        cat >>"$NET_CONFIG" <<EOF

[dhcp]
enabled = true
range_start = "$lan3.100"
range_end = "$lan3.150"
lease_secs = 600
domain = "lan"

[[dhcp.hosts]]
mac = "$SVC_FIXED_MAC"
address = "$lan3.50"
name = "fixed"

[dns]
enabled = true
$use_for_router
# testbed の上流は、ドキュメント用のアドレスを答える。dnsmasq の DNS リバインディングの対策（stop-dns-rebind）は
# ドキュメント用のアドレスもプライベートとして扱うので、確認用の名前のドメインを例外にする
rebind_ok = ["mapex-test.example"]

[ntp]
enabled = true
servers = ["$INET_HOST_ADDR"]
serve_unsynced = true

[services]
dnsmasq_dir = "$SVC_DIR/dnsmasq"
lease_file = "$SVC_DIR/dnsmasq/leases"
chrony_fragment = "$SVC_CHRONY_FRAGMENT"
chrony_restart = []
$resolved
EOF
    fi
    if [ "${NET_SEG:-0}" = 1 ]; then
        cat >>"$NET_CONFIG" <<EOF

[[segments]]
name = "transit"
iface = "$ROUTER_SEG_IF"
address = "$SEG_ROUTER_ADDR/$SEG_PLEN"
internet = ${NET_SEG_INTERNET:-true}
EOF
        [ -n "${NET_SEG_XDP:-}" ] && echo "xdp = $NET_SEG_XDP" >>"$NET_CONFIG"
        # NET_SEG_SERVICES：セグメントへ提供するサービス（例：'"dns", "ntp"'。NET_SVC=1 と合わせて使う）
        [ -n "${NET_SEG_SERVICES:-}" ] && echo "services = [$NET_SEG_SERVICES]" >>"$NET_CONFIG"
        cat >>"$NET_CONFIG" <<EOF

[[routes]]
to = "$SEG_FAR_NET"
via = "$SEG_PEER_ADDR"

[[routes]]
to = "$SEG_FAR_NET2"
via = "$SEG_PEER_ADDR"

EOF
        # NET_SEG_EXTRA_ROUTE：静的経路を 1 つ足す（管理用のネットワークとの重なりの検査の確認用）
        [ -n "${NET_SEG_EXTRA_ROUTE:-}" ] && printf '\n[[routes]]\nto = "%s"\nvia = "%s"\n' "$NET_SEG_EXTRA_ROUTE" "$SEG_PEER_ADDR" >>"$NET_CONFIG"
        cat >>"$NET_CONFIG" <<EOF

# 先のネットワークの端末 → 家の LAN の端末の TCP 8091 だけ
[[forward_rules]]
from = "transit"
to = "lan"
src = "$SEG_FAR_ADDR"
dst = "$LAN_HOST_ADDR"
proto = "tcp"
dport = [8091]

# 家の LAN → 先のネットワークの ping
[[forward_rules]]
from = "lan"
to = "transit"
proto = "icmp"

# 家の LAN → 2 つ目の先のネットワークの UDP 7090。ただし、その中の 1 台は先に破棄する
[[forward_rules]]
from = "lan"
to = "transit"
dst = "${SEG_FAR_ADDR2%.*}.99"
action = "drop"

[[forward_rules]]
from = "lan"
to = "transit"
dst = "$SEG_FAR_NET2"
proto = "udp"
dport = [7090]
EOF
    fi
    if [ "${NET_MON:-0}" = 1 ]; then
        cat >>"$NET_CONFIG" <<EOF

[syslog]
enabled = true
server = "$LAN_HOST_ADDR"
fragment = "$MON_RSYSLOG_DIR/rsyslog.d/60-mapex.conf"
restart = []

[snmp]
enabled = true
community = "$MON_COMMUNITY"
allow_from = ["$LAN_HOST_ADDR", "$MGMT_HOST_ADDR/32"]
listen = [${NET_MON_LISTEN:-"\"$ROUTER_LAN_ADDR\", \"$ROUTER_MGMT_ADDR\""}]
dir = "$MON_DIR/snmpd"
EOF
    fi
    if [ "${NET_BACKUP:-0}" = 1 ]; then
        cat >>"$NET_CONFIG" <<EOF

[backup]
enabled = true
iface = "$ROUTER_BK_IF"
monitor_target = "$INET_HOST_ADDR"
interval_secs = 1
timeout_secs = 1
fail_count = 3
recover_count = 2
state = "$NET_BACKUP_STATE"
EOF
        if [ -n "${NET_DNS_DIR:-}" ]; then
            printf '\n[dns]\nenabled = true\nrebind_ok = ["mapex-test.example"]\n\n[services]\ndnsmasq_dir = "%s"\nlease_file = "%s/leases"\n' "$NET_DNS_DIR" "$NET_DNS_DIR" >>"$NET_CONFIG"
        fi
    fi
    chmod 600 "$NET_CONFIG"
}
# net_up <xdp|fallback> … 設定ファイルを書いて、router の名前空間で mapex net up を実行する
net_up() {
    net_write_config "$1"
    ip netns exec "$NS_ROUTER" "$MAPEX_BIN" net up --config "$NET_CONFIG" --state "$NET_STATE"
}
net_down() { ip netns exec "$NS_ROUTER" "$MAPEX_BIN" net down --state "$NET_STATE"; }
