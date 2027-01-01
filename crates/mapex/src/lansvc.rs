//! LAN 側のサービス（DHCP・DNS の中継・RA・時刻）の設定の生成。
//!
//! サービス自体は既存のソフトウェア（dnsmasq・chrony）が動かす。mapex は、設定ファイル（`[dhcp]`・`[dns]`・
//! `[lan_ipv6] ra`・`[ntp]`）から、それぞれの設定ファイルを生成する。既定はすべて無効。
//!
//! - dnsmasq：DHCP（IPv4）、DNS の中継、RA。LAN の IF だけで待ち受ける
//! - chrony：ルーター自身の時刻合わせと、LAN 側への時刻の提供
//!
//! プレフィックスで変わるもの：
//! - RA のプレフィックスは、dnsmasq が LAN の IF のアドレスから作る（`constructor`）。mapex がアドレスを
//!   付け替えると、dnsmasq が追従する。設定ファイルは作り直さない
//! - DNS の上流（DHCPv6 で受け取った値）は、別のファイル（`servers-file`）に書き、dnsmasq に SIGHUP を送る

use mapex_core::Ipv4Prefix;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, anyhow, bail};
use serde::Deserialize;

/// dnsmasq の設定・上流の一覧・PID を置くディレクトリの既定。dnsmasq は起動後に権限を落とすので、
/// `/run/mapex`（権限 700）とは別にする。契約者固有の値は置かない
pub const DEFAULT_DNSMASQ_DIR: &str = "/run/mapex-dnsmasq";
/// DHCP のリースのファイルの既定。
pub const DEFAULT_LEASE_FILE: &str = "/var/lib/mapex/dnsmasq.leases";
/// chrony の設定の断片を置く場所の既定。Ubuntu の chrony の既定の設定（`confdir /etc/chrony/conf.d`）が
/// 読む場所で、chronyd の AppArmor のプロファイルも読み取りを許している
pub const DEFAULT_CHRONY_FRAGMENT: &str = "/etc/chrony/conf.d/mapex.conf";
/// 断片を置いた後・消した後に、chrony に設定を読み直させるコマンドの既定。chronyd は設定ファイルを
/// 読み直す機能を持たないので、起動し直す（動いていなければ何もしない）
/// systemd-resolved の設定の断片を置く場所（`[dns] use_for_router`）
pub const DEFAULT_RESOLVED_FRAGMENT: &str = "/etc/systemd/resolved.conf.d/mapex.conf";
/// 断片を置いた後・消した後に実行するコマンド（動いていなければ何もしない）
pub const DEFAULT_RESOLVED_RELOAD: &[&str] = &[
    "systemctl",
    "try-reload-or-restart",
    "systemd-resolved.service",
];
pub const DEFAULT_CHRONY_RESTART: &[&str] = &["systemctl", "try-restart", "chrony.service"];
/// DHCP のリース時間の既定（秒）。
pub const DEFAULT_LEASE_SECS: u32 = 12 * 3600;
/// RA で知らせるプレフィックスの有効期間（秒）。LAN の IF のアドレスには期限を付けていないので、固定値にする
pub const RA_LIFETIME_SECS: u32 = 3600;

/// `[dhcp]`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileDhcp {
    enabled: Option<bool>,
    /// 配るアドレスの範囲（最初と最後）
    range_start: Option<String>,
    range_end: Option<String>,
    lease_secs: Option<u32>,
    /// 配る既定の経路（既定は LAN の IF のアドレス）
    router: Option<String>,
    /// 配る DNS サーバー（既定は、`[dns]` が有効なら LAN の IF のアドレス）
    dns_servers: Option<Vec<String>>,
    /// 配るドメイン名。DHCP で受け取ったホスト名を、このドメインの名前として DNS で答える
    domain: Option<String>,
    /// 固定の割り当て
    #[serde(default)]
    hosts: Vec<FileDhcpHost>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileDhcpHost {
    mac: String,
    address: String,
    name: Option<String>,
}

/// `[dns]`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileDns {
    enabled: Option<bool>,
    /// 上流の DNS サーバー。省略・空は、DHCPv6 で受け取った値（状態ファイルの dns）を使う
    upstream: Option<Vec<String>>,
    /// ルーター自身の名前解決にも、この中継を使うか（既定は false）。true にすると、`mapex net up` が
    /// systemd-resolved の設定の断片を置く
    use_for_router: Option<bool>,
    /// 上流が、プライベートアドレスを返してよいドメイン（既定は無し）。中継は、上流の応答のうちプライベート
    /// アドレスを指すものを破棄する（DNS リバインディングの対策）。別の DNS サーバーが LAN の中の名前を
    /// 答える構成では、そのドメインをここに書く
    rebind_ok: Option<Vec<String>>,
}

/// `[ntp]`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileNtp {
    enabled: Option<bool>,
    /// 上流の NTP サーバーの追加（名前またはアドレス）。chrony の既定の設定の上流に加える。省略・空は追加なし
    servers: Option<Vec<String>>,
    /// LAN 側へ時刻を提供するか（既定は true）
    serve_lan: Option<bool>,
    /// 上流と同期できていないあいだも、自分の時計の時刻を LAN 側へ提供するか（既定は false）
    serve_unsynced: Option<bool>,
}

/// `[services]`（サービスが使うファイルの場所。通常は変更しない）
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileServices {
    dnsmasq_dir: Option<PathBuf>,
    lease_file: Option<PathBuf>,
    /// dnsmasq が起動後に切り替わるユーザー（既定は dnsmasq）
    dnsmasq_user: Option<String>,
    /// chrony の設定の断片を置く場所
    chrony_fragment: Option<PathBuf>,
    /// 断片を置いた後・消した後に実行するコマンド（空の配列は、実行しない）
    chrony_restart: Option<Vec<String>>,
    /// systemd-resolved の設定の断片を置く場所（`[dns] use_for_router`）
    resolved_fragment: Option<PathBuf>,
    /// 断片を置いた後・消した後に実行するコマンド（空の配列は、実行しない）
    resolved_reload: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DhcpHost {
    pub mac: String,
    pub address: Ipv4Addr,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dhcp {
    pub range: (Ipv4Addr, Ipv4Addr),
    pub netmask: Ipv4Addr,
    pub lease_secs: u32,
    pub router: Ipv4Addr,
    pub dns_servers: Vec<Ipv4Addr>,
    pub domain: Option<String>,
    pub hosts: Vec<DhcpHost>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dns {
    /// 設定で指定した上流。空なら DHCPv6 で受け取った値を使う
    pub upstream: Vec<IpAddr>,
    /// ルーター自身の名前解決にも使う場合の、中継のアドレス（LAN の IF のアドレス）
    pub router_resolver: Option<Ipv4Addr>,
    /// 上流がプライベートアドレスを返してよいドメイン
    pub rebind_ok: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ntp {
    pub servers: Vec<String>,
    pub serve_lan: bool,
    pub serve_unsynced: bool,
}

/// 検査済みの、LAN 側のサービスの設定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanServices {
    pub dhcp: Option<Dhcp>,
    pub dns: Option<Dns>,
    /// RA を送るか（`[lan_ipv6] ra`）
    pub ra: bool,
    pub ntp: Option<Ntp>,
    pub dnsmasq_dir: PathBuf,
    pub lease_file: PathBuf,
    pub dnsmasq_user: String,
    pub chrony_fragment: PathBuf,
    pub chrony_restart: Vec<String>,
    pub resolved_fragment: PathBuf,
    pub resolved_reload: Vec<String>,
    /// DNS の中継を提供するセグメントの IF（`[[segments]] services` の dns）。dnsmasq が、この IF でも待ち受ける
    pub dns_segment_ifaces: Vec<String>,
    /// 時刻を提供するセグメントがあるか（`[[segments]] services` の ntp）
    pub ntp_segments: bool,
    /// NTP の応答を返す相手（IPv4 のネットワーク）：家の LAN、`services` に ntp を書いたセグメント、
    /// それらの IF の先にある静的経路の宛先
    pub ntp_allow: Vec<Ipv4Prefix>,
    /// 家の LAN のネットワークが分かっている（`[lan] address` がある）
    pub lan_known: bool,
    /// LAN 側へ IPv6 を提供する（`[lan_ipv6]`）
    pub lan_ipv6: bool,
}

impl Default for LanServices {
    fn default() -> Self {
        Self {
            dhcp: None,
            dns: None,
            ra: false,
            ntp: None,
            dnsmasq_dir: DEFAULT_DNSMASQ_DIR.into(),
            lease_file: DEFAULT_LEASE_FILE.into(),
            dnsmasq_user: "dnsmasq".into(),
            chrony_fragment: DEFAULT_CHRONY_FRAGMENT.into(),
            chrony_restart: DEFAULT_CHRONY_RESTART
                .iter()
                .map(|s| s.to_string())
                .collect(),
            resolved_fragment: DEFAULT_RESOLVED_FRAGMENT.into(),
            resolved_reload: DEFAULT_RESOLVED_RELOAD
                .iter()
                .map(|s| s.to_string())
                .collect(),
            dns_segment_ifaces: Vec::new(),
            ntp_segments: false,
            ntp_allow: Vec::new(),
            lan_known: false,
            lan_ipv6: false,
        }
    }
}

/// dnsmasq の設定の 1 行に入れてよい値か（改行・空白・区切りの文字で、別の指定を足せないようにする）。
fn check_token(key: &str, value: &str) -> anyhow::Result<()> {
    if value.is_empty()
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.' || c == '_')
    {
        bail!("{key} = \"{value}\" は使えない（英数字と - . _ だけ）");
    }
    Ok(())
}

fn check_mac(key: &str, value: &str) -> anyhow::Result<String> {
    let parts: Vec<&str> = value.split(':').collect();
    if parts.len() != 6
        || !parts
            .iter()
            .all(|p| p.len() == 2 && p.chars().all(|c| c.is_ascii_hexdigit()))
    {
        bail!("{key} = \"{value}\" を読めない（例：02:00:00:00:00:01）");
    }
    Ok(value.to_ascii_lowercase())
}

fn check_path(key: &str, path: &Path) -> anyhow::Result<()> {
    let ok = path.is_absolute()
        && path.to_str().is_some_and(|s| {
            s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "/-._".contains(c))
        });
    if !ok {
        bail!(
            "{key} = \"{}\" は使えない（絶対パス。英数字と / - . _ だけ）",
            path.display()
        );
    }
    Ok(())
}

impl LanServices {
    /// 設定ファイルの値を検査する。`lan` は LAN の IF のアドレスとプレフィックス長、`lan_ipv6` は
    /// `[lan_ipv6]` が有効かどうか、`ra` は `[lan_ipv6] ra` の値。
    pub fn resolve(
        dhcp: Option<FileDhcp>,
        dns: Option<FileDns>,
        ntp: Option<FileNtp>,
        services: Option<FileServices>,
        lan: Option<(Ipv4Addr, u8)>,
        lan_ipv6: bool,
        ra: bool,
    ) -> anyhow::Result<Self> {
        let sv = services.unwrap_or_default();
        let mut out = Self::default();
        if let Some(p) = sv.dnsmasq_dir {
            out.dnsmasq_dir = p;
        }
        if let Some(p) = sv.lease_file {
            out.lease_file = p;
        }
        if let Some(p) = sv.chrony_fragment {
            out.chrony_fragment = p;
        }
        if let Some(c) = sv.chrony_restart {
            out.chrony_restart = c;
        }
        if let Some(p) = sv.resolved_fragment {
            out.resolved_fragment = p;
        }
        if let Some(c) = sv.resolved_reload {
            out.resolved_reload = c;
        }
        if let Some(u) = sv.dnsmasq_user {
            check_token("[services] dnsmasq_user", &u)?;
            out.dnsmasq_user = u;
        }
        for (key, path) in [
            ("[services] dnsmasq_dir", &out.dnsmasq_dir),
            ("[services] lease_file", &out.lease_file),
            ("[services] chrony_fragment", &out.chrony_fragment),
            ("[services] resolved_fragment", &out.resolved_fragment),
        ] {
            check_path(key, path)?;
        }

        // ---- DNS の中継 ----
        let dns = dns.unwrap_or_default();
        if dns.enabled.unwrap_or(false) {
            let Some((lan_addr, _)) = lan else {
                bail!("[dns] を有効にするには、[lan] address が要る");
            };
            let upstream = dns
                .upstream
                .unwrap_or_default()
                .iter()
                .map(|s| {
                    s.parse::<IpAddr>()
                        .map_err(|_| anyhow!("[dns] upstream の \"{s}\" を読めない（IP アドレス）"))
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            let rebind_ok = dns.rebind_ok.unwrap_or_default();
            for d in &rebind_ok {
                check_token("[dns] rebind_ok", d)?;
            }
            out.dns = Some(Dns {
                upstream,
                router_resolver: dns.use_for_router.unwrap_or(false).then_some(lan_addr),
                rebind_ok,
            });
        }

        // ---- RA ----
        if ra {
            if !lan_ipv6 {
                bail!("[lan_ipv6] ra = true には、[lan_ipv6] enabled = true が要る");
            }
            out.ra = true;
        }

        // ---- DHCP（IPv4） ----
        let dhcp = dhcp.unwrap_or_default();
        if dhcp.enabled.unwrap_or(false) {
            let (lan_addr, lan_len) =
                lan.ok_or_else(|| anyhow!("[dhcp] を有効にするには、[lan] address が要る"))?;
            let mask = u32::MAX << (32 - u32::from(lan_len));
            let net = u32::from(lan_addr) & mask;
            let in_lan = |key: &str, a: Ipv4Addr| -> anyhow::Result<()> {
                let v = u32::from(a);
                if v & mask != net || v == net || v == net | !mask {
                    bail!(
                        "{key} = {a} は、LAN のネットワーク（{lan_addr}/{lan_len}）の端末のアドレスではない"
                    );
                }
                Ok(())
            };
            let addr = |key: &str, v: &Option<String>| -> anyhow::Result<Ipv4Addr> {
                let s = v
                    .as_deref()
                    .ok_or_else(|| anyhow!("{key} が無い（[dhcp] を有効にする場合は必須）"))?;
                s.parse()
                    .map_err(|_| anyhow!("{key} = \"{s}\" を読めない（IPv4 アドレス）"))
            };
            let start = addr("[dhcp] range_start", &dhcp.range_start)?;
            let end = addr("[dhcp] range_end", &dhcp.range_end)?;
            in_lan("[dhcp] range_start", start)?;
            in_lan("[dhcp] range_end", end)?;
            if u32::from(start) > u32::from(end) {
                bail!("[dhcp] range_start（{start}）が range_end（{end}）より大きい");
            }
            if (u32::from(start)..=u32::from(end)).contains(&u32::from(lan_addr)) {
                bail!(
                    "[dhcp] の範囲（{start}〜{end}）に、LAN の IF のアドレス（{lan_addr}）が入っている"
                );
            }
            let lease_secs = dhcp.lease_secs.unwrap_or(DEFAULT_LEASE_SECS);
            if !(120..=86400 * 30).contains(&lease_secs) {
                bail!("[dhcp] lease_secs = {lease_secs} は使えない（120 秒〜30 日）");
            }
            let router = match &dhcp.router {
                Some(_) => addr("[dhcp] router", &dhcp.router)?,
                None => lan_addr,
            };
            in_lan("[dhcp] router", router)?;
            let dns_servers = match &dhcp.dns_servers {
                Some(list) if !list.is_empty() => list
                    .iter()
                    .map(|s| {
                        s.parse::<Ipv4Addr>().map_err(|_| {
                            anyhow!("[dhcp] dns_servers の \"{s}\" を読めない（IPv4 アドレス）")
                        })
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?,
                _ if out.dns.is_some() => vec![lan_addr],
                _ => bail!(
                    "[dhcp] dns_servers が無い（[dns] を有効にしない場合は、配る DNS サーバーの指定が必須）"
                ),
            };
            if let Some(d) = &dhcp.domain {
                check_token("[dhcp] domain", d)?;
            }
            let mut hosts = Vec::new();
            for (i, h) in dhcp.hosts.iter().enumerate() {
                let key = format!("[[dhcp.hosts]] の {} 番目", i + 1);
                let mac = check_mac(&format!("{key} の mac"), &h.mac)?;
                let address: Ipv4Addr = h
                    .address
                    .parse()
                    .map_err(|_| anyhow!("{key} の address = \"{}\" を読めない", h.address))?;
                in_lan(&format!("{key} の address"), address)?;
                if address == lan_addr {
                    bail!("{key} の address が、LAN の IF のアドレス（{lan_addr}）と同じ");
                }
                if let Some(n) = &h.name {
                    check_token(&format!("{key} の name"), n)?;
                }
                if hosts
                    .iter()
                    .any(|o: &DhcpHost| o.mac == mac || o.address == address)
                {
                    bail!("{key} の mac または address が、ほかの固定の割り当てと重なっている");
                }
                hosts.push(DhcpHost {
                    mac,
                    address,
                    name: h.name.clone(),
                });
            }
            out.dhcp = Some(Dhcp {
                range: (start, end),
                netmask: Ipv4Addr::from(mask),
                lease_secs,
                router,
                dns_servers,
                domain: dhcp.domain,
                hosts,
            });
        }

        // ---- 時刻 ----
        let ntp = ntp.unwrap_or_default();
        if ntp.enabled.unwrap_or(false) {
            let servers = ntp.servers.unwrap_or_default();
            for s in &servers {
                // 名前、IPv4 アドレス、IPv6 アドレス
                if s.parse::<IpAddr>().is_err() {
                    check_token("[ntp] servers", s)?;
                }
            }
            out.ntp = Some(Ntp {
                servers,
                serve_lan: ntp.serve_lan.unwrap_or(true),
                serve_unsynced: ntp.serve_unsynced.unwrap_or(false),
            });
            // NTP の応答を返す相手（家の LAN。セグメントと静的経路の宛先は set_segments が足す）
            if let Some((addr, len)) = lan {
                out.ntp_allow.push(crate::segments::network_of(addr, len));
                out.lan_known = true;
            }
            out.lan_ipv6 = lan_ipv6;
        }
        Ok(out)
    }

    /// dnsmasq を動かす必要があるか。
    /// `[[segments]] services` を反映する。提供するサービスが有効でなければエラー。
    ///
    /// `routes` と `lan_iface` は、NTP の応答を返す相手を決めるのに使う（家の LAN の IF と、`services` に ntp を
    /// 書いたセグメントの IF の先にある静的経路の宛先）。
    pub fn set_segments(
        &mut self,
        segments: &[crate::segments::Segment],
        routes: &[crate::segments::Route],
        lan_iface: &str,
    ) -> anyhow::Result<()> {
        if self.ntp.as_ref().is_some_and(|n| n.serve_lan) {
            let mut ntp_ifaces = vec![lan_iface];
            for seg in segments.iter().filter(|g| g.ntp) {
                ntp_ifaces.push(&seg.iface);
                self.ntp_allow.push(seg.network());
            }
            for route in routes {
                if ntp_ifaces.contains(&route.iface.as_str()) && !self.ntp_allow.contains(&route.to)
                {
                    self.ntp_allow.push(route.to);
                }
            }
        }
        for seg in segments {
            if seg.dns && self.dns.is_none() {
                bail!(
                    "セグメント {} の services に dns があるが、[dns] が有効でない",
                    seg.name
                );
            }
            if seg.ntp && !self.ntp.as_ref().is_some_and(|n| n.serve_lan) {
                bail!(
                    "セグメント {} の services に ntp があるが、[ntp] が有効でない（または serve_lan = false）",
                    seg.name
                );
            }
            if seg.dns {
                self.dns_segment_ifaces.push(seg.iface.clone());
            }
            self.ntp_segments |= seg.ntp;
        }
        Ok(())
    }

    pub fn needs_dnsmasq(&self) -> bool {
        self.dhcp.is_some() || self.dns.is_some() || self.ra
    }

    pub fn dnsmasq_conf(&self) -> PathBuf {
        self.dnsmasq_dir.join("dnsmasq.conf")
    }
    pub fn dnsmasq_servers(&self) -> PathBuf {
        self.dnsmasq_dir.join("servers")
    }
    pub fn dnsmasq_pid(&self) -> PathBuf {
        self.dnsmasq_dir.join("dnsmasq.pid")
    }

    /// dnsmasq の設定ファイルの内容。`lan_iface` は LAN の物理 IF 名、`lan_addr` は LAN の IF の IPv4 アドレス。
    pub fn dnsmasq_config(&self, lan_iface: &str, lan_addr: Option<Ipv4Addr>) -> String {
        let mut s = String::new();
        let mut line = |l: String| {
            s.push_str(&l);
            s.push('\n');
        };
        line("# mapex が生成した dnsmasq の設定（mapex svc gen）。直接編集しない".into());
        line(format!("user={}", self.dnsmasq_user));
        line(format!("pid-file={}", self.dnsmasq_pid().display()));
        // LAN の IF だけで待ち受ける。ループバックも使わない（ホストの名前解決のサービスと重ねない）。
        // bind-dynamic：IF のアドレスごとにソケットを作り、後から付いたアドレス（IPv6）にも追従する
        line(format!("interface={lan_iface}"));
        // DNS の中継を提供するセグメントの IF（[[segments]] services）。DHCP と RA は、家の LAN だけ
        for iface in &self.dns_segment_ifaces {
            line(format!("interface={iface}"));
            line(format!("no-dhcp-interface={iface}"));
        }
        line("except-interface=lo".into());
        line("bind-dynamic".into());
        line("no-hosts".into());
        // 記録は標準エラー出力へ（unit では journal に入る）
        line("log-facility=-".into());
        match &self.dns {
            Some(dns) => {
                // 上流は servers-file だけから読む（/etc/resolv.conf は読まない）。SIGHUP で読み直す
                line("no-resolv".into());
                line(format!("servers-file={}", self.dnsmasq_servers().display()));
                line("domain-needed".into());
                line("bogus-priv".into());
                // DNS リバインディングの対策：上流の応答のうち、プライベートアドレスを指すものを破棄する
                // （127.0.0.0/8 は通す。ブロックリストの応答に使われるため）。LAN の端末の名前（DHCP の
                // 割り当て、local=/<domain>/）は dnsmasq 自身が答えるので、対象にならない
                line("stop-dns-rebind".into());
                line("rebind-localhost-ok".into());
                for d in &dns.rebind_ok {
                    line(format!("rebind-domain-ok=/{d}/"));
                }
            }
            None => line("port=0".into()),
        }
        if let Some(d) = &self.dhcp {
            line(format!(
                "dhcp-range={},{},{},{}s",
                d.range.0, d.range.1, d.netmask, d.lease_secs
            ));
            line(format!("dhcp-option=option:router,{}", d.router));
            let dns: Vec<String> = d.dns_servers.iter().map(|a| a.to_string()).collect();
            line(format!("dhcp-option=option:dns-server,{}", dns.join(",")));
            if let (Some(ntp), Some(addr)) = (&self.ntp, lan_addr)
                && ntp.serve_lan
            {
                line(format!("dhcp-option=option:ntp-server,{addr}"));
            }
            if let Some(domain) = &d.domain {
                line(format!("domain={domain}"));
                if self.dns.is_some() {
                    line(format!("local=/{domain}/"));
                    line("expand-hosts".into());
                }
            }
            for h in &d.hosts {
                match &h.name {
                    Some(n) => line(format!("dhcp-host={},{},{n}", h.mac, h.address)),
                    None => line(format!("dhcp-host={},{}", h.mac, h.address)),
                }
            }
            line(format!("dhcp-leasefile={}", self.lease_file.display()));
            line("dhcp-authoritative".into());
        }
        if self.ra {
            // プレフィックスは、LAN の IF に付いている /64 のアドレスから作る（mapex が付け替えると追従する）。
            // アドレスの割り当ては SLAAC（DHCPv6 では配らない）
            line("enable-ra".into());
            line(format!(
                "dhcp-range=::,constructor:{lan_iface},ra-only,64,{RA_LIFETIME_SECS}s"
            ));
            if self.dns.is_some() {
                // RA の RDNSS。[::] は、この IF のグローバルアドレスに置き換わる
                line("dhcp-option=option6:dns-server,[::]".into());
            }
        }
        s
    }

    /// dnsmasq の上流の一覧（servers-file）の内容。設定で指定した上流があればそれ、無ければ `received`
    /// （DHCPv6 で受け取った値）。
    pub fn dnsmasq_servers_content(&self, received: &[IpAddr]) -> String {
        let Some(dns) = &self.dns else {
            return String::new();
        };
        let list: Vec<IpAddr> = if dns.upstream.is_empty() {
            received.to_vec()
        } else {
            dns.upstream.clone()
        };
        let mut s = String::from("# mapex が生成した DNS の上流の一覧\n");
        for a in list {
            s.push_str(&format!("server={a}\n"));
        }
        s
    }

    /// systemd-resolved の設定の断片の内容（`[dns] use_for_router` が無効なら None）。
    ///
    /// ルーター自身の名前解決を、自分の DNS の中継（LAN の IF のアドレス）へ向ける。`Domains=~.` で、
    /// IF ごとの DNS サーバー（管理用の IF が DHCP で受け取ったものなど）より優先させる。
    /// `mapex net up` が置いて systemd-resolved に読み直させ、`net down` が消して読み直させる。
    pub fn resolved_fragment_content(&self) -> Option<String> {
        let addr = self.dns.as_ref()?.router_resolver?;
        Some(format!(
            "# mapex が生成した systemd-resolved の設定の断片（mapex net up）。直接編集しない。net down で消える\n\
             [Resolve]\nDNS={addr}\nDomains=~.\n"
        ))
    }

    /// chrony の設定の断片の内容（`[ntp]` が無効なら None）。
    ///
    /// chrony の既定の設定（上流のプール、driftfile など）はそのまま使い、足す分だけを書く。
    /// `mapex net up` が置いて chrony を起動し直し、`net down` が消して起動し直す。
    pub fn chrony_fragment_content(&self, lan_iface: &str) -> Option<String> {
        let ntp = self.ntp.as_ref()?;
        let mut s = String::from(
            "# mapex が生成した chrony の設定の断片（mapex net up）。直接編集しない。net down で消える\n",
        );
        for server in &ntp.servers {
            // 名前はプール（複数のアドレス）として、アドレスは 1 台のサーバーとして扱う
            if server.parse::<IpAddr>().is_ok() {
                s.push_str(&format!("server {server} iburst\n"));
            } else {
                s.push_str(&format!("pool {server} iburst maxsources 4\n"));
            }
        }
        if ntp.serve_lan {
            // NTP の待ち受けを LAN の IF だけにする（上流との通信には影響しない）。IF が無い場合、
            // chronyd は待ち受けを開けないだけで、時刻合わせは続ける
            // 応答を返す相手は、家の LAN、services に ntp を書いたセグメント、それらの先の静的経路の宛先だけに
            // する（引数なしの allow＝全アドレスにはしない。nftables の制限が外れた場合にも、外へ応答しないため）
            if self.ntp_segments {
                // セグメントへも提供する場合：chronyd が待ち受けを固定できる IF は 1 つだけなので、固定しない。
                // IPv6 では応答しない（セグメントは IPv4 だけで、IF を固定しない状態で IPv6 の相手を限定できないため）
            } else {
                s.push_str(&format!("binddevice {lan_iface}\n"));
            }
            if self.ntp_segments || self.lan_known {
                for net in &self.ntp_allow {
                    s.push_str(&format!("allow {net}\n"));
                }
            } else {
                // [lan] address が無い（LAN の IF のアドレスを mapex が付けていない）：ネットワークが分からないので、
                // LAN の IF に固定した上で、相手を限定しない
                s.push_str("allow 0.0.0.0/0\n");
            }
            if !self.ntp_segments {
                // IPv6：LAN の IF に固定しているので、届くのは LAN の端末だけ。リンクローカルと、[lan_ipv6] が
                // 有効なら LAN の /64 の端末（/64 はプレフィックスで決まり、断片を置く時点では分からないので、
                // アドレスでは限定しない）
                s.push_str(if self.lan_ipv6 {
                    "allow ::/0\n"
                } else {
                    "allow fe80::/10\n"
                });
            }
            if ntp.serve_unsynced {
                s.push_str("local stratum 10\n");
            }
        }
        Some(s)
    }
}

/// ファイルを書く（一時ファイルに書いてから置き換える。権限は 644。秘密の値は入らない）。
fn write_file(path: &Path, content: &str) -> anyhow::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, content).with_context(|| format!("{} を書けない", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("{} を置き換えられない", path.display()))
}

/// 生成するファイルの一覧（パスと内容）。`which` で絞る。
pub fn files(
    sv: &LanServices,
    which: Which,
    lan_iface: &str,
    lan_addr: Option<Ipv4Addr>,
    received_dns: &[IpAddr],
) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    // ここで扱うのは dnsmasq だけ（snmpd の設定は mgmtsvc が生成する）
    if which != Which::Snmpd && sv.needs_dnsmasq() {
        out.push((sv.dnsmasq_conf(), sv.dnsmasq_config(lan_iface, lan_addr)));
        if sv.dns.is_some() {
            out.push((
                sv.dnsmasq_servers(),
                sv.dnsmasq_servers_content(received_dns),
            ));
        }
    }
    out
}

/// 対象のサービス（専用の unit で動かすもの。chrony・rsyslog は、ディストリビューションの unit のまま使うので入らない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Which {
    All,
    Dnsmasq,
    Snmpd,
}

/// 設定ファイルを生成して書く。ディレクトリは、無ければ作る。
pub fn generate(
    sv: &LanServices,
    which: Which,
    lan_iface: &str,
    lan_addr: Option<Ipv4Addr>,
    received_dns: &[IpAddr],
) -> anyhow::Result<Vec<PathBuf>> {
    let mut written = Vec::new();
    for (path, content) in files(sv, which, lan_iface, lan_addr, received_dns) {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("{} を作れない", dir.display()))?;
        }
        write_file(&path, &content)?;
        written.push(path);
    }
    if which != Which::Snmpd
        && sv.dhcp.is_some()
        && let Some(dir) = sv.lease_file.parent()
    {
        std::fs::create_dir_all(dir).with_context(|| format!("{} を作れない", dir.display()))?;
    }
    Ok(written)
}

/// DNS の上流の一覧を書き直し、動いている dnsmasq に読み直させる（SIGHUP）。
///
/// プレフィックスのフックと `mapex prefix set`・`clear` が呼ぶ。dnsmasq のディレクトリが無い（dnsmasq を
/// 起動していない）場合と、上流を設定で指定している場合は、何もしない。戻り値は、読み直させたかどうか。
pub fn refresh_dns_upstream(sv: &LanServices, received_dns: &[IpAddr]) -> anyhow::Result<bool> {
    let Some(dns) = &sv.dns else {
        return Ok(false);
    };
    if !dns.upstream.is_empty() || !sv.dnsmasq_dir.is_dir() {
        return Ok(false);
    }
    let content = sv.dnsmasq_servers_content(received_dns);
    let path = sv.dnsmasq_servers();
    if std::fs::read_to_string(&path).ok().as_deref() == Some(content.as_str()) {
        return Ok(false);
    }
    write_file(&path, &content)?;
    let Ok(text) = std::fs::read_to_string(sv.dnsmasq_pid()) else {
        return Ok(false);
    };
    let pid: i32 = text.trim().parse().context("dnsmasq の PID を読めない")?;
    // PID のファイルが古い場合に、別のプロセスへ送らない
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
    if pid <= 1 || comm.trim() != "dnsmasq" {
        return Ok(false);
    }
    // SAFETY: kill は、引数の PID のプロセスへシグナルを送るだけ
    if unsafe { libc::kill(pid, libc::SIGHUP) } != 0 {
        bail!(
            "dnsmasq（pid {pid}）に SIGHUP を送れない: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAN: Option<(Ipv4Addr, u8)> = Some((Ipv4Addr::new(192, 168, 1, 1), 24));

    fn dhcp(text: &str) -> FileDhcp {
        toml::from_str(text).unwrap()
    }
    fn dns(text: &str) -> FileDns {
        toml::from_str(text).unwrap()
    }
    fn ntp(text: &str) -> FileNtp {
        toml::from_str(text).unwrap()
    }
    const DHCP: &str = r#"
enabled = true
range_start = "192.168.1.100"
range_end = "192.168.1.199"
"#;

    #[test]
    fn default_is_all_disabled() {
        let sv = LanServices::resolve(None, None, None, None, LAN, false, false).unwrap();
        assert_eq!(sv, LanServices::default());
        assert!(!sv.needs_dnsmasq() && sv.chrony_fragment_content("lan0").is_none());
        assert!(files(&sv, Which::All, "lan0", None, &[]).is_empty());
        // enabled = false の節があっても同じ
        let sv = LanServices::resolve(
            Some(dhcp("enabled = false\nrange_start = \"bogus\"")),
            Some(dns("enabled = false")),
            Some(ntp("enabled = false")),
            None,
            None,
            false,
            false,
        )
        .unwrap();
        assert_eq!(sv, LanServices::default());
    }

    #[test]
    fn dhcp_dns_ra_config() {
        let sv = LanServices::resolve(
            Some(dhcp(&format!(
                "{DHCP}lease_secs = 3600\ndomain = \"lan\"\n[[hosts]]\nmac = \"02:00:00:AA:00:01\"\naddress = \"192.168.1.50\"\nname = \"printer\"\n"
            ))),
            Some(dns("enabled = true")),
            Some(ntp("enabled = true")),
            None,
            LAN,
            true,
            true,
        )
        .unwrap();
        let conf = sv.dnsmasq_config("lan0", Some(Ipv4Addr::new(192, 168, 1, 1)));
        for want in [
            "user=dnsmasq",
            "pid-file=/run/mapex-dnsmasq/dnsmasq.pid",
            "interface=lan0",
            "except-interface=lo",
            "bind-dynamic",
            "no-resolv",
            "servers-file=/run/mapex-dnsmasq/servers",
            "stop-dns-rebind",
            "rebind-localhost-ok",
            "dhcp-range=192.168.1.100,192.168.1.199,255.255.255.0,3600s",
            "dhcp-option=option:router,192.168.1.1",
            "dhcp-option=option:dns-server,192.168.1.1",
            "dhcp-option=option:ntp-server,192.168.1.1",
            "domain=lan",
            "local=/lan/",
            "dhcp-host=02:00:00:aa:00:01,192.168.1.50,printer",
            "dhcp-leasefile=/var/lib/mapex/dnsmasq.leases",
            "enable-ra",
            "dhcp-range=::,constructor:lan0,ra-only,64,3600s",
            "dhcp-option=option6:dns-server,[::]",
        ] {
            assert!(conf.lines().any(|l| l == want), "{want} が無い:\n{conf}");
        }
        assert!(!conf.contains("port=0"));
    }

    #[test]
    fn dnsmasq_without_dns_closes_port_53() {
        let sv = LanServices::resolve(
            Some(dhcp(&format!("{DHCP}dns_servers = [\"192.168.1.53\"]\n"))),
            None,
            None,
            None,
            LAN,
            false,
            false,
        )
        .unwrap();
        let conf = sv.dnsmasq_config("lan0", None);
        assert!(conf.lines().any(|l| l == "port=0"));
        assert!(conf.contains("dhcp-option=option:dns-server,192.168.1.53\n"));
        assert!(!conf.contains("servers-file") && !conf.contains("enable-ra"));
        assert!(!conf.contains("ntp-server"));
        assert_eq!(files(&sv, Which::All, "lan0", None, &[]).len(), 1);
    }

    #[test]
    fn dns_upstream_received_or_configured() {
        let received: Vec<IpAddr> = vec!["2001:db8::53".parse().unwrap()];
        let sv = LanServices::resolve(
            None,
            Some(dns("enabled = true")),
            None,
            None,
            LAN,
            false,
            false,
        )
        .unwrap();
        assert!(
            sv.dnsmasq_servers_content(&received)
                .ends_with("\nserver=2001:db8::53\n")
        );
        assert!(!sv.dnsmasq_servers_content(&[]).contains("server="));
        let sv = LanServices::resolve(
            None,
            Some(dns(
                "enabled = true\nupstream = [\"192.0.2.53\", \"2001:db8::1\"]",
            )),
            None,
            None,
            LAN,
            false,
            false,
        )
        .unwrap();
        assert!(
            sv.dnsmasq_servers_content(&received)
                .ends_with("\nserver=192.0.2.53\nserver=2001:db8::1\n")
        );
    }

    #[test]
    fn dns_rebind_protection() {
        // 既定：上流の応答のうち、プライベートアドレスを指すものを破棄する。例外のドメインは無い
        let sv = LanServices::resolve(
            None,
            Some(dns("enabled = true")),
            None,
            None,
            LAN,
            false,
            false,
        )
        .unwrap();
        let conf = sv.dnsmasq_config("lan0", None);
        assert!(
            conf.contains("stop-dns-rebind\nrebind-localhost-ok\n"),
            "{conf}"
        );
        assert!(!conf.contains("rebind-domain-ok"), "{conf}");
        // [dns] rebind_ok：そのドメインは、プライベートアドレスの応答を通す
        let sv = LanServices::resolve(
            None,
            Some(dns(
                "enabled = true\nrebind_ok = [\"corp.example\", \"nas.example\"]",
            )),
            None,
            None,
            LAN,
            false,
            false,
        )
        .unwrap();
        let conf = sv.dnsmasq_config("lan0", None);
        assert!(
            conf.contains("rebind-domain-ok=/corp.example/\nrebind-domain-ok=/nas.example/\n"),
            "{conf}"
        );
        // 設定の行を足せる文字は通さない
        for bad in ["a/b", "a\\nstop", "", "a b"] {
            let text = format!("enabled = true\nrebind_ok = [\"{bad}\"]");
            assert!(
                LanServices::resolve(None, Some(dns(&text)), None, None, LAN, false, false)
                    .is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn chrony_fragment_variants() {
        let frag = |text: &str| {
            let sv =
                LanServices::resolve(None, None, Some(ntp(text)), None, LAN, false, false).unwrap();
            sv.chrony_fragment_content("lan0")
        };
        assert_eq!(frag("enabled = false"), None);
        let f = frag("enabled = true").unwrap();
        let lines: Vec<&str> = f.lines().filter(|l| !l.starts_with('#')).collect();
        assert_eq!(
            lines,
            ["binddevice lan0", "allow 192.168.1.0/24", "allow fe80::/10"]
        );
        let f =
            frag("enabled = true\nservers = [\"192.0.2.123\", \"ntp.example\"]\nserve_lan = false")
                .unwrap();
        let lines: Vec<&str> = f.lines().filter(|l| !l.starts_with('#')).collect();
        assert_eq!(
            lines,
            [
                "server 192.0.2.123 iburst",
                "pool ntp.example iburst maxsources 4"
            ]
        );
        let f = frag("enabled = true\nserve_unsynced = true").unwrap();
        assert!(f.ends_with(
            "binddevice lan0\nallow 192.168.1.0/24\nallow fe80::/10\nlocal stratum 10\n"
        ));
        // 引数なしの allow（全アドレス）は書かない
        assert!(!f.lines().any(|l| l == "allow"));
        // [lan_ipv6] が有効：LAN の IF に固定した上で、IPv6 は限定しない
        let sv = LanServices::resolve(
            None,
            None,
            Some(ntp("enabled = true")),
            None,
            LAN,
            true,
            false,
        )
        .unwrap();
        let f = sv.chrony_fragment_content("lan0").unwrap();
        assert!(
            f.ends_with("binddevice lan0\nallow 192.168.1.0/24\nallow ::/0\n"),
            "{f}"
        );
        // [lan] address が無い：LAN の IF に固定して、相手を限定しない
        let sv = LanServices::resolve(
            None,
            None,
            Some(ntp("enabled = true")),
            None,
            None,
            false,
            false,
        )
        .unwrap();
        let f = sv.chrony_fragment_content("lan0").unwrap();
        assert!(
            f.ends_with("binddevice lan0\nallow 0.0.0.0/0\nallow fe80::/10\n"),
            "{f}"
        );
        let sv = LanServices::default();
        assert_eq!(
            sv.chrony_fragment,
            PathBuf::from("/etc/chrony/conf.d/mapex.conf")
        );
        assert_eq!(
            sv.chrony_restart,
            ["systemctl", "try-restart", "chrony.service"]
        );
    }

    #[test]
    fn validation_errors() {
        let e = |d: &str, n: Option<&str>, lan6: bool, ra: bool| -> String {
            format!(
                "{:#}",
                LanServices::resolve(Some(dhcp(d)), n.map(dns), None, None, LAN, lan6, ra)
                    .unwrap_err()
            )
        };
        assert!(e("enabled = true", None, false, false).contains("range_start が無い"));
        assert!(e(DHCP, None, false, false).contains("dns_servers が無い"));
        let on = Some("enabled = true");
        assert!(
            e(
                "enabled = true\nrange_start = \"192.168.2.10\"\nrange_end = \"192.168.2.20\"",
                on,
                false,
                false
            )
            .contains("LAN のネットワーク")
        );
        assert!(
            e(
                "enabled = true\nrange_start = \"192.168.1.1\"\nrange_end = \"192.168.1.20\"",
                on,
                false,
                false
            )
            .contains("LAN の IF のアドレス")
        );
        assert!(
            e(
                "enabled = true\nrange_start = \"192.168.1.30\"\nrange_end = \"192.168.1.20\"",
                on,
                false,
                false
            )
            .contains("より大きい")
        );
        assert!(e(&format!("{DHCP}lease_secs = 10\n"), on, false, false).contains("lease_secs"));
        assert!(e(&format!("{DHCP}domain = \"a b\"\n"), on, false, false).contains("domain"));
        assert!(
            e(
                &format!("{DHCP}[[hosts]]\nmac = \"xx\"\naddress = \"192.168.1.5\"\n"),
                on,
                false,
                false
            )
            .contains("mac")
        );
        assert!(
            e(
                &format!("{DHCP}[[hosts]]\nmac = \"02:00:00:00:00:01\"\naddress = \"192.168.1.5\"\nname = \"a,b\"\n"),
                on,
                false,
                false
            )
            .contains("name")
        );
        assert!(
            e("enabled = false", None, false, true).contains("[lan_ipv6] enabled = true が要る")
        );
        // LAN のアドレスが無い
        let no_lan = LanServices::resolve(
            Some(dhcp(DHCP)),
            Some(dns("enabled = true")),
            None,
            None,
            None,
            false,
            false,
        );
        assert!(format!("{:#}", no_lan.unwrap_err()).contains("[lan] address が要る"));
        // 改行などで、別の指定を足せない
        let bad: Result<FileNtp, _> =
            toml::from_str("enabled = true\nservers = [\"a\\nallow all\"]");
        let r = LanServices::resolve(None, None, Some(bad.unwrap()), None, LAN, false, false);
        assert!(format!("{:#}", r.unwrap_err()).contains("[ntp] servers"));
    }
}
