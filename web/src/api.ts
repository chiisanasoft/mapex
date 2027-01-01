// API の呼び出しと、応答の型。

export class ApiError extends Error {
  constructor(
    public status: number,
    public code: string,
    message: string,
    public retryAfterSecs?: number,
    /** 設定の検査のエラー（項目ごと） */
    public errors?: FieldError[],
  ) {
    super(message);
  }
}

let csrfToken = "";
let onUnauthenticated: (() => void) | null = null;

export function setCsrf(token: string) {
  csrfToken = token;
}

export function setUnauthenticatedHandler(handler: () => void) {
  onUnauthenticated = handler;
}

interface Options {
  method?: "GET" | "POST" | "PUT" | "DELETE";
  body?: unknown;
  /** JSON ではなく、本文をそのまま送る（設定ファイルの復元） */
  text?: string;
  /** 定期的な再読み込み。セッションの「操作が無い時間」を延ばさない */
  background?: boolean;
}

export async function api<T>(path: string, options: Options = {}): Promise<T> {
  const method = options.method ?? "GET";
  const headers: Record<string, string> = {};
  if (options.body !== undefined) headers["content-type"] = "application/json";
  if (options.text !== undefined) headers["content-type"] = "text/plain; charset=utf-8";
  if (method !== "GET") headers["x-csrf-token"] = csrfToken;
  if (options.background) headers["x-mapex-background"] = "1";
  let response: Response;
  try {
    response = await fetch(`/api/v1/${path}`, {
      method,
      headers,
      body: options.text ?? (options.body === undefined ? undefined : JSON.stringify(options.body)),
      credentials: "same-origin",
      cache: "no-store",
    });
  } catch {
    throw new ApiError(0, "network", "");
  }
  if (!response.ok) {
    let code = "http";
    let message = "";
    let retry: number | undefined;
    let errors: FieldError[] | undefined;
    try {
      const data = await response.json();
      code = data.error ?? code;
      message = data.message ?? "";
      retry = data.retry_after_secs;
      errors = data.errors;
    } catch {
      // JSON でない応答
    }
    if (response.status === 401 && code === "unauthenticated") onUnauthenticated?.();
    throw new ApiError(response.status, code, message, retry, errors);
  }
  return (await response.json()) as T;
}

// ---- 型 --------------------------------------------------------------------

export type Proto = "tcp" | "udp" | "icmp";

export interface Session {
  authenticated: boolean;
  csrf: string | null;
  password_configured: boolean;
  /** ログインの前は null */
  version: string | null;
  /** 設定の適用の確認待ちかどうか（ログインの前にも返る） */
  confirm?: { pending: boolean; remaining_secs: number | null };
}

export interface NatSummary {
  used: number;
  conns: number;
  shared_conns: number;
  shared_ports: number;
}

export interface NatSummaries {
  slots: number;
  tcp: NatSummary;
  udp: NatSummary;
  icmp: NatSummary;
}

export interface Rates {
  out_pps: number | null;
  in_pps: number | null;
  wan_rx_bps: number | null;
  wan_tx_bps: number | null;
}

export type LinkState = "xdp" | "fallback" | "reserved_only" | "backup" | "no_prefix" | "down";

export interface Live {
  time_unix_ms: number;
  state: LinkState;
  run_active: boolean;
  forwarding: boolean;
  line: "main" | "backup";
  prefix_present: boolean;
  nat: NatSummaries | null;
  rates: Rates;
  drops: { nat_full: number; total: number } | null;
  config_error: string | null;
  config?: { state: ConfigState; remaining_secs: number | null; pending: boolean; last: ConfigLast | null; link_down?: boolean | null };
}

// ---- 設定の変更 ------------------------------------------------------------

export interface FieldError {
  /** 「節.キー」。全体にかかるエラーは null */
  path: string | null;
  message: string;
}

export type ConfigState = "idle" | "pending_confirm" | "applying" | "interrupted" | "unknown";

export interface ConfigLast {
  result: "confirmed" | "rolled_back" | "failed";
  reason?: "timeout" | "manual" | "boot" | "failed" | null;
  at_unix?: number | null;
  message?: string | null;
}

export interface ConfigStatus {
  state: ConfigState;
  remaining_secs: number | null;
  last: ConfigLast | null;
  pending: boolean;
  /** 確認待ちの時間（確認待ちのあいだだけ） */
  timeout_secs?: number | null;
  /** 適用した変更がリンク断を伴うか（分からなければ null） */
  link_down?: boolean | null;
  error: string | null;
  new_urls?: string[];
}

export interface DhcpHostEdit {
  mac: string;
  address: string;
  name?: string | null;
}

/** `[[segments]]` の 1 件 */
export interface SegmentEdit {
  name: string;
  iface: string;
  address: string;
  internet: boolean | null;
  xdp: boolean | null;
  input: "restricted" | "open" | null;
  services: ("dns" | "ntp")[] | null;
}

/** `[[routes]]` の 1 件 */
export interface RouteEdit {
  to: string;
  via: string;
}

/** `[[forward_rules]]` の 1 件（書いた順に評価する） */
export interface ForwardRuleEdit {
  from: string;
  to: string;
  src: string | null;
  dst: string | null;
  proto: "tcp" | "udp" | "icmp" | null;
  dport: number[] | null;
  action: "accept" | "drop" | null;
}

/** セグメントの IF の候補 */
export interface IfaceChoices {
  ifaces: { name: string; logical: string | null; role: "wan" | "lan" | "mgmt" | "backup" | "tunnel" | null; physical: boolean }[];
}

/** 画面から編集できる設定。書かれていない項目は null（既定値が使われる） */
export interface EditableConfig {
  /** 表の配列（一覧の全体を置き換える） */
  segments: SegmentEdit[];
  routes: RouteEdit[];
  forward_rules: ForwardRuleEdit[];
  /** 本体が対応していない版では、返らない */
  port_forwards?: PortForwardEdit[];
  lan: { address: string | null };
  dhcp: {
    enabled: boolean | null;
    range_start: string | null;
    range_end: string | null;
    lease_secs: number | null;
    router: string | null;
    dns_servers: string[] | null;
    domain: string | null;
    hosts: DhcpHostEdit[] | null;
  };
  dns: { enabled: boolean | null; upstream: string[] | null; use_for_router: boolean | null; rebind_ok: string[] | null };
  lan_ipv6: { enabled: boolean | null; subnet_id: number | null; ra: boolean | null };
  ntp: { enabled: boolean | null; servers: string[] | null; serve_lan: boolean | null; serve_unsynced: boolean | null };
  datapath: { mode: "xdp" | "fallback" | null };
  timeouts: {
    udp: number | null;
    icmp: number | null;
    tcp_established: number | null;
    tcp_transitory: number | null;
    tcp_closed: number | null;
  };
  syslog: { enabled: boolean | null; server: string | null; port: number | null; min_level: string | null };
  snmp: {
    enabled: boolean | null;
    /** 書き込みだけ。値は返らない */
    community?: string | null;
    community_set: boolean;
    allow_from: string[] | null;
    listen: string[] | null;
  };
}

/** ポート開放の 1 件（[[port_forwards]]）。enabled の null は有効 */
export interface PortForwardEdit {
  name: string | null;
  proto: "tcp" | "udp";
  external_port: number | null;
  internal_ip: string;
  internal_port: number | null;
  enabled: boolean | null;
}

/** ポート開放の状態（GET /port-forwards）。supported が false なら、本体が対応していない版 */
export interface PortForwards {
  supported: boolean;
  /** false：対応している版だが、状態を読めない（設定ファイルの誤りなど） */
  readable?: boolean;
  running?: boolean;
  prefix?: boolean;
  /** 開放に使える外側ポート（プレフィックスが無ければ空） */
  xdp_ports?: number[];
  forwards?: PortForwardState[];
}

export interface PortForwardState {
  name: string | null;
  proto: "tcp" | "udp";
  external_port: number;
  internal_ip: string;
  internal_port: number;
  enabled: boolean;
  state: "active" | "mac_unresolved" | "disabled" | "no_prefix" | "not_in_port_set" | "not_installed" | string;
  mac_resolved: boolean;
  in_packets: number;
  out_packets: number;
  drop_no_l2: number;
}

export type ConfigSection = keyof EditableConfig;
/** 表の配列の節 */
export type ConfigListSection = "segments" | "routes" | "forward_rules" | "port_forwards";
export type ConfigTableSection = Exclude<ConfigSection, ConfigListSection>;

export interface ConfigDoc {
  version: string;
  pending: boolean;
  config: EditableConfig;
}

export interface ConfigChange {
  section: string;
  key: string;
  kind: "added" | "removed" | "changed";
  old: string | null;
  new: string | null;
}

export interface ConfigImpact {
  restart?: string[];
  /** 起動し直さずに、設定を読み直すだけの unit */
  reload?: string[];
  link_down?: boolean;
  lan_address_change?: boolean;
  nat_reset?: boolean;
}

export interface ConfigPending {
  pending: boolean;
  version: string;
  source?: "edit" | "restore" | "history" | "rolled_back";
  /** 適用に、現在のパスワードが要る（復元・履歴からの復元が出どころの保留） */
  password_required?: boolean;
  changes?: ConfigChange[];
  warnings?: string[];
  impact?: ConfigImpact;
  new_urls?: string[];
  /** 確認待ちの時間（秒）の既定と、選べる範囲 */
  default_timeout_secs?: number;
  timeout_min_secs?: number;
  timeout_max_secs?: number;
}

export interface ConfigHistory {
  history: { n: number; time: number; bytes: number }[];
}

export interface MapComputed {
  ipv4: string;
  psid: number;
  psid_len: number;
  ce_address: string;
  br_address: string;
  end_user_prefix: string;
  ports: number;
  block_size: number;
  block_count: number;
  ranges: [number, number][];
  xdp_slots: number | null;
  reserved_ports: number | null;
}

export interface LineInfo {
  backup_configured: boolean;
  current: "main" | "backup";
  backup_iface?: string;
  monitor_target?: string;
  interval_secs?: number;
  fail_count?: number;
  recover_count?: number;
  backup_gateway?: string | null;
  backup_dns?: string[] | null;
}

export interface Status {
  state: LinkState;
  datapath: {
    configured: "xdp" | "fallback";
    xdp_mode: string;
    run_active: boolean;
    run_error: string | null;
    forwarding: boolean;
    tunnel_iface: string;
    tunnel_present: boolean;
    wan_spread_cpus: number[];
  };
  prefix: {
    source: "fixed" | "dhcpv6_pd";
    value: string | null;
    expires_in_secs: number | null;
    dns: string[];
    error: string | null;
  };
  map: MapComputed | null;
  tunnel: { mtu: number; mss: number };
  line: LineInfo;
  ifaces: { wan: string; lan: string; mgmt: string[] };
  nat: NatSummaries | null;
}

export interface NatConn {
  ip: string;
  port: number;
  remote_ip: string;
  remote_port: number;
  idle_secs: number | null;
  tcp: "established" | "transitory" | "closed" | null;
  iface: string | null;
}

export type SlotState = "free" | "single" | "multi" | "shared" | "pinned" | "orphan";

export interface NatSlot {
  slot: number;
  port: number | null;
  state: SlotState;
  owner: NatConn | null;
  shared: NatConn[];
}

export interface NatTable {
  proto: Proto;
  available: boolean;
  reason?: string;
  forwarding?: boolean;
  xdp_slots?: number;
  total_ports: number | null;
  summary?: NatSummary;
  slots: NatSlot[];
  reserved: { slot: number; port: number | null }[];
}

export interface Client {
  mac: string;
  hostname: string | null;
  ipv4: string[];
  ipv6: string[];
  iface: string | null;
  assignment: "static" | "dhcp" | "none";
  lease_expires_in_secs: number | null;
  reachable: boolean;
  nat_ports: number;
  nat_conns: number;
}

export interface Clients {
  clients: Client[];
  dhcp_enabled: boolean;
  nat_available: boolean;
  notes: string[];
}

export interface Stats {
  available: boolean;
  reason?: string;
  cpus?: number;
  counters: { name: string; total: number; per_cpu: number[] }[];
  nat?: NatSummaries;
}

export interface History {
  interval_secs: number;
  points: (Rates & { t: number })[];
}

export interface Iface {
  ifname: string;
  present: boolean;
  role: "wan" | "lan" | "segment" | "backup" | "mgmt" | "tunnel";
  logical: string | null;
  detail: { name: string; internet: boolean; xdp: boolean } | null;
  operstate?: string | null;
  carrier?: boolean | null;
  speed_mbps?: number | null;
  mtu?: number | null;
  mac?: string | null;
  kind?: string | null;
  driver?: string | null;
  bus?: string | null;
  addresses?: { family: string; address: string; prefix_len: number; scope: string | null }[];
  xdp?: { attached: boolean; mode?: string; prog_id?: number | null; prog_name?: string | null };
  counters?: Record<string, number | null>;
}

export interface Interfaces {
  interfaces: Iface[];
  error: string | null;
}

export interface MapInfo {
  rule: {
    ipv6_prefix: string;
    ipv4_prefix: string;
    ea_bits: number;
    psid_offset: number;
    psid_len: number | null;
    br_address: string;
    ce_address_format: string;
    end_user_prefix_len: number | null;
  };
  prefix: {
    source: "fixed" | "dhcpv6_pd";
    state_file: string;
    value: string | null;
    error: string | null;
    lease: { prefix: string; valid: boolean; expires_in_secs: number | null; dns: string[] } | null;
  };
  computed: MapComputed | null;
  ports: { total: number | null; block_size: number | null; xdp_slots: number | null; reserved_setting: number | null };
  tunnel: { mtu: number; mss: number };
  max_shared_conns: number;
  timeouts: { udp: number; icmp: number; tcp_established: number; tcp_transitory: number; tcp_closed: number };
}

export interface Segment {
  name: string;
  iface: string;
  address: string;
  internet: boolean;
  xdp: boolean;
  input_open: boolean;
  dns: boolean;
  ntp: boolean;
}

export interface Lan {
  iface: string;
  address: string | null;
  dhcp: {
    range_start: string;
    range_end: string;
    netmask: string;
    lease_secs: number;
    router: string;
    dns_servers: string[];
    domain: string | null;
    hosts: { mac: string; address: string; name: string | null }[];
  } | null;
  dns: {
    upstream_configured: string[];
    upstream_received: string[];
    use_for_router: boolean;
    rebind_ok: string[];
    segment_ifaces: string[];
  } | null;
  ipv6: { enabled: boolean; subnet_id: number | null; prefix: string | null; router_address: string | null; ra: boolean };
  ntp: { servers: string[]; serve_lan: boolean; serve_unsynced: boolean; segments: boolean } | null;
  dnsmasq_needed: boolean;
  segments: Segment[];
  routes: { to: string; via: string; iface: string }[];
  forward_rules: {
    from_iface: string | null;
    to_iface: string | null;
    src: string | null;
    dst: string | null;
    proto: string | null;
    dports: number[];
    accept: boolean;
  }[];
  local_prefixes: string[];
}

export interface Firewall {
  counters: { family: string; table: string; name: string; packets: number; bytes: number }[];
  counters_error: string | null;
  tables: { family: string; table: string; present: boolean; text?: string }[];
  policy: {
    wan_iface: string;
    lan_iface: string;
    mgmt_ifaces: string[];
    lan_ipv6: boolean;
    snmp: boolean;
    backup: boolean;
    segments: { name: string; input_open: boolean; internet: boolean }[];
    forward_rules: number;
    datapath: string;
  };
  console: { listen: string[]; port: number };
}

export interface Notify {
  syslog: { server: string; port: number; protocol: string; min_level: string } | null;
  snmp: { version: string; listen: string[]; allow_from: string[]; community_set: boolean } | null;
}

export interface Unit {
  id: string | null;
  load: string | null;
  active: string | null;
  sub: string | null;
  enabled: string | null;
  since: string | null;
}

export interface System {
  version: string;
  hostname: string | null;
  kernel: string | null;
  os: string | null;
  cpus: number | null;
  uptime_secs: number | null;
  loadavg: number[] | null;
  mem_total_bytes: number | null;
  mem_available_bytes: number | null;
  now_unix: number;
  time_sync: {
    available: boolean;
    reason?: string;
    synced?: boolean;
    source?: string;
    stratum?: number | null;
    offset_secs?: number | null;
  };
  config: { path: string; mtime_unix: number | null; console_source: string };
  units: { available: boolean; reason?: string; units: Unit[] };
  console: { listen: string[]; port: number; cert_fingerprint_sha256: string };
}

export interface Logs {
  available: boolean;
  reason?: string;
  entries: { time_unix_ms: number | null; unit: string | null; priority: number | null; message: string }[];
}

export type CheckLevel = "ok" | "warn" | "err" | "unknown";

export interface CheckItem {
  id: string;
  title: string;
  level: CheckLevel;
  summary: string;
  reasons: { level: CheckLevel; text: string }[];
  actions: string[];
}

export interface CheckResult {
  version: string;
  ran_at_unix: number;
  elapsed_ms: number;
  timed_out: boolean;
  limit_secs: number;
  counts: Record<CheckLevel, number>;
  groups: { id: string; title: string; items: CheckItem[] }[];
}

/** システム診断の、直近の結果（まだ実行していなければ null）。 */
export interface SelfCheck {
  running: boolean;
  result: CheckResult | null;
}

export interface CommandResult {
  ok: boolean;
  error?: "tool_missing" | "spawn_failed";
  timed_out?: boolean;
  tool?: string;
  exit_code?: number | null;
  output?: string;
  elapsed_ms?: number;
  timeout_secs?: number;
}

export interface DnsResult {
  ok: boolean;
  server: string;
  name: string;
  queries: {
    type: string;
    ok: boolean;
    rcode?: string;
    elapsed_ms?: number;
    error?: string;
    records?: { name: string; type: string; ttl: number; value: string }[];
  }[];
}
