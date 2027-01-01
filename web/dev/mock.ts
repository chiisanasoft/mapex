// 開発用の仮の API（MAPEX_MOCK=1 npm run dev のときだけ使う。ビルドした画面には入らない）。
// 値は、文書用のアドレスと、学習用の仮ルール（docs/mapex.md §5）だけを使う。
import type { IncomingMessage, ServerResponse } from "node:http";
import type { Plugin } from "vite";

const ranges = Array.from({ length: 15 }, (_, i) => [(i + 1) * 4096 + 167 * 16, (i + 1) * 4096 + 167 * 16 + 15]);
const port = (slot: number) => (Math.floor(slot / 16) + 1) * 4096 + 167 * 16 + (slot % 16);
const computed = {
  ipv4: "192.0.2.66", psid: 167, psid_len: 8, ce_address: "2001:db8:42:a700:c0:2:4200:a700",
  br_address: "2001:db8:ffff::1", end_user_prefix: "2001:db8:42:a700::/56", ports: 240, block_size: 16,
  block_count: 15, ranges, xdp_slots: 224, reserved_ports: 16,
};
const summary = (used: number, shared: number) => ({ used, conns: used + shared, shared_conns: shared, shared_ports: Math.min(shared, 3) });
const natSummaries = () => ({ slots: 224, tcp: summary(61, 4), udp: summary(38, 0), icmp: summary(2, 0) });

function natTable(proto: string) {
  const used = proto === "tcp" ? 61 : proto === "udp" ? 38 : 2;
  const slots = Array.from({ length: 224 }, (_, slot) => {
    const inUse = (slot * 7) % 224 < used;
    const state = !inUse ? "free" : slot % 23 === 0 ? "shared" : slot % 11 === 0 ? "multi" : "single";
    const conn = (n: number) => ({
      ip: `192.168.1.${10 + ((slot + n) % 6)}`, port: 40000 + slot + n, remote_ip: `203.0.113.${1 + ((slot + n) % 40)}`,
      remote_port: proto === "udp" ? 53 : 443, idle_secs: (slot * 3 + n) % 120,
      tcp: proto === "tcp" ? (slot % 9 === 0 ? "transitory" : "established") : null, iface: "lan0",
    });
    return { slot, port: port(slot), state, owner: inUse ? conn(0) : null, shared: state === "shared" ? [conn(1)] : [] };
  });
  const reserved = Array.from({ length: 16 }, (_, i) => ({ slot: 224 + i, port: port(224 + i) }));
  return { proto, available: true, forwarding: true, xdp_slots: 224, total_ports: 240, summary: summary(used, proto === "tcp" ? 4 : 0), slots, reserved };
}

// システム診断の結果（文言は、バックエンドが作るものと同じ形）
type CheckLevel = "ok" | "warn" | "err" | "unknown";
const ci = (id: string, title: string, level: CheckLevel, summary: string, reasons: (string | [CheckLevel, string])[], actions: string[] = []) => ({
  id, title, level, summary, actions,
  reasons: reasons.map((r) => (typeof r === "string" ? { level: "ok", text: r } : { level: r[0], text: r[1] })),
});
const selfcheckResult = (ranAt: number) => {
  const groups = [
    { id: "operation", title: "動作", items: [
      ci("units", "mapex のサービス（unit）", "ok", "設定で使う unit 6 個がすべて active。失敗した unit は 0", [
        "mapex-net：active（exited）", "mapex-run：active（running）", "mapex-dhcpcd@wan0：active（running）", "mapex-dnsmasq：active（running）",
        "mapex-console：active（running）", "chrony：active（running）", "失敗した unit（systemctl --failed）：0",
      ]),
      ci("datapath", "データパス（XDP）", "ok", "XDP（native）が載り、XDP で転送中", ["設定（[datapath] mode）：xdp", "wan0（WAN）：XDP（native）", "lan0（LAN）：XDP（native）"]),
      ci("prefix", "プレフィックス（DHCPv6-PD）", "ok", "取得済み。期限まで 3 時間 30 分", ["DHCPv6-PD で取得したプレフィックスを使用中。期限まで 3 時間 30 分（更新のたびに延びる）"]),
      ci("ipv4", "IPv4 の疎通（トンネル越し）", "ok", "203.0.113.10 から応答あり（2/2、平均 4.2 ms）", ["ルーター自身から 203.0.113.10 へ ping を 2 回送信（MAP-E のトンネル map0 を経由。通常経路に残したポートを使う）"]),
      ci("ipv6", "IPv6 の疎通", "ok", "2001:db8:ffff::1 から応答あり（2/2、平均 3.8 ms）", ["ルーター自身から 2001:db8:ffff::1 へ ping を 2 回送信（WAN の IF から、RA で受け取った既定の経路を使う）"]),
      ci("dns", "名前解決", "ok", "example.com を解決できた（12 ms）", ["クエリ先：192.168.1.1（ルーターの DNS の中継。LAN の端末と同じ経路）", "example.com の A レコード：NOERROR、1 件"]),
      ci("time", "時刻の同期", "ok", "同期済み（ずれ 0.4 ms、stratum 3）", ["chronyc tracking：状態 Normal、stratum 3、ずれ 0.000 秒"]),
      ci("routing", "ip rule と nftables のテーブル", "ok", "mapex の ip rule と nftables のテーブルは、すべて入っている", [
        "nftables：inet mapex_fw あり", "nftables：ip mapex_nat あり", "ip rule：優先度 1000（LAN から来た通信をトンネルへ送る）あり", "ip rule：優先度 32800（ルーター自身の通信をトンネルへ送る）あり",
      ]),
      ci("link", "WAN・LAN のリンク", "ok", "WAN 10 Gbps・LAN 10 Gbps", ["WAN（wan0）：リンクあり、10 Gbps", "LAN（lan0）：リンクあり、10 Gbps"]),
      ci("nat", "NAT 表", "ok", "使用中のポート：TCP 61・UDP 38・ICMP 2（各 224 中）。直近の破棄は 0", [
        "TCP：224 ポート中 61 を使用、使い回しの通信 4 件", "UDP：224 ポート中 38 を使用、使い回しの通信 0 件", "ICMP：224 ポート中 2 を使用、使い回しの通信 0 件",
        "使い回しの通信の合計：4 件（上限 4096）", "mapex run の起動からの破棄：割り当てできず 0 個（lan_drop_full_*）、やり直しの上限 0 個（lan_drop_race）", "直近 10 分のあいだの破棄の増加：0",
      ]),
      ci("nic", "NIC の設定（LRO・RSS）", "ok", "LRO は off、LAN の UDP の RSS は設計どおり（読めない NIC は判定しない）", ["ethtool で、WAN・LAN の IF の LRO と、LAN の IF の UDP の RSS の対象を確認"]),
      ci("config", "設定の適用の状態", "ok", "確認待ち・中断された適用は無い", ["mapex config status：idle"]),
    ] },
    { id: "host", title: "ホスト", items: [
      ci("disk", "ディスクの空き", "ok", "/ の空き 71%", ["/：空き 78.1 GiB（71%、全体 109.4 GiB）", "/boot：空き 1.6 GiB（84%、全体 1.9 GiB）"]),
      ci("memory", "メモリー・負荷", "ok", "メモリーの空き 88%、負荷 0.08、起動から 1 日 2 時間", ["メモリー：使える量 6.7 GiB（88%、全体 7.6 GiB）", "負荷（1・5・15 分の平均）：0.05・0.08・0.06（CPU 6 個）", "起動からの時間：1 日 2 時間"]),
      ci("updates", "OS の更新", "warn", "セキュリティの更新が 3 件、未適用（更新は全部で 11 件）", [
        ["warn", "セキュリティの更新が 3 件、未適用（更新は全部で 11 件）"], "apt-get -s dist-upgrade（変更はしない）：更新 11 件、うちセキュリティの更新 3 件", "パッケージの一覧の最終更新：6 時間 12 分前",
      ], ["保守の時間に sudo apt update && sudo apt upgrade を実行する。カーネルの更新の後は、本体の再起動が要る（再起動のあいだ、通信が止まる）。"]),
      ci("auto_update", "自動更新（unattended-upgrades）", "ok", "セキュリティの更新を、自動で導入する設定", [
        "unattended-upgrades：導入済み", "APT::Periodic::Update-Package-Lists：1、APT::Periodic::Unattended-Upgrade：1", "apt-daily-upgrade.timer：active", "更新の後の自動の再起動：無効（再起動が必要な更新は、「再起動の要否」に出る）",
      ]),
      ci("reboot", "再起動の要否", "ok", "再起動が必要な更新は無い", ["/run/reboot-required の有無で判定"]),
      ci("boot", "起動オプション（IOMMU）", "ok", "iommu.passthrough=1 で起動している", ["起動オプション（/proc/cmdline）に iommu.passthrough=1 がある（IOMMU の変換が、XDP の転送を遅くしない設定）"]),
      ci("cert", "管理画面の証明書", "ok", "期限まで 824 日", ["自己署名証明書。期限まで 30 日を切ると、管理画面の次の起動で作り直す"]),
    ] },
    { id: "security", title: "セキュリティ", items: [
      ci("wan_listen", "WAN 側から届く待ち受け（待ち受けと nftables）", "ok", "WAN 側から届くのは、DHCPv6 クライアントと ICMPv6 の一部だけ。全アドレスで待ち受けているサービス 2 件は、nftables が破棄する", [
        "全アドレスで待ち受けているサービス（WAN 側からは nftables が破棄する）：tcp 22（sshd）、udp 123（chronyd）",
        "nftables（inet mapex_fw）：WAN の IF から通すのは、ICMPv6 の近隣探索・RA・エラー、DHCPv6 クライアント宛て（UDP 546）、BR からの IPv4-in-IPv6 だけ。残りは破棄する。トンネルから届くルーター自身宛ての通信は、すべて破棄する",
      ]),
      ci("forward", "トンネルから入る転送の制限（nftables）", "ok", "トンネルから入る転送は、応答だけ通している（外から始まる通信は破棄する）", [
        "nftables（inet mapex_fw）の forward：トンネルの IF から入る転送は、LAN 側から始まった通信の応答（established・related）だけ通し、残りは forward_tunnel_dropped に数えて破棄する",
        "破棄したパケット（forward_tunnel_dropped。mapex-net の起動から）：0 個",
      ]),
      ci("ssh", "SSH の設定", "unknown", "sshd -T で、有効な設定を読めない：sshd が 5 秒で終わらなかった", [["unknown", "sshd -T で、有効な設定を読めない：sshd が 5 秒で終わらなかった"]]),
      ci("console", "管理画面の待ち受けとパスワード", "warn", "以前の置き場所（/etc/mapex/console.passwd）に、パスワードのファイルが残っている", [
        ["warn", "以前の置き場所（/etc/mapex/console.passwd）に、パスワードのファイルが残っている"], "待ち受け：192.168.1.1（TCP 8443。LAN 側）", "管理者パスワードの最終変更：1 日 2 時間前（argon2id のハッシュで保存。1 年を超えると注意にする）",
      ], ["画面から管理者パスワードを変更した後に、sudo rm /etc/mapex/console.passwd で消す。"]),
      ci("files", "秘密の値を持つファイルの権限", "ok", "パスワード・鍵・設定のファイル 7 個の権限は、設計どおり", [
        "/etc/mapex/console/passwd：600", "/etc/mapex/console/key.pem：600", "/etc/mapex/console/sessions.json：600", "/etc/mapex/console：700", "/etc/mapex/config-state：700", "/etc/mapex/mapex.toml：600", "/etc/mapex/console.toml：644",
      ]),
      ci("sysctl", "カーネルの設定（sysctl）", "ok", "mapex が設定する 4 個の値は、設計どおり", [
        "net.ipv4.ip_forward = 1（設計どおり）", "net.ipv6.conf.all.forwarding = 1（設計どおり）", "net.ipv4.conf.mgmt0.arp_ignore = 1（設計どおり）", "net.ipv4.conf.mgmt0.arp_announce = 2（設計どおり）",
        "rp_filter（mapex は設定しない。値の表示だけ）：all=2、default=2、wan0=2、lan0=2、map0=2",
      ]),
    ] },
  ];
  const items = groups.flatMap((g) => g.items);
  const count = (l: CheckLevel) => items.filter((i) => i.level === l).length;
  return {
    version: "0.1.0", ran_at_unix: ranAt, elapsed_ms: 2140, timed_out: false, limit_secs: 15,
    counts: { ok: count("ok"), warn: count("warn"), err: count("err"), unknown: count("unknown") }, groups,
  };
};
// 直近の結果（開発サーバーの起動時点で、12 分前に実行した結果があることにする）
let selfcheck = { running: false, result: selfcheckResult(Math.floor(Date.now() / 1000) - 12 * 60) };

const status = {
  state: "xdp",
  datapath: { configured: "xdp", xdp_mode: "native", run_active: true, run_error: null, forwarding: true, tunnel_iface: "map0", tunnel_present: true, wan_spread_cpus: [] },
  prefix: { source: "dhcpv6_pd", value: "2001:db8:42:a700::/56", expires_in_secs: 12600, dns: ["2001:db8:ffff::53"], error: null },
  map: computed, tunnel: { mtu: 1460, mss: 1420 }, line: { backup_configured: false, current: "main" },
  ifaces: { wan: "wan0", lan: "lan0", mgmt: ["mgmt0"] }, nat: natSummaries(),
};
const rates = () => ({ out_pps: 1800 + Math.round(Math.random() * 600), in_pps: 2600 + Math.round(Math.random() * 900), wan_rx_bps: 24e6 + Math.random() * 9e6, wan_tx_bps: 3e6 + Math.random() * 2e6 });
const iface = (role: string, ifname: string, extra: object = {}) => ({
  ifname, present: true, role, logical: role === "tunnel" ? null : ifname, detail: null, operstate: "UP", carrier: true, speed_mbps: 10000, mtu: 1500,
  mac: "00:00:5e:00:53:01", kind: null, driver: "ixgbe", bus: "0000:01:00.0",
  addresses: [{ family: "inet6", address: "fe80::200:5eff:fe00:5301", prefix_len: 64, scope: "link" }],
  xdp: { attached: true, mode: "native", prog_id: 42, prog_name: role === "wan" ? "wan_ingress" : "lan_ingress" },
  counters: { rx_packets: 1234567, tx_packets: 987654, rx_bytes: 1.5e9, tx_bytes: 2.4e8, rx_dropped: 0, tx_dropped: 0, rx_errors: 0, tx_errors: 0 },
  ...extra,
});

const routes: Record<string, () => unknown> = {
  status: () => status,
  clients: () => ({
    clients: [1, 2, 3, 4].map((n) => ({
      mac: `00:00:5e:00:53:1${n}`, hostname: n === 4 ? null : `host-${n}`, ipv4: [`192.168.1.${9 + n}`], ipv6: n === 1 ? ["2001:db8:42:a701::10"] : [],
      iface: "lan0", assignment: n === 1 ? "static" : n === 4 ? "none" : "dhcp", lease_expires_in_secs: n === 1 ? null : 3600 * n,
      reachable: n !== 3, nat_ports: 9 * n, nat_conns: 11 * n,
    })),
    dhcp_enabled: true, nat_available: true, notes: [],
  }),
  stats: () => ({
    available: true, cpus: 6, nat: natSummaries(),
    counters: ["lan_nat", "lan_nat_shared", "lan_new_tcp", "lan_new_udp", "lan_drop_full_udp", "lan_pass_local", "wan_nat", "wan_drop_no_entry", "lan_race_retry"].map((name, i) => ({
      name, total: i === 4 ? 0 : Math.round(Date.now() / 1000) % 100000 * (9 - i), per_cpu: [1, 2, 3, 4, 5, 6].map((c) => c * (9 - i)),
    })),
  }),
  history: () => ({ interval_secs: 1, points: Array.from({ length: 120 }, (_, i) => ({ t: Date.now() - (120 - i) * 1000, ...rates() })) }),
  "port-forwards": () => ({
    supported: true, running: true, prefix: true, xdp_ports: ranges.slice(0, 14).flatMap(([a, b]) => Array.from({ length: b - a + 1 }, (_, i) => a + i)),
    forwards: (cfg.current.port_forwards as Cfg[]).map((f, i) => ({
      ...f, enabled: f.enabled ?? true, state: f.enabled === false ? "disabled" : i === 1 ? "mac_unresolved" : "active", mac_resolved: i !== 1,
      in_packets: 1200 * (i + 1), out_packets: 900 * (i + 1), drop_no_l2: i === 1 ? 4 : 0,
    })),
  }),
  "interfaces/choices": () => ({ ifaces: [
    { name: "enp1s0f0", logical: "wan0", role: "wan", physical: true },
    { name: "enp1s0f1", logical: "lan0", role: "lan", physical: true },
    { name: "enp3s0", logical: "mgmt0", role: "mgmt", physical: true },
    { name: "enp4s0f0", logical: null, role: null, physical: true },
    { name: "enp4s0f1", logical: null, role: null, physical: true },
    { name: "map0", logical: null, role: "tunnel", physical: false },
  ] }),
  interfaces: () => ({
    error: null,
    interfaces: [
      iface("wan", "wan0"), iface("lan", "lan0", { speed_mbps: 1000, addresses: [{ family: "inet", address: "192.168.1.1", prefix_len: 24, scope: "global" }] }),
      iface("mgmt", "mgmt0", { carrier: false, operstate: "DOWN", speed_mbps: null, driver: "r8169", xdp: { attached: false } }),
      iface("tunnel", "map0", { kind: "ip6tnl", driver: null, speed_mbps: null, mtu: 1460, xdp: { attached: false } }),
    ],
  }),
  map: () => ({
    rule: { ipv6_prefix: "2001:db8::/40", ipv4_prefix: "192.0.2.0/24", ea_bits: 16, psid_offset: 4, psid_len: 8, br_address: "2001:db8:ffff::1", ce_address_format: "draft03", end_user_prefix_len: 56 },
    prefix: { source: "dhcpv6_pd", state_file: "/run/mapex/prefix", value: "2001:db8:42:a700::/56", error: null, lease: { prefix: "2001:db8:42:a700::/56", valid: true, expires_in_secs: 12600, dns: ["2001:db8:ffff::53"] } },
    computed, ports: { total: 240, block_size: 16, xdp_slots: 224, reserved_setting: null }, tunnel: { mtu: 1460, mss: 1420 }, max_shared_conns: 4096,
    timeouts: { udp: 300, icmp: 60, tcp_established: 7440, tcp_transitory: 240, tcp_closed: 10 },
  }),
  lan: () => ({
    iface: "lan0", address: "192.168.1.1/24",
    dhcp: { range_start: "192.168.1.100", range_end: "192.168.1.199", netmask: "255.255.255.0", lease_secs: 43200, router: "192.168.1.1", dns_servers: ["192.168.1.1"], domain: "home.example", hosts: [{ mac: "00:00:5e:00:53:11", address: "192.168.1.10", name: "host-1" }] },
    dns: { upstream_configured: [], upstream_received: ["2001:db8:ffff::53"], use_for_router: true, rebind_ok: ["nas.example"], segment_ifaces: [] },
    ipv6: { enabled: true, subnet_id: 1, prefix: "2001:db8:42:a701::/64", router_address: "2001:db8:42:a701::1", ra: true },
    ntp: { servers: [], serve_lan: true, serve_unsynced: false, segments: false }, dnsmasq_needed: true,
    segments: [], routes: [], forward_rules: [], local_prefixes: ["192.168.1.0/24"],
  }),
  firewall: () => ({
    counters: ["wan_dropped", "tunnel_dropped", "mgmt_dropped", "forward_dropped", "forward6_dropped", "forward6_spoofed"].map((name, i) => ({ family: "inet", table: "mapex_fw", name, packets: i * 37, bytes: i * 37 * 80 })),
    counters_error: null,
    tables: [{ family: "inet", table: "mapex_fw", present: true, text: "table inet mapex_fw {\n\tchain input {\n\t\ttype filter hook input priority filter; policy accept;\n\t}\n}\n" }, { family: "ip", table: "mapex_nat", present: false }],
    policy: { wan_iface: "wan0", lan_iface: "lan0", mgmt_ifaces: ["mgmt0"], lan_ipv6: true, snmp: false, backup: false, segments: [], forward_rules: 0, datapath: "xdp" },
    console: { listen: ["192.168.1.1"], port: 8443 },
  }),
  notify: () => ({ syslog: { server: "198.51.100.20", port: 514, protocol: "udp", min_level: "notice" }, snmp: null }),
  system: () => ({
    version: "0.1.0", hostname: "router", kernel: "6.8.0", os: "Ubuntu 24.04 LTS", cpus: 6, uptime_secs: 93784, loadavg: [0.12, 0.08, 0.05],
    mem_total_bytes: 8e9, mem_available_bytes: 6.9e9, now_unix: Math.floor(Date.now() / 1000),
    time_sync: { available: true, synced: true, source: "ntp.example", stratum: 3, offset_secs: 0.000123 },
    config: { path: "/etc/mapex/mapex.toml", mtime_unix: Math.floor(Date.now() / 1000) - 86400, console_source: "/etc/mapex/console.toml" },
    units: { available: true, units: ["mapex-net", "mapex-run", "mapex-dhcpcd@wan0", "mapex-dnsmasq", "mapex-snmpd", "mapex-console", "chrony"].map((u, i) => ({ id: `${u}.service`, load: i === 4 ? "not-found" : "loaded", active: i === 4 ? "inactive" : "active", sub: "running", enabled: "enabled", since: "Thu 2026-12-31 09:00:00 JST" })) },
    console: { listen: ["192.168.1.1"], port: 8443, cert_fingerprint_sha256: "AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99" },
  }),
  "system/logs": () => ({ available: true, entries: [
    { time_unix_ms: Date.now() - 5000, unit: "mapex-run.service", priority: 5, message: "XDP を載せた" },
    { time_unix_ms: Date.now() - 65000, unit: "mapex-run.service", priority: 4, message: "警告：サンプルログ" },
    { time_unix_ms: Date.now() - 95000, unit: "mapex-dnsmasq.service", priority: 6, message: "started" },
  ] }),
};

// ---- 設定の変更（開発用の仮の実装。値は文書用のアドレス） ----
// eslint-disable-next-line @typescript-eslint/no-explicit-any
type Cfg = Record<string, any>;
const initialConfig = (): Cfg => ({
  segments: [{ name: "srv", iface: "enp4s0f0", address: "198.51.100.1/30", internet: null, xdp: null, input: null, services: ["dns"] }],
  routes: [{ to: "198.51.100.128/25", via: "198.51.100.2" }],
  port_forwards: [{ name: "web", proto: "tcp", external_port: 6768, internal_ip: "192.168.1.10", internal_port: 443, enabled: null }],
  forward_rules: [
    { from: "lan", to: "srv", src: null, dst: null, proto: "tcp", dport: [22, 443], action: null },
    { from: "srv", to: "lan", src: "198.51.100.2", dst: null, proto: null, dport: null, action: "drop" },
  ],
  lan: { address: "192.168.1.1/24" },
  dhcp: { enabled: true, range_start: "192.168.1.100", range_end: "192.168.1.199", lease_secs: 43200, router: null, dns_servers: null, domain: "home.example",
    hosts: [{ mac: "00:00:5e:00:53:11", address: "192.168.1.10", name: "host-1" }] },
  dns: { enabled: true, upstream: null, use_for_router: true, rebind_ok: ["nas.example"] },
  lan_ipv6: { enabled: true, subnet_id: 1, ra: true },
  ntp: { enabled: true, servers: null, serve_lan: true, serve_unsynced: false },
  datapath: { mode: "xdp" },
  timeouts: { udp: null, icmp: null, tcp_established: null, tcp_transitory: null, tcp_closed: null },
  syslog: { enabled: true, server: "198.51.100.20", port: 514, min_level: "notice" },
  snmp: { enabled: false, community_set: false, allow_from: null, listen: null },
});
const cfg = {
  current: initialConfig(),
  pending: null as Cfg | null,
  backup: null as Cfg | null,
  deadline: 0,
  last: null as null | { result: string; reason: string; at_unix: number },
  serial: 1,
  /** 保留の出どころが復元・履歴（適用にパスワードが要る） */
  reauth: false,
  /** 適用中の変更が、リンク断を伴うか */
  linkDown: false,
};
const show = (v: unknown) => (v === null || v === undefined ? null : typeof v === "string" ? v : JSON.stringify(v));
function cfgChanges() {
  const out: { section: string; key: string; kind: string; old: string | null; new: string | null }[] = [];
  if (!cfg.pending) return out;
  for (const section of Object.keys(cfg.current)) {
    if (Array.isArray(cfg.current[section])) {
      // 表の配列：実物の CLI と同じく、節は「segments[0]」の形
      const [a, b] = [cfg.current[section] as Cfg[], cfg.pending[section] as Cfg[]];
      for (let i = 0; i < Math.max(a.length, b.length); i++) {
        const keys = new Set([...Object.keys(a[i] ?? {}), ...Object.keys(b[i] ?? {})]);
        for (const key of keys) {
          const [x, y] = [a[i]?.[key] ?? null, b[i]?.[key] ?? null];
          if (JSON.stringify(x) === JSON.stringify(y)) continue;
          out.push({ section: `${section}[${i}]`, key, kind: x === null ? "added" : y === null ? "removed" : "changed", old: show(x), new: show(y) });
        }
      }
      continue;
    }
    for (const key of Object.keys(cfg.pending[section])) {
      const [a, b] = [cfg.current[section][key] ?? null, cfg.pending[section][key] ?? null];
      if (JSON.stringify(a) === JSON.stringify(b)) continue;
      const secret = key === "community_set";
      out.push({ section, key: secret ? "community" : key, kind: a === null ? "added" : b === null ? "removed" : "changed", old: secret ? (a ? "********" : null) : show(a), new: secret ? "********" : show(b) });
    }
  }
  return out;
}
function cfgStatus() {
  if (cfg.deadline && Date.now() >= cfg.deadline && cfg.backup) {
    cfg.pending = cfg.current;
    cfg.current = cfg.backup;
    cfg.backup = null;
    cfg.deadline = 0;
    cfg.serial += 1;
    cfg.last = { result: "rolled_back", reason: "timeout", at_unix: Math.floor(Date.now() / 1000) };
  }
  return {
    state: cfg.deadline ? "pending_confirm" : "idle",
    remaining_secs: cfg.deadline ? Math.max(0, Math.ceil((cfg.deadline - Date.now()) / 1000)) : null,
    last: cfg.last,
    pending: cfg.pending !== null,
    timeout_secs: cfg.deadline ? 20 : null,
    error: null,
  };
}
const cfgVersion = () => `v${cfg.serial}`;
function readBody(req: IncomingMessage): Promise<string> {
  return new Promise((resolve) => {
    let data = "";
    req.on("data", (c) => (data += c));
    req.on("end", () => resolve(data));
  });
}

export function mockApi(): Plugin {
  let loggedIn = false;
  return {
    name: "mapex-mock-api",
    configureServer(server) {
      server.middlewares.use(handle);
    },
    // npm run preview：ビルドした画面（dist）を、mapex serve と同じセキュリティヘッダーで配る（vite.config.ts）
    configurePreviewServer(server) {
      server.middlewares.use(handle);
    },
  };

  function handle(req: IncomingMessage, res: ServerResponse, next: () => void) {
      {
        const url = new URL(req.url ?? "/", "http://localhost");
        if (!url.pathname.startsWith("/api/v1/")) return next();
        const path = url.pathname.slice("/api/v1/".length);
        const json = (status: number, body: unknown) => {
          res.statusCode = status;
          res.setHeader("content-type", "application/json");
          res.end(JSON.stringify(body));
        };
        if (path === "session") {
          if (req.method === "POST") loggedIn = true;
          if (req.method === "DELETE") loggedIn = false;
          const st = cfgStatus();
          return json(200, { authenticated: loggedIn, csrf: loggedIn ? "mock" : null, password_configured: true, version: loggedIn ? "0.1.0" : null, confirm: { pending: st.state === "pending_confirm", remaining_secs: st.remaining_secs } });
        }
        if (!loggedIn) return json(401, { error: "unauthenticated", message: "" });
        if (path === "events") {
          res.setHeader("content-type", "text/event-stream");
          const send = () =>
            res.write(`event: live\ndata: ${JSON.stringify({ time_unix_ms: Date.now(), state: "xdp", run_active: true, forwarding: true, line: "main", prefix_present: true, nat: natSummaries(), rates: rates(), drops: { nat_full: 0, total: 12 }, config_error: null, config: cfgStatus() })}\n\n`);
          send();
          const id = setInterval(send, 1000);
          req.on("close", () => clearInterval(id));
          return;
        }
        if (path === "nat") return json(200, natTable(url.searchParams.get("proto") ?? "tcp"));
        if (path === "selfcheck" && req.method === "POST") {
          if (selfcheck.running) return json(429, { error: "busy", message: "システム診断を実行中です。終わってから、もう一度実行してください" });
          selfcheck.running = true;
          return void setTimeout(() => {
            selfcheck = { running: false, result: selfcheckResult(Math.floor(Date.now() / 1000)) };
            json(200, selfcheck);
          }, 1500);
        }
        if (path === "selfcheck") return json(200, selfcheck);
        if (path === "selfcheck/report") {
          res.setHeader("content-type", url.searchParams.get("format") === "json" ? "application/json" : "text/plain; charset=utf-8");
          return void res.end(JSON.stringify(selfcheck.result, null, 2));
        }
        if (path.startsWith("diagnostics/")) {
          if (path.endsWith("dns")) return json(200, { ok: true, server: "192.168.1.1", name: "www.example.com", queries: [{ type: "A", ok: true, rcode: "NOERROR", elapsed_ms: 12, records: [{ name: "www.example.com", type: "A", ttl: 300, value: "203.0.113.10" }] }, { type: "AAAA", ok: true, rcode: "NOERROR", elapsed_ms: 9, records: [] }] });
          return json(200, { ok: true, tool: "ping", exit_code: 0, elapsed_ms: 3021, output: "PING 203.0.113.10 (203.0.113.10) 56(84) bytes of data.\n64 bytes from 203.0.113.10: icmp_seq=1 ttl=57 time=4.21 ms\n" });
        }
        if (path === "config" && req.method === "GET") {
          return json(200, { version: cfgVersion(), pending: cfg.pending !== null, config: cfg.pending ?? cfg.current });
        }
        if (path === "config" && req.method === "PUT") {
          return void readBody(req).then((text) => {
            const body = JSON.parse(text) as { version: string; config: Cfg };
            if (body.version !== cfgVersion()) return json(409, { error: "conflict", message: "" });
            const next = structuredClone(cfg.pending ?? cfg.current);
            for (const [section, values] of Object.entries(body.config)) {
              if (Array.isArray(values)) {
                next[section] = values;
                continue;
              }
              for (const [key, value] of Object.entries(values)) {
                if (key === "community") next.snmp.community_set = true;
                else next[section][key] = value;
              }
            }
            const errors: { path: string; message: string }[] = [];
            (next.segments as Cfg[]).forEach((s, i) => {
              if (!/^[A-Za-z0-9_-]{1,32}$/.test(s.name ?? "")) errors.push({ path: `segments[${i}].name`, message: "半角英数字・ハイフン・アンダースコアで 32 文字以内にしてください。" });
              if (!s.iface) errors.push({ path: `segments[${i}].iface`, message: "入力が必要です" });
              if (!/^\d+\.\d+\.\d+\.\d+\/\d+$/.test(s.address ?? "")) errors.push({ path: `segments[${i}].address`, message: "IPv4 アドレスとプレフィックス長で指定します（例：198.51.100.1/30）" });
            });
            (next.forward_rules as Cfg[]).forEach((r, i) => {
              if (r.from && r.from === r.to) errors.push({ path: `forward_rules[${i}]`, message: `[[forward_rules]] の ${i + 1} 番目：from と to が同じセグメント（${r.from}）` });
              if (!r.from) errors.push({ path: `forward_rules[${i}].from`, message: "入力が必要です" });
              if (!r.to) errors.push({ path: `forward_rules[${i}].to`, message: "入力が必要です" });
            });
            (next.port_forwards as Cfg[]).forEach((r, i) => {
              if (!r.external_port) errors.push({ path: `port_forwards[${i}].external_port`, message: "入力が必要です" });
              if (!/^\d+\.\d+\.\d+\.\d+$/.test(r.internal_ip ?? "")) errors.push({ path: `port_forwards[${i}].internal_ip`, message: "IPv4 アドレスで指定します" });
              if (!r.internal_port) errors.push({ path: `port_forwards[${i}].internal_port`, message: "入力が必要です" });
            });
            const address = String(next.lan.address ?? "");
            if (!/^\d+\.\d+\.\d+\.\d+\/\d+$/.test(address)) errors.push({ path: "lan.address", message: "アドレス/プレフィックス長の形で指定します（例：192.168.1.1/24）" });
            if (next.snmp.enabled && !next.snmp.community_set) errors.push({ path: "snmp.community", message: "community が必要です" });
            if (errors.length > 0) return json(422, { error: "invalid", message: "設定内容を確認してください。", errors });
            cfg.pending = JSON.stringify(next) === JSON.stringify(cfg.current) ? null : next;
            cfg.serial += 1;
            return json(200, { pending: cfg.pending !== null, version: cfgVersion() });
          });
        }
        if (path === "config/pending" && req.method === "DELETE") {
          cfg.pending = null;
          cfg.reauth = false;
          cfg.serial += 1;
          return json(200, { pending: false, version: cfgVersion() });
        }
        if (path === "config/pending") {
          if (!cfg.pending) return json(200, { pending: false, version: cfgVersion() });
          const changes = cfgChanges();
          const has = (section: string, key?: string) => changes.some((c) => (c.section === section || c.section.startsWith(`${section}[`)) && (!key || c.key === key));
          const net = has("datapath") || has("lan", "address") || has("segments") || has("routes") || has("forward_rules");
          const address = String(cfg.pending.lan.address).split("/")[0];
          return json(200, {
            pending: true, version: cfgVersion(), source: "edit", password_required: cfg.reauth, changes,
            impact: { reload: !net && !has("datapath") && !has("timeouts") && has("port_forwards") ? ["mapex-run"] : [], restart: [net ? "mapex-net" : "", has("dhcp") || has("dns") || has("lan_ipv6") ? "mapex-dnsmasq" : ""].filter(Boolean), link_down: net, lan_address_change: has("lan", "address"), nat_reset: has("datapath") || has("timeouts") },
            new_urls: has("lan", "address") ? [`https://${address}:8443/`] : [], default_timeout_secs: net ? 180 : 60, timeout_min_secs: 60, timeout_max_secs: 300,
          });
        }
        if (path === "config/apply" && cfg.pending) {
          if (cfg.reauth) {
            return void readBody(req).then((text) => {
              const body = JSON.parse(text) as { password?: string };
              if (!body.password) return json(403, { error: "password_required", message: "復元した設定の適用には、現在のパスワードが必要です" });
              if (body.password === "wrong") return json(401, { error: "wrong_password", message: "パスワードが正しくありません。" });
              cfg.reauth = false;
              cfg.backup = cfg.current;
              cfg.current = cfg.pending!;
              cfg.pending = null;
              cfg.serial += 1;
              cfg.deadline = Date.now() + 20000;
              return json(200, { ...cfgStatus(), new_urls: [] });
            });
          }
          cfg.backup = cfg.current;
          cfg.current = cfg.pending;
          cfg.pending = null;
          cfg.serial += 1;
          // 開発用：確認時間は 20 秒
          cfg.deadline = Date.now() + 20000;
          return json(200, { ...cfgStatus(), new_urls: [] });
        }
        if (path === "config/confirm" || path === "config/rollback") {
          if (path === "config/rollback" && cfg.backup) {
            cfg.pending = cfg.current;
            cfg.current = cfg.backup;
            cfg.last = { result: "rolled_back", reason: "manual", at_unix: Math.floor(Date.now() / 1000) };
          }
          cfg.backup = null;
          cfg.deadline = 0;
          cfg.serial += 1;
          return json(200, cfgStatus());
        }
        if (path === "config/status") return json(200, cfgStatus());
        if (path === "config/history") return json(200, { history: [{ n: 1, time: Math.floor(Date.now() / 1000) - 3600, bytes: 1234 }, { n: 2, time: Math.floor(Date.now() / 1000) - 86400, bytes: 1201 }] });
        if (path === "config/history/restore") {
          return void readBody(req).then((text) => {
            const body = JSON.parse(text) as { password?: string };
            if (body.password === "wrong") return json(401, { error: "wrong_password", message: "パスワードが正しくありません。" });
            cfg.pending = { ...structuredClone(cfg.current), timeouts: { ...cfg.current.timeouts, udp: 120 } };
            cfg.reauth = true;
            cfg.serial += 1;
            return json(200, { pending: true, version: cfgVersion() });
          });
        }
        if (path === "system/restore") {
          return void readBody(req).then((raw) => {
            const body = JSON.parse(raw) as { password?: string; toml?: string };
            if (body.password === "wrong") return json(401, { error: "wrong_password", message: "パスワードが正しくありません。" });
            const text = body.toml ?? "";
            cfg.reauth = true;
            if (!text.includes("[")) return json(422, { error: "invalid", message: "設定内容を確認してください。", errors: [{ path: null, message: "TOML 形式として読み込めません。" }] });
            cfg.pending = { ...structuredClone(cfg.current), lan: { address: "192.168.9.1/24" } };
            cfg.serial += 1;
            return json(200, { pending: true, version: cfgVersion() });
          });
        }
        if (path === "system/restart" || path === "system/password") {
          return void readBody(req).then((text) => {
            const body = JSON.parse(text) as { password?: string; current?: string };
            if ((body.password ?? body.current) === "wrong") return json(401, { error: "wrong_password", message: "パスワードが正しくありません。" });
            if (path === "system/password") loggedIn = false;
            return json(200, { ok: true });
          });
        }
        const handler = routes[path];
        return handler ? json(200, handler()) : json(404, { error: "not_found", message: "" });
      }
  }
}
