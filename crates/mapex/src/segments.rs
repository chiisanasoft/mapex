//! 家の LAN 以外の LAN 側のセグメント、静的経路、セグメント間の許可（設定の `[[segments]]`・`[[routes]]`・
//! `[[forward_rules]]`）。
//!
//! - セグメントは、物理ポート 1 つと IPv4 のネットワーク 1 つ。家の LAN（`[lan]`）は従来どおりで、名前は `lan`
//! - セグメント間の転送は通常経路（Linux の転送）で行い、nftables の forward で制限する。既定は破棄で、
//!   `[[forward_rules]]` に許可を書く。応答（established・related）は常に通す
//! - インターネット（MAP-E の IPv4）へ出るかどうかは、セグメントごとに決める（`internet`）。出る場合、
//!   `lan_ingress` をそのポートにも載せる（`xdp`）か、通常経路（残したポートだけ）で転送する
//! - `[[segments]]` が 1 つも無ければ、何も変わらない
//!
//! サービス（DHCP・DNS・RA・NTP）と IPv6 は、家の LAN だけ。

use std::net::Ipv4Addr;

use anyhow::{anyhow, bail};
use mapex_core::Ipv4Prefix;
use serde::Deserialize;

/// 家の LAN を指す名前（`[[forward_rules]]` の `from`・`to`）。
pub const LAN_NAME: &str = "lan";

/// `[[segments]]`
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileSegment {
    name: String,
    /// `[interfaces]` の論理名、または IF 名
    iface: String,
    /// ルーターのアドレスとプレフィックス長（例：198.51.100.1/30）
    address: String,
    /// インターネット（MAP-E の IPv4）へ出すか（既定は true）
    internet: Option<bool>,
    /// `lan_ingress` を載せるか（既定は `internet` と同じ。`[datapath] mode = "fallback"` では使わない）
    xdp: Option<bool>,
    /// ルーター自身宛ての通信：restricted（ping と応答だけ。既定）| open（家の LAN と同じで、制限しない）
    input: Option<String>,
    /// このセグメントへ提供する、ルーター自身のサービス：dns（DNS の中継。`[dns]` が要る）、ntp（時刻。`[ntp]` が要る）。
    /// 既定は無し。指定したサービスは、input = "restricted" でも通し、dnsmasq・chrony がこの IF でも待ち受ける
    services: Option<Vec<String>>,
}

/// `[[routes]]`
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileRoute {
    /// 宛先のネットワーク
    to: String,
    /// 次の中継先。家の LAN か、セグメントの中のアドレス
    via: String,
}

/// `[[forward_rules]]`
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileForwardRule {
    from: String,
    to: String,
    /// 送信元（アドレスまたはネットワーク。省略で全部）
    src: Option<String>,
    /// 宛先（同上）
    dst: Option<String>,
    /// tcp | udp | icmp（省略で全部）
    proto: Option<String>,
    /// 宛先ポート（tcp・udp のとき。省略で全ポート）
    dport: Option<Vec<u16>>,
    /// accept（既定）| drop
    action: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub name: String,
    /// 物理 IF 名
    pub iface: String,
    pub address: Ipv4Addr,
    pub prefix_len: u8,
    pub internet: bool,
    pub xdp: bool,
    pub input_open: bool,
    /// DNS の中継を、このセグメントへ提供する
    pub dns: bool,
    /// 時刻（NTP）を、このセグメントへ提供する
    pub ntp: bool,
}

impl Segment {
    pub fn network(&self) -> Ipv4Prefix {
        network_of(self.address, self.prefix_len)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub to: Ipv4Prefix,
    pub via: Ipv4Addr,
    /// 中継先がある IF（物理 IF 名）
    pub iface: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleProto {
    Tcp,
    Udp,
    Icmp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardRule {
    pub from_iface: String,
    pub to_iface: String,
    pub src: Option<Ipv4Prefix>,
    pub dst: Option<Ipv4Prefix>,
    pub proto: Option<RuleProto>,
    pub dports: Vec<u16>,
    pub accept: bool,
}

impl ForwardRule {
    /// nftables の規則 1 行（IPv4 だけに一致する）。
    pub fn nft(&self) -> String {
        let mut s = format!(
            "iifname \"{}\" oifname \"{}\" meta nfproto ipv4",
            self.from_iface, self.to_iface
        );
        if let Some(p) = &self.src {
            s.push_str(&format!(" ip saddr {}", prefix_text(p)));
        }
        if let Some(p) = &self.dst {
            s.push_str(&format!(" ip daddr {}", prefix_text(p)));
        }
        let name = match self.proto {
            Some(RuleProto::Tcp) => Some("tcp"),
            Some(RuleProto::Udp) => Some("udp"),
            Some(RuleProto::Icmp) => Some("icmp"),
            None => None,
        };
        match (name, self.dports.is_empty()) {
            (Some(name), false) => {
                let ports: Vec<String> = self.dports.iter().map(u16::to_string).collect();
                s.push_str(&format!(" {name} dport {{ {} }}", ports.join(", ")));
            }
            (Some(name), true) => s.push_str(&format!(" meta l4proto {name}")),
            (None, _) => {}
        }
        s.push_str(if self.accept {
            " accept"
        } else {
            " counter name segment_dropped drop"
        });
        s
    }
}

/// 検査済みの、セグメント・静的経路・セグメント間の許可。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Segments {
    pub segments: Vec<Segment>,
    pub routes: Vec<Route>,
    pub rules: Vec<ForwardRule>,
}

pub(crate) fn network_of(addr: Ipv4Addr, len: u8) -> Ipv4Prefix {
    let mask = if len == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(len))
    };
    Ipv4Prefix::new(Ipv4Addr::from(u32::from(addr) & mask), len)
        .expect("下位のビットを落としたので、エラーにならない")
}

fn prefix_text(p: &Ipv4Prefix) -> String {
    if p.len() == 32 {
        p.addr().to_string()
    } else {
        format!("{}/{}", p.addr(), p.len())
    }
}

fn contains(net: &Ipv4Prefix, addr: Ipv4Addr) -> bool {
    network_of(addr, net.len()) == *net
}

pub(crate) fn overlaps(a: &Ipv4Prefix, b: &Ipv4Prefix) -> bool {
    let len = a.len().min(b.len());
    network_of(a.addr(), len) == network_of(b.addr(), len)
}

/// アドレス（/32 として扱う）またはネットワークを読む。
fn parse_addr_or_net(key: &str, value: &str) -> anyhow::Result<Ipv4Prefix> {
    if let Ok(a) = value.parse::<Ipv4Addr>() {
        return Ok(network_of(a, 32));
    }
    value.parse::<Ipv4Prefix>().map_err(|e| {
        anyhow!("{key} = \"{value}\" を読めない（アドレス、またはネットワーク。例：198.51.100.0/25）：{e}")
    })
}

fn check_name(key: &str, value: &str) -> anyhow::Result<()> {
    if value.is_empty()
        || value.len() > 32
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("{key} = \"{value}\" は使えない（英数字と - _ だけ、32 文字まで）");
    }
    Ok(())
}

/// [`Segments::resolve`] に渡す、ほかの設定の値。
pub struct Context<'a> {
    pub wan_iface: &'a str,
    pub lan_iface: &'a str,
    pub mgmt_ifaces: &'a [String],
    /// 家の LAN のアドレス（`[lan] address`）
    pub lan_address: Option<(Ipv4Addr, u8)>,
    /// `[datapath] mode = "xdp"` か
    pub xdp: bool,
}

impl Segments {
    /// 値を検査して決める。`physical` は、論理名から物理 IF 名を引く（無ければ None）。
    pub fn resolve(
        segments: Vec<FileSegment>,
        routes: Vec<FileRoute>,
        rules: Vec<FileForwardRule>,
        ctx: &Context<'_>,
        physical: impl Fn(&str) -> Option<String>,
        check_ifname: impl Fn(&str, &str) -> anyhow::Result<()>,
    ) -> anyhow::Result<Self> {
        let lan_net = ctx.lan_address.map(|(a, l)| network_of(a, l));
        let mut out = Self::default();

        for (i, f) in segments.into_iter().enumerate() {
            let at = format!("[[segments]] の {} 番目", i + 1);
            check_name(&format!("{at} name"), &f.name)?;
            if f.name == LAN_NAME || f.name == "wan" {
                bail!("{at} name = \"{}\" は使えない（予約された名前）", f.name);
            }
            if out.segments.iter().any(|s| s.name == f.name) {
                bail!("{at} name = \"{}\" が重複している", f.name);
            }
            let iface = physical(&f.iface).unwrap_or_else(|| f.iface.clone());
            check_ifname(&format!("{at} iface"), &iface)?;
            if iface == ctx.wan_iface || iface == ctx.lan_iface || ctx.mgmt_ifaces.contains(&iface)
            {
                bail!(
                    "{at} iface = \"{}\" は、WAN・家の LAN・管理用の IF と同じ（{iface}）",
                    f.iface
                );
            }
            if out.segments.iter().any(|s| s.iface == iface) {
                bail!("{at} iface = \"{}\" が、ほかのセグメントと同じ", f.iface);
            }
            let (address, prefix_len) =
                crate::config::parse_host_cidr(&format!("{at} address"), &f.address)?;
            let net = network_of(address, prefix_len);
            if let Some(l) = &lan_net
                && overlaps(l, &net)
            {
                bail!(
                    "{at} address = \"{}\" が、家の LAN のネットワークと重なる",
                    f.address
                );
            }
            if let Some(o) = out.segments.iter().find(|s| overlaps(&s.network(), &net)) {
                bail!(
                    "{at} address = \"{}\" が、セグメント {} のネットワークと重なる",
                    f.address,
                    o.name
                );
            }
            let internet = f.internet.unwrap_or(true);
            let xdp = f.xdp.unwrap_or(internet) && ctx.xdp;
            if f.xdp == Some(true) && !internet {
                bail!("{at}：internet = false のセグメントに xdp = true は指定できない");
            }
            let input_open = match f.input.as_deref() {
                None | Some("restricted") => false,
                Some("open") => true,
                Some(other) => bail!("{at} input = \"{other}\" は使えない（restricted | open）"),
            };
            let (mut dns, mut ntp) = (false, false);
            for sv in f.services.iter().flatten() {
                match sv.as_str() {
                    "dns" => dns = true,
                    "ntp" => ntp = true,
                    other => bail!("{at} services の \"{other}\" は使えない（dns | ntp）"),
                }
            }
            out.segments.push(Segment {
                name: f.name,
                iface,
                address,
                prefix_len,
                internet,
                xdp,
                input_open,
                dns,
                ntp,
            });
        }

        for (i, f) in routes.into_iter().enumerate() {
            let at = format!("[[routes]] の {} 番目", i + 1);
            let to: Ipv4Prefix = f.to.parse().map_err(|e| {
                anyhow!(
                    "{at} to = \"{}\" を読めない（例：198.51.100.128/25）：{e}",
                    f.to
                )
            })?;
            if to.is_empty() {
                bail!("{at} to に既定の経路（/0）は指定できない");
            }
            let via: Ipv4Addr = f
                .via
                .parse()
                .map_err(|_| anyhow!("{at} via = \"{}\" を読めない（IPv4 アドレス）", f.via))?;
            // 中継先がある IF：家の LAN か、セグメント
            let iface = if let Some((addr, _)) = ctx.lan_address
                && let Some(l) = &lan_net
                && contains(l, via)
            {
                if via == addr {
                    bail!("{at} via = \"{via}\" は、ルーター自身のアドレス");
                }
                ctx.lan_iface.to_string()
            } else if let Some(s) = out.segments.iter().find(|s| contains(&s.network(), via)) {
                if via == s.address {
                    bail!("{at} via = \"{via}\" は、ルーター自身のアドレス");
                }
                s.iface.clone()
            } else {
                bail!("{at} via = \"{via}\" が、家の LAN にもセグメントにも入っていない");
            };
            if out.routes.iter().any(|r| r.to == to) {
                bail!("{at} to = \"{}\" が重複している", f.to);
            }
            out.routes.push(Route { to, via, iface });
        }

        if !rules.is_empty() && out.segments.is_empty() {
            bail!("[[forward_rules]] は、[[segments]] があるときだけ使える");
        }
        for (i, f) in rules.into_iter().enumerate() {
            let at = format!("[[forward_rules]] の {} 番目", i + 1);
            let iface_of = |key: &str, name: &str| -> anyhow::Result<String> {
                if name == LAN_NAME {
                    return Ok(ctx.lan_iface.to_string());
                }
                out.segments
                    .iter()
                    .find(|s| s.name == name)
                    .map(|s| s.iface.clone())
                    .ok_or_else(|| {
                        anyhow!("{at} {key} = \"{name}\" というセグメントは無い（lan、または [[segments]] の name）")
                    })
            };
            let from_iface = iface_of("from", &f.from)?;
            let to_iface = iface_of("to", &f.to)?;
            if from_iface == to_iface {
                bail!("{at}：from と to が同じセグメント（{}）", f.from);
            }
            let src = f
                .src
                .as_deref()
                .map(|s| parse_addr_or_net(&format!("{at} src"), s))
                .transpose()?;
            let dst = f
                .dst
                .as_deref()
                .map(|s| parse_addr_or_net(&format!("{at} dst"), s))
                .transpose()?;
            let proto = match f.proto.as_deref() {
                None => None,
                Some("tcp") => Some(RuleProto::Tcp),
                Some("udp") => Some(RuleProto::Udp),
                Some("icmp") => Some(RuleProto::Icmp),
                Some(other) => bail!("{at} proto = \"{other}\" は使えない（tcp | udp | icmp）"),
            };
            let dports = f.dport.unwrap_or_default();
            if !dports.is_empty() && !matches!(proto, Some(RuleProto::Tcp | RuleProto::Udp)) {
                bail!("{at}：dport は、proto が tcp か udp のときだけ指定できる");
            }
            if dports.contains(&0) {
                bail!("{at} dport に 0 は指定できない");
            }
            let accept = match f.action.as_deref() {
                None | Some("accept") => true,
                Some("drop") => false,
                Some(other) => bail!("{at} action = \"{other}\" は使えない（accept | drop）"),
            };
            out.rules.push(ForwardRule {
                from_iface,
                to_iface,
                src,
                dst,
                proto,
                dports,
                accept,
            });
        }
        Ok(out)
    }

    /// NAT せずに通常経路へ渡す宛先に加えるもの（セグメントのネットワークと、静的経路の宛先）。
    pub fn local_prefixes(&self) -> Vec<Ipv4Prefix> {
        let mut v: Vec<Ipv4Prefix> = self.segments.iter().map(Segment::network).collect();
        for r in &self.routes {
            if !v.contains(&r.to) {
                v.push(r.to);
            }
        }
        v
    }

    /// `lan_ingress` を載せるセグメントの IF。
    pub fn xdp_ifaces(&self) -> impl Iterator<Item = &str> {
        self.segments
            .iter()
            .filter(|s| s.xdp)
            .map(|s| s.iface.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAN: Option<(Ipv4Addr, u8)> = Some((Ipv4Addr::new(192, 168, 1, 1), 24));

    #[derive(Deserialize, Default)]
    struct File {
        #[serde(default)]
        segments: Vec<FileSegment>,
        #[serde(default)]
        routes: Vec<FileRoute>,
        #[serde(default)]
        forward_rules: Vec<FileForwardRule>,
    }

    fn resolve_with(text: &str, xdp: bool) -> anyhow::Result<Segments> {
        let f: File = toml::from_str(text).unwrap();
        let mgmt = vec!["mgmt0".to_string()];
        let ctx = Context {
            wan_iface: "wan0",
            lan_iface: "lan0",
            mgmt_ifaces: &mgmt,
            lan_address: LAN,
            xdp,
        };
        Segments::resolve(
            f.segments,
            f.routes,
            f.forward_rules,
            &ctx,
            |l| (l == "transit0").then(|| "enp2s0".to_string()),
            |_, _| Ok(()),
        )
    }
    fn resolve(text: &str) -> anyhow::Result<Segments> {
        resolve_with(text, true)
    }
    fn err(text: &str) -> String {
        format!("{:#}", resolve(text).unwrap_err())
    }

    const SEG: &str =
        "[[segments]]\nname = \"transit\"\niface = \"transit0\"\naddress = \"198.51.100.1/30\"\n";

    #[test]
    fn empty_by_default() {
        let s = resolve("").unwrap();
        assert!(s.segments.is_empty() && s.routes.is_empty() && s.rules.is_empty());
        assert!(s.local_prefixes().is_empty());
        assert_eq!(s.xdp_ifaces().count(), 0);
    }

    #[test]
    fn segment_defaults_and_options() {
        let s = resolve(SEG).unwrap();
        assert_eq!(
            s.segments,
            [Segment {
                name: "transit".into(),
                iface: "enp2s0".into(),
                address: Ipv4Addr::new(198, 51, 100, 1),
                prefix_len: 30,
                internet: true,
                xdp: true,
                input_open: false,
                dns: false,
                ntp: false,
            }]
        );
        assert_eq!(s.segments[0].network(), "198.51.100.0/30".parse().unwrap());
        assert_eq!(s.xdp_ifaces().collect::<Vec<_>>(), ["enp2s0"]);
        // 論理名に無ければ、IF 名として扱う
        let s = resolve(&SEG.replace("transit0", "eth9")).unwrap();
        assert_eq!(s.segments[0].iface, "eth9");
        // internet = false なら XDP も載せない。fallback でも載せない
        let s = resolve(&format!("{SEG}internet = false\ninput = \"open\"\n")).unwrap();
        assert!(!s.segments[0].internet && !s.segments[0].xdp && s.segments[0].input_open);
        assert!(!resolve_with(SEG, false).unwrap().segments[0].xdp);
        let s = resolve(&format!("{SEG}xdp = false\n")).unwrap();
        assert!(s.segments[0].internet && !s.segments[0].xdp);
    }

    #[test]
    fn segment_errors() {
        assert!(err(&SEG.replace("\"transit\"", "\"lan\"")).contains("予約"));
        assert!(err(&format!("{SEG}{SEG}")).contains("重複"));
        assert!(err(&SEG.replace("transit0", "lan0")).contains("WAN・家の LAN・管理用"));
        assert!(err(&SEG.replace("transit0", "mgmt0")).contains("WAN・家の LAN・管理用"));
        assert!(err(&SEG.replace("198.51.100.1/30", "192.168.1.129/25")).contains("家の LAN"));
        assert!(
            err(&SEG.replace("198.51.100.1/30", "198.51.100.0/30"))
                .contains("ネットワークアドレス")
        );
        assert!(err(&format!("{SEG}internet = false\nxdp = true\n")).contains("xdp = true"));
        assert!(err(&format!("{SEG}input = \"any\"\n")).contains("restricted | open"));
        let two = format!(
            "{SEG}[[segments]]\nname = \"b\"\niface = \"eth8\"\naddress = \"198.51.100.2/24\"\n"
        );
        assert!(err(&two).contains("セグメント transit のネットワークと重なる"));
        let same_if = format!(
            "{SEG}[[segments]]\nname = \"b\"\niface = \"enp2s0\"\naddress = \"203.0.113.1/24\"\n"
        );
        assert!(err(&same_if).contains("ほかのセグメントと同じ"));
    }

    #[test]
    fn routes() {
        let text = format!(
            "{SEG}[[routes]]\nto = \"198.51.100.128/25\"\nvia = \"198.51.100.2\"\n[[routes]]\nto = \"203.0.113.0/24\"\nvia = \"192.168.1.254\"\n"
        );
        let s = resolve(&text).unwrap();
        assert_eq!(s.routes[0].iface, "enp2s0");
        assert_eq!(s.routes[1].iface, "lan0");
        assert_eq!(
            s.local_prefixes(),
            [
                "198.51.100.0/30".parse().unwrap(),
                "198.51.100.128/25".parse().unwrap(),
                "203.0.113.0/24".parse().unwrap()
            ]
        );
        let r = |to: &str, via: &str| {
            err(&format!(
                "{SEG}[[routes]]\nto = \"{to}\"\nvia = \"{via}\"\n"
            ))
        };
        assert!(r("198.51.100.128/25", "198.51.100.1").contains("ルーター自身"));
        assert!(r("198.51.100.128/25", "192.168.1.1").contains("ルーター自身"));
        assert!(r("198.51.100.128/25", "203.0.113.9").contains("入っていない"));
        assert!(r("0.0.0.0/0", "198.51.100.2").contains("既定の経路"));
        assert!(r("198.51.100.129/25", "198.51.100.2").contains("読めない"));
        let dup = format!(
            "{SEG}[[routes]]\nto = \"203.0.113.0/24\"\nvia = \"198.51.100.2\"\n[[routes]]\nto = \"203.0.113.0/24\"\nvia = \"192.168.1.254\"\n"
        );
        assert!(err(&dup).contains("重複"));
    }

    #[test]
    fn forward_rules_to_nft() {
        let text = format!(
            "{SEG}
[[forward_rules]]
from = \"transit\"
to = \"lan\"
src = \"198.51.100.130\"
dst = \"192.168.1.0/28\"
proto = \"tcp\"
dport = [22, 443]
[[forward_rules]]
from = \"lan\"
to = \"transit\"
proto = \"icmp\"
[[forward_rules]]
from = \"lan\"
to = \"transit\"
dst = \"198.51.100.128/25\"
action = \"drop\"
[[forward_rules]]
from = \"lan\"
to = \"transit\"
proto = \"udp\"
"
        );
        let s = resolve(&text).unwrap();
        let lines: Vec<String> = s.rules.iter().map(ForwardRule::nft).collect();
        assert_eq!(
            lines,
            [
                "iifname \"enp2s0\" oifname \"lan0\" meta nfproto ipv4 ip saddr 198.51.100.130 ip daddr 192.168.1.0/28 tcp dport { 22, 443 } accept",
                "iifname \"lan0\" oifname \"enp2s0\" meta nfproto ipv4 meta l4proto icmp accept",
                "iifname \"lan0\" oifname \"enp2s0\" meta nfproto ipv4 ip daddr 198.51.100.128/25 counter name segment_dropped drop",
                "iifname \"lan0\" oifname \"enp2s0\" meta nfproto ipv4 meta l4proto udp accept",
            ]
        );
    }

    #[test]
    fn forward_rule_errors() {
        let r = |body: &str| err(&format!("{SEG}[[forward_rules]]\n{body}"));
        assert!(
            err("[[forward_rules]]\nfrom = \"lan\"\nto = \"x\"\n")
                .contains("[[segments]] があるとき")
        );
        assert!(r("from = \"lan\"\nto = \"nosuch\"\n").contains("セグメントは無い"));
        assert!(r("from = \"lan\"\nto = \"lan\"\n").contains("同じセグメント"));
        assert!(
            r("from = \"lan\"\nto = \"transit\"\nproto = \"gre\"\n").contains("tcp | udp | icmp")
        );
        assert!(r("from = \"lan\"\nto = \"transit\"\ndport = [22]\n").contains("dport は"));
        assert!(
            r("from = \"lan\"\nto = \"transit\"\nproto = \"icmp\"\ndport = [22]\n")
                .contains("dport は")
        );
        assert!(
            r("from = \"lan\"\nto = \"transit\"\nproto = \"tcp\"\ndport = [0]\n").contains("0 は")
        );
        assert!(r("from = \"lan\"\nto = \"transit\"\nsrc = \"x\"\n").contains("読めない"));
        assert!(
            r("from = \"lan\"\nto = \"transit\"\naction = \"reject\"\n").contains("accept | drop")
        );
    }
}
