//! 管理画面の設定（`[console]`）と、mapex の設定ファイルの読み込み。
//!
//! `[console]` は、次の順に探す。
//! 1. mapex の設定ファイル（`/etc/mapex/mapex.toml`）の `[console]`
//! 2. 管理画面だけの設定ファイル（既定は `/etc/mapex/console.toml`）の `[console]`
//! 3. どちらにも無ければ、無効（`enabled = false`）
//!
//! `mapex run`・`mapex net` は `[console]` を読み飛ばすので、1 と 2 のどちらに書いてもよい。
//! 管理画面の側は、`[console]` を取り除いてから既存の読み込み（`config::FileConfig`）に渡す。
//! unit（`mapex-console.service`）は、両方のファイルを指定している。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context as _, anyhow, bail};
use serde::Deserialize;

use crate::config::{FileConfig, Settings, SettingsArgs, TUNNEL_IFACE};

pub const DEFAULT_CONFIG: &str = "/etc/mapex/mapex.toml";
pub const DEFAULT_CONSOLE_CONFIG: &str = "/etc/mapex/console.toml";
pub const DEFAULT_PORT: u16 = 8443;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConsole {
    enabled: Option<bool>,
    listen: Option<Vec<IpAddr>>,
    port: Option<u16>,
    hostnames: Option<Vec<String>>,
    check_ipv4: Option<Ipv4Addr>,
    check_ipv6: Option<Ipv6Addr>,
    check_name: Option<String>,
}

/// `[console]` の内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleConf {
    pub enabled: bool,
    /// 待ち受けるアドレス。空は、ルーターの LAN 側のアドレス
    pub listen: Vec<IpAddr>,
    pub port: u16,
    /// 画面を開くときに使ってよいホスト名（待ち受けるアドレスのほかに許可する名前）
    pub hostnames: Vec<String>,
    /// システム診断の疎通の確認の宛先（IPv4・IPv6）と、名前解決の確認に使う名前。無ければ既定値
    pub check_ipv4: Option<Ipv4Addr>,
    pub check_ipv6: Option<Ipv6Addr>,
    pub check_name: Option<String>,
    /// `[console]` を読んだファイル（どこにも無ければ None）
    pub source: Option<PathBuf>,
}

impl ConsoleConf {
    fn from_value(value: toml::Value, source: &Path) -> anyhow::Result<Self> {
        let file: FileConsole = value
            .try_into()
            .map_err(|e| anyhow!("{} の [console] を読めない: {e}", source.display()))?;
        let port = file.port.unwrap_or(DEFAULT_PORT);
        if port == 0 {
            bail!("[console] port に 0 は使えない");
        }
        let mut hostnames = Vec::new();
        for name in file.hostnames.unwrap_or_default() {
            let ok = !name.is_empty()
                && name.len() <= 253
                && name.split('.').all(|l| {
                    !l.is_empty()
                        && l.len() <= 63
                        && !l.starts_with('-')
                        && !l.ends_with('-')
                        && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                });
            if !ok {
                bail!("[console] hostnames の {name:?} はホスト名として読めない");
            }
            hostnames.push(name.to_ascii_lowercase());
        }
        if let Some(name) = &file.check_name
            && !matches!(
                super::diag::parse_target(name),
                Ok(super::diag::Target::Name(_))
            )
        {
            bail!("[console] check_name の {name:?} はホスト名として読めない");
        }
        Ok(Self {
            enabled: file.enabled.unwrap_or(false),
            listen: file.listen.unwrap_or_default(),
            port,
            hostnames,
            check_ipv4: file.check_ipv4,
            check_ipv6: file.check_ipv6,
            check_name: file.check_name,
            source: Some(source.to_path_buf()),
        })
    }

    fn disabled() -> Self {
        Self {
            enabled: false,
            listen: Vec::new(),
            port: DEFAULT_PORT,
            hostnames: Vec::new(),
            check_ipv4: None,
            check_ipv6: None,
            check_name: None,
            source: None,
        }
    }

    /// リクエストの Host（HTTP/2 では :authority）として受け付ける値の一覧（小文字）。
    /// 待ち受けるアドレスと、`hostnames` の名前。ほかの名前で届いたリクエストは拒否する
    /// （外部のサイトが、自分の名前をルーターのアドレスに解決させて画面を読む攻撃への対策）。
    pub fn allowed_hosts(&self, addrs: &[IpAddr]) -> Vec<String> {
        let mut hosts: Vec<String> = addrs
            .iter()
            .map(|a| match a {
                IpAddr::V4(a) => a.to_string(),
                IpAddr::V6(a) => format!("[{a}]"),
            })
            .chain(self.hostnames.iter().cloned())
            .collect();
        let with_port: Vec<String> = hosts.iter().map(|h| format!("{h}:{}", self.port)).collect();
        // ポートを省けるのは、443 のときだけ
        if self.port != 443 {
            hosts.clear();
        }
        hosts.extend(with_port);
        hosts
    }

    /// 待ち受けるアドレスを決める。全アドレス（0.0.0.0・::）と、WAN 側（WAN の IF・トンネル・予備の回線の IF）に
    /// 付いているアドレスは、設定のエラーにする。
    pub fn listen_addrs(&self, settings: &Settings) -> anyhow::Result<Vec<IpAddr>> {
        let addrs: Vec<IpAddr> = if self.listen.is_empty() {
            let (lan, _) = settings.lan_address.ok_or_else(|| {
                anyhow!("[console] listen が無く、[lan] address も無いので、待ち受けるアドレスを決められない")
            })?;
            vec![IpAddr::V4(lan)]
        } else {
            // IPv4 を埋め込んだ IPv6 の書き方（::ffff:0.0.0.0 など）は、IPv4 に直してから検査する
            self.listen.iter().map(IpAddr::to_canonical).collect()
        };
        let mut wan_side: Vec<(String, IpAddr)> = Vec::new();
        let ifaces = [Some(settings.wan_iface.as_str()), Some(TUNNEL_IFACE)]
            .into_iter()
            .flatten()
            .chain(settings.backup.as_ref().map(|b| b.iface.as_str()));
        for iface in ifaces {
            for addr in super::collect::iface_addrs(iface) {
                wan_side.push((iface.to_string(), addr.to_canonical()));
            }
        }
        for (i, addr) in addrs.iter().enumerate() {
            if addr.is_unspecified() {
                bail!(
                    "[console] listen に全アドレス（{addr}）は使えない（WAN 側に公開しないため）"
                );
            }
            if addr.is_multicast() {
                bail!("[console] listen の {addr} は待ち受けに使えない");
            }
            if let Some((iface, _)) = wan_side.iter().find(|(_, a)| a == addr) {
                bail!(
                    "[console] listen の {addr} は WAN 側の IF（{iface}）のアドレスなので使えない"
                );
            }
            if addrs[..i].contains(addr) {
                bail!("[console] listen に {addr} が 2 回ある");
            }
        }
        Ok(addrs)
    }
}

/// 読み込んだ設定の一式。
#[derive(Debug, Clone)]
pub struct Loaded {
    pub settings: Settings,
    pub console: ConsoleConf,
    /// mapex の設定ファイルの本文（ダウンロード用）
    pub text: String,
    /// `[interfaces]`（論理名 → 物理 IF 名）
    pub logical: Vec<(String, String)>,
    pub config_path: PathBuf,
    pub mtime: Option<SystemTime>,
}

pub fn mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// 設定ファイルを読む。
pub fn load(config_path: &Path, console_path: &Path) -> anyhow::Result<Loaded> {
    let text = std::fs::read_to_string(config_path)
        .with_context(|| format!("設定ファイル {} を開けない", config_path.display()))?;
    let (settings, console, logical) = parse(&text, config_path, console_path)?;
    Ok(Loaded {
        settings,
        console,
        text,
        logical,
        config_path: config_path.to_path_buf(),
        mtime: mtime(config_path),
    })
}

type Parsed = (Settings, ConsoleConf, Vec<(String, String)>);

pub fn parse(text: &str, config_path: &Path, console_path: &Path) -> anyhow::Result<Parsed> {
    let mut table: toml::Table = text
        .parse()
        .map_err(|e| anyhow!("設定ファイル {} を読めない: {e}", config_path.display()))?;
    let in_main = table.remove("console");
    let logical = table
        .get("interfaces")
        .and_then(|v| v.as_table())
        .map(|t| {
            t.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let file: FileConfig = toml::Value::Table(table)
        .try_into()
        .map_err(|e| anyhow!("設定ファイル {} を読めない: {e}", config_path.display()))?;
    let settings = Settings::resolve(Some(file), &SettingsArgs::default())
        .with_context(|| format!("設定ファイル {}", config_path.display()))?;
    let console = match in_main {
        Some(value) => ConsoleConf::from_value(value, config_path)?,
        None => match std::fs::read_to_string(console_path) {
            Ok(text) => {
                let mut table: toml::Table = text
                    .parse()
                    .map_err(|e| anyhow!("{} を読めない: {e}", console_path.display()))?;
                let value = table.remove("console");
                if let Some(key) = table.keys().next() {
                    bail!(
                        "{} に書けるのは [console] だけ（{key} は読めない）",
                        console_path.display()
                    );
                }
                match value {
                    Some(value) => ConsoleConf::from_value(value, console_path)?,
                    None => ConsoleConf::disabled(),
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => ConsoleConf::disabled(),
            Err(e) => {
                return Err(e).with_context(|| format!("{} を読めない", console_path.display()));
            }
        },
    };
    Ok((settings, console, logical))
}

const SECRET_KEYS: [&str; 6] = ["community", "password", "passwd", "secret", "token", "key"];
pub const MASK: &str = "********";

pub fn is_secret_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    SECRET_KEYS
        .iter()
        .any(|s| key == *s || key.ends_with(&format!("_{s}")))
}

fn mask_value(value: &mut toml::Value) {
    match value {
        toml::Value::Table(table) => {
            for (key, v) in table.iter_mut() {
                if is_secret_key(key) {
                    *v = toml::Value::String(MASK.to_string());
                } else {
                    mask_value(v);
                }
            }
        }
        toml::Value::Array(items) => items.iter_mut().for_each(mask_value),
        _ => {}
    }
}

/// ダウンロード用に、設定ファイルの秘密の値（community など）を伏せる。
/// TOML として読んで値を置き換え、書き出し直す（行単位の置き換えでは、ドット付きのキー・引用符付きのキー・
/// インラインの表・複数行の文字列で値が残るため）。コメントとキーの並びは残らない。
/// 読めない場合は、本文を返さない。
pub fn mask_secrets(text: &str) -> String {
    const HEAD: &str = "# 管理画面からダウンロードした設定。秘密の値（community など）は \"********\" に置き換えている。\n\
                        # コメントとキーの並びは、元のファイルと違う。\n\n";
    let mut value = match text.parse::<toml::Table>() {
        Ok(table) => toml::Value::Table(table),
        Err(_) => {
            return "# 設定ファイルを TOML として読めないため、内容を出力しない\n".to_string();
        }
    };
    mask_value(&mut value);
    match toml::to_string(&value) {
        Ok(body) => format!("{HEAD}{body}"),
        Err(_) => "# 設定ファイルを書き出せないため、内容を出力しない\n".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STUDY: &str = r#"
[interfaces]
wan0 = "wan0"
lan0 = "lan0"

[roles]
wan = "wan0"
lan = ["lan0"]

[map]
rule_ipv6 = "2001:db8::/40"
rule_ipv4 = "192.0.2.0/24"
ea_bits = 16
psid_offset = 4
br_address = "2001:db8:ffff::1"
prefix = "2001:db8:42:a700::/56"

[lan]
address = "192.168.1.1/24"
"#;

    fn parse_text(text: &str) -> anyhow::Result<Parsed> {
        parse(
            text,
            Path::new("/nonexistent/mapex.toml"),
            Path::new("/nonexistent/console.toml"),
        )
    }

    #[test]
    fn console_is_disabled_by_default() {
        let (settings, console, logical) = parse_text(STUDY).unwrap();
        assert!(!console.enabled);
        assert_eq!(console.port, DEFAULT_PORT);
        assert_eq!(console.source, None);
        assert_eq!(settings.lan_iface, "lan0");
        assert!(logical.contains(&("wan0".to_string(), "wan0".to_string())));
    }

    #[test]
    fn console_section_in_main_file_is_read_and_removed() {
        let text = format!(
            "{STUDY}\n[console]\nenabled = true\nlisten = [\"192.168.1.1\", \"198.51.100.1\"]\nport = 9443\n"
        );
        let (_, console, _) = parse_text(&text).unwrap();
        assert!(console.enabled);
        assert_eq!(console.port, 9443);
        assert_eq!(console.listen.len(), 2);
    }

    #[test]
    fn console_errors() {
        let e = |extra: &str| {
            format!(
                "{:#}",
                parse_text(&format!("{STUDY}\n{extra}")).unwrap_err()
            )
        };
        assert!(e("[console]\ntypo = 1\n").contains("typo"));
        assert!(e("[console]\nport = 0\n").contains("port"));
        assert!(e("[console]\nlisten = [\"not-an-address\"]\n").contains("console"));
        // ほかの節の誤りは、既存の読み込みと同じくエラーになる
        assert!(e("[typo]\nx = 1\n").contains("typo"));
    }

    #[test]
    fn allowed_hosts_are_listen_addresses_and_hostnames() {
        let (_, console, _) = parse(
            &format!("{STUDY}\n[console]\nhostnames = [\"Router.Home.Example\"]\n"),
            Path::new("mapex.toml"),
            Path::new("/nonexistent/console.toml"),
        )
        .unwrap();
        let addrs: Vec<IpAddr> = vec![
            "192.168.1.1".parse().unwrap(),
            "2001:db8::1".parse().unwrap(),
        ];
        assert_eq!(
            console.allowed_hosts(&addrs),
            [
                "192.168.1.1:8443",
                "[2001:db8::1]:8443",
                "router.home.example:8443"
            ]
        );
        for bad in ["a b", "-x.example", "", "a..b", "host:8443"] {
            assert!(
                parse(
                    &format!("{STUDY}\n[console]\nhostnames = [\"{bad}\"]\n"),
                    Path::new("mapex.toml"),
                    Path::new("/nonexistent/console.toml"),
                )
                .is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn listen_rejects_unspecified_and_defaults_to_lan() {
        let (settings, console, _) =
            parse_text(&format!("{STUDY}\n[console]\nenabled = true\n")).unwrap();
        assert_eq!(
            console.listen_addrs(&settings).unwrap(),
            vec!["192.168.1.1".parse::<IpAddr>().unwrap()]
        );
        for bad in [
            "0.0.0.0",
            "::",
            "224.0.0.1",
            "::ffff:0.0.0.0",
            "::ffff:224.0.0.1",
        ] {
            let (settings, console, _) = parse_text(&format!(
                "{STUDY}\n[console]\nenabled = true\nlisten = [\"{bad}\"]\n"
            ))
            .unwrap();
            assert!(console.listen_addrs(&settings).is_err(), "{bad}");
        }
        let (settings, console, _) = parse_text(&format!(
            "{STUDY}\n[console]\nlisten = [\"192.168.1.1\", \"192.168.1.1\"]\n"
        ))
        .unwrap();
        assert!(console.listen_addrs(&settings).is_err());
    }

    #[test]
    fn secrets_are_masked_in_download() {
        // 行単位の置き換えでは残る書き方：ドット付きのキー、引用符付きのキー、インラインの表、複数行の文字列、配列の中の表
        let text = r#"
snmp.community = "real-1"
[a]
"community" = "real-2"
inline = { api_token = "real-3", keep = "shown" }
password = """
real-4
"""
Admin_Password = "real-5"
keyboard = 1
[[b]]
secret = ["real-6"]
allow_from = ["192.0.2.1"]
"#;
        let masked = mask_secrets(text);
        for n in 1..=6 {
            assert!(!masked.contains(&format!("real-{n}")), "real-{n}: {masked}");
        }
        let table: toml::Table = masked.parse().unwrap();
        assert_eq!(table["snmp"]["community"].as_str(), Some(MASK));
        assert_eq!(table["a"]["inline"]["keep"].as_str(), Some("shown"));
        assert_eq!(table["a"]["keyboard"].as_integer(), Some(1));
        assert_eq!(table["b"][0]["allow_from"][0].as_str(), Some("192.0.2.1"));
        // 読めない本文は出さない
        assert!(!mask_secrets("community = \"real-7\"\n[broken").contains("real-7"));
    }
}
