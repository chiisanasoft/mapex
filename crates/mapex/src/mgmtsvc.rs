//! ログの転送（rsyslog）と SNMP（snmpd）の設定（設定の `[syslog]`・`[snmp]`。既定はどちらも無効）。
//!
//! - ログの転送：ディストリビューションの `rsyslog.service` をそのまま使う。`mapex net up` が設定の断片を置いて
//!   サービスを起動し直し、`net down` が消して起動し直す（`[ntp]` と同じ形）
//! - SNMP：ディストリビューションの `/etc/snmp/snmpd.conf` と `snmpd.service` は使わない。mapex が生成した設定だけを
//!   読む専用の unit（`mapex-snmpd.service`。`snmpd -C -c <生成した設定>`）で動かす（dnsmasq と同じ形）。
//!   既定の設定にある community `public` は効かない

use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;

use anyhow::{Context as _, anyhow, bail};
use serde::Deserialize;

pub const DEFAULT_RSYSLOG_FRAGMENT: &str = "/etc/rsyslog.d/60-mapex.conf";
pub const DEFAULT_RSYSLOG_RESTART: [&str; 3] = ["systemctl", "try-restart", "rsyslog.service"];
/// snmpd の設定を置くディレクトリ（unit の RuntimeDirectory）
pub const DEFAULT_SNMPD_DIR: &str = "/run/mapex-snmpd";

/// 読み出せる範囲（OID の部分木）。アドレスや経路の表（IP-MIB など）は入れない：SNMP v2c は暗号化されず、
/// 表には契約者固有の値（CE アドレス、共有 IPv4 アドレス）が入るため。
const SNMP_VIEW: [(&str, &str); 5] = [
    (".1.3.6.1.2.1.1", "system"),
    (".1.3.6.1.2.1.2", "interfaces（IF-MIB の ifTable）"),
    (".1.3.6.1.2.1.31", "ifMIB（IF-MIB の ifXTable）"),
    (".1.3.6.1.2.1.25", "host（HOST-RESOURCES-MIB）"),
    (".1.3.6.1.4.1.2021", "ucdavis（負荷、メモリー、ディスク）"),
];

/// syslog の優先度の名前（重いほうから）。
const LEVELS: [&str; 8] = [
    "emerg", "alert", "crit", "err", "warning", "notice", "info", "debug",
];

/// 設定ファイルの `[syslog]`。
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileSyslog {
    #[serde(default)]
    pub enabled: bool,
    /// 送り先のアドレス（UDP）
    pub server: Option<IpAddr>,
    /// 送り先のポート（既定 514）
    pub port: Option<u16>,
    /// この優先度以上を送る（既定 notice）
    pub min_level: Option<String>,
    /// 断片を置く場所（既定 /etc/rsyslog.d/60-mapex.conf）
    pub fragment: Option<PathBuf>,
    /// 断片を置いた後・消した後に実行するコマンド（既定は rsyslog.service の起動し直し。空なら実行しない）
    pub restart: Option<Vec<String>>,
}

/// 設定ファイルの `[snmp]`。
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileSnmp {
    #[serde(default)]
    pub enabled: bool,
    /// community（v2c、読み取り専用）
    pub community: Option<String>,
    /// 読み出し元（監視する機器のアドレスか、サブネット）。必須。LAN 側はルーター自身宛ての通信を制限していないので、
    /// 読み出し元は snmpd の設定で限定する
    #[serde(default)]
    pub allow_from: Vec<String>,
    /// 待ち受けるアドレス（UDP 161）。既定はルーターの LAN 側のアドレス。管理用の IF で受ける場合は、
    /// そのアドレスを足す
    #[serde(default)]
    pub listen: Vec<IpAddr>,
    /// 生成した設定を置くディレクトリ（既定 /run/mapex-snmpd。unit の RuntimeDirectory）
    pub dir: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Syslog {
    pub server: IpAddr,
    pub port: u16,
    pub min_level: String,
    pub fragment: PathBuf,
    pub restart: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snmp {
    pub community: String,
    /// 読み出し元（アドレス, 長さ）
    pub allow_from: Vec<(IpAddr, u8)>,
    pub listen: Vec<IpAddr>,
    pub dir: PathBuf,
}

fn restart_or(given: Option<Vec<String>>, default: [&str; 3]) -> Vec<String> {
    given.unwrap_or_else(|| default.iter().map(|s| s.to_string()).collect())
}

impl Syslog {
    pub fn resolve(file: FileSyslog) -> anyhow::Result<Option<Self>> {
        if !file.enabled {
            return Ok(None);
        }
        let server = file
            .server
            .ok_or_else(|| anyhow!("[syslog] server（送り先のアドレス）が無い"))?;
        let min_level = file.min_level.unwrap_or_else(|| "notice".into());
        if !LEVELS.contains(&min_level.as_str()) {
            bail!(
                "[syslog] min_level = \"{min_level}\" は使えない（{}）",
                LEVELS.join(" | ")
            );
        }
        let port = file.port.unwrap_or(514);
        if port == 0 {
            bail!("[syslog] port は 1 以上");
        }
        Ok(Some(Self {
            server,
            port,
            min_level,
            fragment: file
                .fragment
                .unwrap_or_else(|| DEFAULT_RSYSLOG_FRAGMENT.into()),
            restart: restart_or(file.restart, DEFAULT_RSYSLOG_RESTART),
        }))
    }

    /// rsyslog の設定の断片の内容。
    pub fn fragment_content(&self) -> String {
        format!(
            "# mapex が生成した設定（[syslog]）。mapex net up が置き、net down が消す\n\
             *.{} action(type=\"omfwd\" target=\"{}\" port=\"{}\" protocol=\"udp\")\n",
            self.min_level, self.server, self.port
        )
    }
}

impl Snmp {
    /// `lan` は、ルーターの LAN 側のアドレスと長さ。
    pub fn resolve(file: FileSnmp, lan: Option<(Ipv4Addr, u8)>) -> anyhow::Result<Option<Self>> {
        if !file.enabled {
            return Ok(None);
        }
        let community = file
            .community
            .ok_or_else(|| anyhow!("[snmp] community が無い"))?;
        // snmpd.conf の 1 語として書ける文字だけ
        if community.is_empty()
            || community.len() > 64
            || !community
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.:@+=".contains(c))
        {
            bail!("[snmp] community に使えない文字がある（英数字と -_.:@+= だけ。64 文字まで）");
        }
        if file.allow_from.is_empty() {
            bail!(
                "[snmp] allow_from（読み出し元。監視する機器のアドレスかサブネット）が無い。例：allow_from = [\"192.168.1.20\"]"
            );
        }
        let mut allow_from = Vec::new();
        for text in &file.allow_from {
            allow_from
                .push(parse_cidr(text).with_context(|| format!("[snmp] allow_from = \"{text}\""))?);
        }
        let mut listen = file.listen;
        if listen.is_empty() {
            let (addr, _) = lan.ok_or_else(|| {
                anyhow!("[snmp] listen が無い（[lan] address も無いので、既定を決められない）")
            })?;
            listen.push(IpAddr::V4(addr));
        }
        if listen.iter().any(|a| a.is_unspecified()) {
            // 全アドレスで待ち受けると、WAN 側のアドレスでも待ち受けることになる
            bail!("[snmp] listen に 0.0.0.0・:: は使えない（待ち受けるアドレスを書く）");
        }
        Ok(Some(Self {
            community,
            allow_from,
            listen,
            dir: file.dir.unwrap_or_else(|| DEFAULT_SNMPD_DIR.into()),
        }))
    }

    /// 生成する設定ファイルの場所。
    pub fn conf(&self) -> PathBuf {
        self.dir.join("snmpd.conf")
    }

    /// snmpd の設定の内容。snmpd は、このファイルだけを読む（`-C -c`）。community を含むので、権限 600 で置く
    /// （snmpd は、権限を落とす前に読む）。
    pub fn config_content(&self) -> String {
        let listen: Vec<String> = self
            .listen
            .iter()
            .map(|a| match a {
                IpAddr::V4(a) => format!("udp:{a}:161"),
                IpAddr::V6(a) => format!("udp6:[{a}]:161"),
            })
            .collect();
        let mut s = String::from(
            "# mapex が生成した設定（[snmp]）。mapex svc gen snmpd が書く。手で編集しない\n",
        );
        s.push_str(&format!("agentaddress {}\n", listen.join(",")));
        s.push_str("# 読み出せる範囲\n");
        for (oid, name) in SNMP_VIEW {
            // 行の途中にコメントを書くと、snmpd がマスクとして読んでエラーにする
            s.push_str(&format!("# {name}\nview mapex included {oid}\n"));
        }
        s.push_str("# 読み出し元ごとの community（v2c、読み取り専用）\n");
        for (addr, len) in &self.allow_from {
            let directive = if addr.is_ipv4() {
                "rocommunity"
            } else {
                "rocommunity6"
            };
            s.push_str(&format!(
                "{directive} {} {addr}/{len} -V mapex\n",
                self.community
            ));
        }
        s
    }

    /// 表示用の内容（community を伏せる）。
    pub fn config_masked(&self) -> String {
        self.config_content()
            .replace(&format!(" {} ", self.community), " <community> ")
    }

    /// 設定ファイルを書く（権限 600）。ディレクトリは、無ければ作る。
    pub fn generate(&self) -> anyhow::Result<PathBuf> {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("{} を作れない", self.dir.display()))?;
        let path = self.conf();
        let tmp = path.with_extension("tmp");
        let _ = std::fs::remove_file(&tmp);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("{} を作れない", tmp.display()))?;
        f.write_all(self.config_content().as_bytes())
            .with_context(|| format!("{} を書けない", tmp.display()))?;
        std::fs::rename(&tmp, &path)
            .with_context(|| format!("{} を置き換えられない", path.display()))?;
        Ok(path)
    }
}

fn parse_cidr(text: &str) -> anyhow::Result<(IpAddr, u8)> {
    let (addr, len) = match text.split_once('/') {
        Some((a, l)) => (a, Some(l)),
        None => (text, None),
    };
    let addr: IpAddr = addr.parse().context("アドレスを読めない")?;
    let max = if addr.is_ipv4() { 32 } else { 128 };
    let len = match len {
        Some(l) => l.parse().context("長さを読めない")?,
        None => max,
    };
    if len > max {
        bail!("長さは {max} 以下");
    }
    Ok((addr, len))
}

/// 記録の優先度（journald が読む、行の先頭の `<番号>`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Crit = 2,
    Warning = 4,
    Notice = 5,
}

/// systemd の下（標準出力が journald につながっている）なら、行の先頭に付ける優先度の印を返す。
/// それ以外（端末、testbed）では空。付けない行は、journald が info として記録する。
pub fn level_prefix(level: Level) -> &'static str {
    static UNDER_JOURNAL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let journal = *UNDER_JOURNAL.get_or_init(|| std::env::var_os("JOURNAL_STREAM").is_some());
    match (journal, level) {
        (false, _) => "",
        (true, Level::Crit) => "<2>",
        (true, Level::Warning) => "<4>",
        (true, Level::Notice) => "<5>",
    }
}

/// notice として記録する（回線の切り替え、プレフィックスの取得・変更・期限切れ、起動）。
/// 転送される行なので、契約者固有の値（プレフィックス、アドレス）を入れない。
#[macro_export]
macro_rules! notice {
    ($($arg:tt)*) => {
        println!("{}{}", $crate::mgmtsvc::level_prefix($crate::mgmtsvc::Level::Notice), format_args!($($arg)*))
    };
}

/// warning として記録する。
#[macro_export]
macro_rules! warning {
    ($($arg:tt)*) => {
        eprintln!("{}{}", $crate::mgmtsvc::level_prefix($crate::mgmtsvc::Level::Warning), format_args!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAN: Option<(Ipv4Addr, u8)> = Some((Ipv4Addr::new(192, 168, 1, 1), 24));

    fn syslog(text: &str) -> anyhow::Result<Option<Syslog>> {
        Syslog::resolve(toml::from_str(text).unwrap())
    }
    fn snmp(text: &str) -> anyhow::Result<Option<Snmp>> {
        Snmp::resolve(toml::from_str(text).unwrap(), LAN)
    }

    #[test]
    fn disabled_by_default() {
        assert_eq!(syslog("").unwrap(), None);
        assert_eq!(syslog("server = \"192.168.1.5\"").unwrap(), None);
        assert_eq!(snmp("").unwrap(), None);
        assert_eq!(snmp("community = \"x\"").unwrap(), None);
    }

    #[test]
    fn syslog_fragment() {
        let s = syslog("enabled = true\nserver = \"192.168.1.5\"")
            .unwrap()
            .unwrap();
        assert_eq!(s.fragment, PathBuf::from(DEFAULT_RSYSLOG_FRAGMENT));
        assert_eq!(s.restart, ["systemctl", "try-restart", "rsyslog.service"]);
        assert_eq!(
            s.fragment_content().lines().nth(1).unwrap(),
            "*.notice action(type=\"omfwd\" target=\"192.168.1.5\" port=\"514\" protocol=\"udp\")"
        );
        let s = syslog(
            "enabled = true\nserver = \"2001:db8::5\"\nport = 5514\nmin_level = \"warning\"\nfragment = \"/tmp/x.conf\"\nrestart = []",
        )
        .unwrap()
        .unwrap();
        assert!(s.restart.is_empty());
        assert_eq!(
            s.fragment_content().lines().nth(1).unwrap(),
            "*.warning action(type=\"omfwd\" target=\"2001:db8::5\" port=\"5514\" protocol=\"udp\")"
        );
        assert!(syslog("enabled = true").is_err());
        assert!(syslog("enabled = true\nserver = \"192.168.1.5\"\nmin_level = \"loud\"").is_err());
        assert!(syslog("enabled = true\nserver = \"192.168.1.5\"\nport = 0").is_err());
    }

    #[test]
    fn snmp_config() {
        // 既定：LAN のアドレスで待ち受ける。読み出し元は必須
        let s = snmp("enabled = true\ncommunity = \"test-comm\"\nallow_from = [\"192.168.1.20\"]")
            .unwrap()
            .unwrap();
        assert_eq!(s.conf(), PathBuf::from("/run/mapex-snmpd/snmpd.conf"));
        let text = s.config_content();
        let lines: Vec<&str> = text.lines().filter(|l| !l.starts_with('#')).collect();
        assert_eq!(lines[0], "agentaddress udp:192.168.1.1:161");
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.starts_with("view mapex included "))
                .count(),
            5
        );
        assert_eq!(
            *lines.last().unwrap(),
            "rocommunity test-comm 192.168.1.20/32 -V mapex"
        );
        // アドレスや経路の表（IP-MIB .1.3.6.1.2.1.4）は、読み出せる範囲に入れない
        assert!(!text.contains(".1.3.6.1.2.1.4 "));
        // 表示用は community を伏せる
        assert!(!s.config_masked().contains("test-comm"));
        assert!(
            s.config_masked()
                .contains("rocommunity <community> 192.168.1.20/32 -V mapex")
        );

        let s = snmp(
            "enabled = true\ncommunity = \"c1\"\nallow_from = [\"198.51.100.10\", \"192.168.1.0/28\", \"2001:db8:1::/64\"]\nlisten = [\"192.168.1.1\", \"198.51.100.1\", \"2001:db8:1::1\"]\ndir = \"/tmp/x\"",
        )
        .unwrap()
        .unwrap();
        assert_eq!(s.conf(), PathBuf::from("/tmp/x/snmpd.conf"));
        let text = s.config_content();
        let lines: Vec<&str> = text
            .lines()
            .filter(|l| l.starts_with("agentaddress") || l.starts_with("rocommunity"))
            .collect();
        assert_eq!(
            lines,
            [
                "agentaddress udp:192.168.1.1:161,udp:198.51.100.1:161,udp6:[2001:db8:1::1]:161",
                "rocommunity c1 198.51.100.10/32 -V mapex",
                "rocommunity c1 192.168.1.0/28 -V mapex",
                "rocommunity6 c1 2001:db8:1::/64 -V mapex",
            ]
        );
    }

    #[test]
    fn snmp_errors() {
        const OK: &str = "enabled = true\ncommunity = \"c\"\nallow_from = [\"192.168.1.20\"]";
        assert!(snmp(OK).is_ok());
        for text in [
            "enabled = true\nallow_from = [\"192.168.1.20\"]".to_string(),
            // 読み出し元（allow_from）は必須
            "enabled = true\ncommunity = \"c\"".to_string(),
            "enabled = true\ncommunity = \"c\"\nallow_from = []".to_string(),
            "enabled = true\ncommunity = \"\"\nallow_from = [\"192.168.1.20\"]".to_string(),
            "enabled = true\ncommunity = \"a b\"\nallow_from = [\"192.168.1.20\"]".to_string(),
            "enabled = true\ncommunity = \"a#b\"\nallow_from = [\"192.168.1.20\"]".to_string(),
            "enabled = true\ncommunity = \"c\"\nallow_from = [\"192.168.1.0/33\"]".to_string(),
            "enabled = true\ncommunity = \"c\"\nallow_from = [\"lan\"]".to_string(),
            format!("{OK}\nlisten = [\"0.0.0.0\"]"),
        ] {
            assert!(snmp(&text).is_err(), "{text}");
        }
        // LAN のアドレスが無ければ、listen の既定を決められない
        let file: FileSnmp = toml::from_str(OK).unwrap();
        assert!(Snmp::resolve(file, None).is_err());
        let file: FileSnmp = toml::from_str(&format!("{OK}\nlisten = [\"198.51.100.1\"]")).unwrap();
        assert!(Snmp::resolve(file, None).is_ok());
    }
}
