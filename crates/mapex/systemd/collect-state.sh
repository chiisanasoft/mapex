#!/usr/bin/env bash
# 実機の状態を採取して、1 つのディレクトリに残す（実回線での試験接続の記録用）。
#
#   sudo collect-state.sh [-c 設定ファイル] [-o 出力先] [-l ラベル] [-a] [-t IPv4 アドレス] [-p 秒] <WAN の IF> <LAN の IF>
#
#   -c  mapex の設定ファイル（既定 /etc/mapex/mapex.toml）
#   -o  出力先の親ディレクトリ（既定 /var/log/mapex-trial）。その下に「日時-ラベル」のディレクトリを作る
#   -l  ラベル（例：before、after-dhcp、failed）。既定は snap
#   -a  通信の確認も行う（ルーター自身から、BR への ping と、-t の宛先への IPv4 の ping）。
#       付けなければ、表示コマンドだけを実行する（設定は変更しない）
#   -t  -a のときに IPv4 の ping を送る宛先（既定は無し。指定したときだけ送る）
#   -p  WAN の IF で、DHCPv6・ICMPv6 のパケットをこの秒数だけ取得する（既定は取得しない）
#
# 設定は変更しない（-a の ping と -p の取得を除き、表示コマンドだけ）。
# 出力には契約者固有の値（プレフィックス、CE アドレス、共有 IPv4 アドレス、ポート範囲）と環境固有の値が入る。
# 出力先は root だけが読める権限にする。リポジトリや、ほかの人が読める場所に内容を貼らない。
set -u

CONFIG=/etc/mapex/mapex.toml
OUT=/var/log/mapex-trial
LABEL=snap
ACTIVE=0
TARGET4=""
PCAP=0
while getopts c:o:l:at:p: opt; do
    case $opt in
    c) CONFIG=$OPTARG ;;
    o) OUT=$OPTARG ;;
    l) LABEL=$OPTARG ;;
    a) ACTIVE=1 ;;
    t) TARGET4=$OPTARG ;;
    p) PCAP=$OPTARG ;;
    *) sed -n '2,16p' "$0" >&2; exit 2 ;;
    esac
done
shift $((OPTIND - 1))
[ $# -eq 2 ] || { sed -n '2,16p' "$0" >&2; exit 2; }
WAN=$1
LAN=$2
[ "$(id -u)" = 0 ] || { echo "root で実行する" >&2; exit 1; }
MAPEX=${MAPEX_BIN:-/usr/local/bin/mapex}

umask 077
DIR=$OUT/$(date +%Y%m%d-%H%M%S)-$LABEL
mkdir -p "$DIR" || exit 1
chmod 700 "$OUT" "$DIR"

# run <ファイル名> <コマンド...>：コマンドと終了コードを先頭に書いて、出力を残す。失敗しても続ける
run() {
    local file=$1
    shift
    {
        echo "# $*"
        "$@" 2>&1
        echo "# 終了コード $?"
    } >>"$DIR/$file"
}
have() { command -v "$1" >/dev/null 2>&1; }

run 00-meta.txt date --iso-8601=seconds
run 00-meta.txt uname -r
run 00-meta.txt uptime
run 00-meta.txt sha256sum "$MAPEX"
run 00-meta.txt echo "WAN=$WAN LAN=$LAN CONFIG=$CONFIG ACTIVE=$ACTIVE PCAP=$PCAP"

# unit とログ
run 10-units.txt systemctl status --no-pager -l mapex-net.service mapex-run.service "mapex-dhcpcd@$WAN.service"
run 10-units.txt systemctl is-enabled mapex-net.service mapex-run.service "mapex-dhcpcd@$WAN.service"
run 11-journal.txt journalctl --no-pager -b -u mapex-net.service -u mapex-run.service -u "mapex-dhcpcd@$WAN.service"
run 12-kernel-log.txt journalctl --no-pager -k -b --since "-2 hours"

# mapex の状態（プレフィックス、計算結果、カウンター）
run 20-mapex.txt "$MAPEX" prefix show --config "$CONFIG"
run 20-mapex.txt "$MAPEX" stats
run 21-mapex-per-cpu.txt "$MAPEX" stats --per-cpu
run 22-state-files.txt ls -la /run/mapex
for f in /run/mapex/prefix /run/mapex/net.state /run/mapex/net.state.map; do
    [ -e "$f" ] && run 22-state-files.txt cat "$f"
done

# dhcpcd のリース（受け取ったプレフィックス、サーバーが返したオプション）
if have dhcpcd; then
    run 30-dhcpcd-lease.txt dhcpcd -6 -U "$WAN"
fi
run 31-dhcpcd-files.txt ls -la /run/dhcpcd /var/lib/dhcpcd

# リンク、アドレス、経路、近隣
run 40-link.txt ip -d -s link show
run 41-addr.txt ip addr show
run 42-route.txt ip -4 route show table all
run 42-route.txt ip -6 route show table all
run 42-route.txt ip rule show
run 42-route.txt ip -6 rule show
run 43-neigh.txt ip neigh show
run 43-neigh.txt ip -6 neigh show
run 44-tunnel.txt ip -6 tunnel show
run 45-sysctl.txt sysctl net.ipv4.ip_forward net.ipv6.conf.all.forwarding "net.ipv6.conf.$WAN.accept_ra" \
    "net.ipv6.conf.$WAN.forwarding" net.ipv4.conf.all.rp_filter

# nftables（カウンターを含む）、conntrack
have nft && run 50-nft.txt nft list ruleset
if have conntrack; then
    run 51-conntrack.txt conntrack -S
    run 51-conntrack.txt conntrack -C
    run 52-conntrack-list.txt conntrack -L
fi

# NIC
for ifc in "$WAN" "$LAN"; do
    run 60-nic.txt ethtool "$ifc"
    run 60-nic.txt ethtool -i "$ifc"
    run 61-nic-stats.txt sh -c "ethtool -S $ifc | awk '\$2 != 0'"
done
have bpftool && run 62-bpf.txt bpftool prog show
have bpftool && run 62-bpf.txt bpftool net show

# WAN の DHCPv6・ICMPv6（RA、近隣探索）のパケット
if [ "$PCAP" -gt 0 ] && have tcpdump; then
    timeout "$PCAP" tcpdump -ni "$WAN" -w "$DIR/70-wan-control.pcap" 'udp port 546 or udp port 547 or icmp6' \
        >"$DIR/70-tcpdump.txt" 2>&1 &
    PCAP_PID=$!
fi

# 通信の確認（ルーター自身から。通常経路と、通常経路に残したポートを使う）
if [ "$ACTIVE" = 1 ]; then
    BR=$(sed -n 's/^[[:space:]]*br_address[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$CONFIG" | head -1)
    GW=$(ip -6 route show default dev "$WAN" | awk '{for (i = 1; i < NF; i++) if ($i == "via") {print $(i + 1); exit}}')
    [ -n "$GW" ] && run 80-ping.txt ping -6 -c 3 -W 2 "$GW%$WAN"
    [ -n "$BR" ] && run 80-ping.txt ping -6 -c 3 -W 2 "$BR"
    if [ -n "$TARGET4" ]; then
        run 80-ping.txt ping -4 -c 3 -W 2 "$TARGET4"
        run 80-ping.txt ping -4 -c 2 -W 2 -M do -s 1432 "$TARGET4"
        run 80-ping.txt ping -4 -c 2 -W 2 -M do -s 1433 "$TARGET4"
    fi
    # ping の後のカウンター
    run 81-mapex-after-ping.txt "$MAPEX" stats
    have nft && run 82-nft-after-ping.txt nft list ruleset
fi

[ -n "${PCAP_PID:-}" ] && wait "$PCAP_PID"

chmod -R go-rwx "$DIR"
echo "採取しました: $DIR"
ls "$DIR"
