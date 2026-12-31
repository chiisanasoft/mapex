//! 受け取ったプレフィックス（DHCPv6-PD）の受け渡し。
//!
//! DHCPv6 のクライアント（dhcpcd）のフックが `mapex prefix hook` を実行し、結果を状態ファイルに書く。
//! 動いている `mapex run` は状態ファイルを定期的に読み、変わっていれば設定を更新する。
//!
//! 状態ファイルにはプレフィックス（契約者固有の値）が入るので、権限は 600 にする。

use std::io::Write as _;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use std::net::Ipv6Addr;

use anyhow::{Context as _, anyhow, bail};
use mapex_core::Ipv6Prefix;

/// 状態ファイルの既定の場所。
pub const DEFAULT_STATE: &str = "/run/mapex/prefix";

/// 受け取ったプレフィックスと、その期限。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    pub prefix: Ipv6Prefix,
    /// 有効期間の終わり（UNIX 時刻、秒）。None は期限なし（手動で設定した場合）
    pub expires: Option<u64>,
    /// DHCPv6 で受け取った DNS サーバー（オプション 23）。受け取っていなければ空。
    /// 現在は記録するだけで、使っていない（LAN 側への DNS の通知を実装するときに使う）
    pub dns: Vec<Ipv6Addr>,
}

impl Lease {
    pub fn is_valid(&self, now: u64) -> bool {
        self.expires.is_none_or(|e| now < e)
    }

    fn format(&self) -> String {
        let mut out = format!("prefix={}\n", self.prefix);
        if let Some(e) = self.expires {
            out.push_str(&format!("expires={e}\n"));
        }
        if !self.dns.is_empty() {
            let list: Vec<String> = self.dns.iter().map(|a| a.to_string()).collect();
            out.push_str(&format!("dns={}\n", list.join(" ")));
        }
        out
    }

    fn parse(text: &str) -> anyhow::Result<Self> {
        let (mut prefix, mut expires, mut dns) = (None, None, Vec::new());
        for line in text.lines() {
            match line.split_once('=') {
                Some(("prefix", v)) => {
                    prefix = Some(
                        v.parse::<Ipv6Prefix>()
                            .map_err(|e| anyhow!("prefix を読めない: {e}"))?,
                    )
                }
                Some(("expires", v)) => {
                    expires = Some(v.parse::<u64>().context("expires を読めない")?)
                }
                Some(("dns", v)) => {
                    dns = v
                        .split_whitespace()
                        .map(|a| a.parse::<Ipv6Addr>())
                        .collect::<Result<_, _>>()
                        .context("dns を読めない")?
                }
                _ => {}
            }
        }
        Ok(Lease {
            prefix: prefix.ok_or_else(|| anyhow!("prefix の行が無い"))?,
            expires,
            dns,
        })
    }
}

/// 現在の UNIX 時刻（秒）。
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 状態ファイルを読む。ファイルが無ければ None。
pub fn read(path: &Path) -> anyhow::Result<Option<Lease>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Lease::parse(&text)
            .map(Some)
            .with_context(|| format!("プレフィックスの状態ファイル {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e)
            .with_context(|| format!("プレフィックスの状態ファイル {} を読めない", path.display())),
    }
}

/// 有効なプレフィックスを読む。ファイルが無い・期限切れは None。
pub fn read_valid(path: &Path) -> anyhow::Result<Option<Ipv6Prefix>> {
    Ok(read(path)?.filter(|l| l.is_valid(now())).map(|l| l.prefix))
}

/// 状態ファイルを書く（一時ファイルに書いてから置き換える。権限は 600）。
pub fn write(path: &Path, lease: &Lease) -> anyhow::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("{} を作れない", dir.display()))?;
    }
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("{} を作れない", tmp.display()))?;
    f.write_all(lease.format().as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
        .with_context(|| format!("{} を置き換えられない", path.display()))?;
    Ok(())
}

/// 状態ファイルを消す。無ければ何もしない。
pub fn clear(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("{} を消せない", path.display())),
    }
}

/// dhcpcd がフックに渡す環境変数から、DHCPv6 で受け取った DNS サーバー（`new_dhcp6_name_servers`。
/// 空白区切り）を読む。変数が無ければ空。アドレスとして読めない項目は捨てる（DNS の値の不備で、
/// プレフィックスの設定を止めないため）。
pub fn hook_dns(env: impl Fn(&str) -> Option<String>) -> Vec<Ipv6Addr> {
    env("new_dhcp6_name_servers")
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|a| a.parse().ok())
        .collect()
}

/// フックが行うこと。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookAction {
    /// プレフィックスを受け取った・更新した。2 つ目は有効期間（秒）
    Set(Ipv6Prefix, u32),
    /// プレフィックスが使えなくなった
    Clear,
    /// 何もしない（プレフィックスに関係しない通知）
    Ignore,
}

/// `EXPIRE6` の通知を受けても、状態ファイルの期限までの残りがこの秒数を超えていれば、プレフィックスを消さない。
/// 期限どおりの `EXPIRE6`（残りがほぼ 0）と、期限の前の `EXPIRE6`（リンク断など）を分けるための幅。
pub const EXPIRE_KEEP_SLACK_SECS: u64 = 5;

/// `EXPIRE6` の通知で、プレフィックスを期限まで保持するか。保持する場合は、期限までの残りの秒数を返す。
///
/// dhcpcd（10.0.6 で確認）は、リンクが落ちる（carrier lost）と、`NOCARRIER` に続けて `EXPIRE6` を通知し、
/// リンクが戻ってから取得し直す（REBIND。応答が無ければ、もう一度 `EXPIRE6` を通知して SOLICIT）。
/// `mapex run` の起動し直し（XDP の載せ直し）では WAN のリンクが数秒〜十数秒落ちるので、この `EXPIRE6` で
/// プレフィックスを消すと、取得し直すまで転送が止まる。受け取ったプレフィックスは、有効期間が切れるまでは
/// 使えるので、期限（状態ファイルの expires）までは保持する。期限は `mapex run` が扱う。
/// 期限の無い状態ファイル（`mapex prefix set` で期限を付けなかった場合）と、ファイルが無い場合は、保持しない。
pub fn keep_on_expire(lease: Option<&Lease>, now: u64) -> Option<u64> {
    let remaining = lease?.expires?.checked_sub(now)?;
    (remaining > EXPIRE_KEEP_SLACK_SECS).then_some(remaining)
}

/// dhcpcd がフックに渡す環境変数から、行うことを決める。
///
/// - `BOUND6`・`RENEW6`・`REBIND6`・`REBOOT6`：`new_dhcp6_ia_pd1_prefix<N>` のうち、有効期間が 0 でない
///   最初のものを使う。1 つも無ければ Clear
/// - `EXPIRE6`・`RELEASE6`：Clear（`EXPIRE6` は、呼び出し元が `keep_on_expire` で、期限まで保持するかを決める）
/// - それ以外（`STOP6`・`NOCARRIER`・`ROUTERADVERT` など）：何もしない。dhcpcd の停止やリンク断では
///   プレフィックスを消さない（XDP を載せるときにリンクが落ちる。期限は状態ファイルの expires で扱う）
pub fn hook_action(env: impl Fn(&str) -> Option<String>) -> anyhow::Result<HookAction> {
    let reason = env("reason").unwrap_or_default();
    match reason.as_str() {
        "BOUND6" | "RENEW6" | "REBIND6" | "REBOOT6" => {}
        "EXPIRE6" | "RELEASE6" => return Ok(HookAction::Clear),
        _ => return Ok(HookAction::Ignore),
    }
    for n in 1..=16 {
        let key = format!("new_dhcp6_ia_pd1_prefix{n}");
        let Some(addr) = env(&key) else { break };
        let len = env(&format!("{key}_length")).ok_or_else(|| anyhow!("{key}_length が無い"))?;
        let vltime: u32 = env(&format!("{key}_vltime"))
            .ok_or_else(|| anyhow!("{key}_vltime が無い"))?
            .parse()
            .with_context(|| format!("{key}_vltime を読めない"))?;
        if vltime == 0 {
            continue;
        }
        let prefix: Ipv6Prefix = format!("{addr}/{len}")
            .parse()
            .map_err(|e| anyhow!("{key} を読めない: {e}"))?;
        return Ok(HookAction::Set(prefix, vltime));
    }
    if env("new_dhcp6_ia_pd1_iaid").is_none() && env("new_dhcp6_ia_pd1_prefix1").is_none() {
        bail!("{reason} の通知に、プレフィックスの委任（IA_PD）の情報が無い");
    }
    Ok(HookAction::Clear)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn lease_format_and_parse() {
        let lease = Lease {
            prefix: "2001:db8:42:a700::/56".parse().unwrap(),
            expires: Some(1000),
            dns: Vec::new(),
        };
        assert_eq!(
            lease.format(),
            "prefix=2001:db8:42:a700::/56\nexpires=1000\n"
        );
        assert_eq!(Lease::parse(&lease.format()).unwrap(), lease);
        assert!(lease.is_valid(999) && !lease.is_valid(1000));
        let forever = Lease {
            expires: None,
            ..lease.clone()
        };
        assert_eq!(Lease::parse(&forever.format()).unwrap(), forever);
        assert!(forever.is_valid(u64::MAX));
        assert!(Lease::parse("expires=10\n").is_err());
        assert!(Lease::parse("prefix=2001:db8::/200\n").is_err());
        // DNS サーバー（DHCPv6 で受け取った値）
        let with_dns = Lease {
            dns: vec![
                "2001:db8::53".parse().unwrap(),
                "2001:db8::54".parse().unwrap(),
            ],
            ..lease.clone()
        };
        assert_eq!(
            with_dns.format(),
            "prefix=2001:db8:42:a700::/56\nexpires=1000\ndns=2001:db8::53 2001:db8::54\n"
        );
        assert_eq!(Lease::parse(&with_dns.format()).unwrap(), with_dns);
        assert!(Lease::parse("prefix=2001:db8::/56\ndns=192.0.2.1\n").is_err());
    }

    #[test]
    fn hook_dns_reads_name_servers() {
        let none: [(&str, &str); 0] = [];
        assert!(hook_dns(env(&none)).is_empty());
        let vars = [("new_dhcp6_name_servers", "2001:db8::53 2001:db8::54")];
        assert_eq!(
            hook_dns(env(&vars)),
            vec![
                "2001:db8::53".parse::<Ipv6Addr>().unwrap(),
                "2001:db8::54".parse().unwrap()
            ]
        );
        // 読めない項目は捨てる
        let vars = [("new_dhcp6_name_servers", "bogus 2001:db8::53")];
        assert_eq!(
            hook_dns(env(&vars)),
            vec!["2001:db8::53".parse::<Ipv6Addr>().unwrap()]
        );
    }

    #[test]
    fn write_read_clear() {
        let dir = std::env::temp_dir().join(format!("mapex-prefix-test-{}", std::process::id()));
        let path = dir.join("prefix");
        assert_eq!(read(&path).unwrap(), None);
        let lease = Lease {
            prefix: "2001:db8:42:a700::/56".parse().unwrap(),
            expires: Some(now() + 100),
            dns: vec!["2001:db8::53".parse().unwrap()],
        };
        write(&path, &lease).unwrap();
        assert_eq!(read(&path).unwrap(), Some(lease.clone()));
        assert_eq!(read_valid(&path).unwrap(), Some(lease.prefix));
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        // 期限切れは、有効なプレフィックスとして返さない
        write(
            &path,
            &Lease {
                expires: Some(now() - 1),
                ..lease
            },
        )
        .unwrap();
        assert_eq!(read_valid(&path).unwrap(), None);
        clear(&path).unwrap();
        clear(&path).unwrap();
        assert_eq!(read(&path).unwrap(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hook_bound_and_renew() {
        // dhcpcd 10.0.6 が実際に渡した変数名（testbed で確認）
        let vars = [
            ("reason", "BOUND6"),
            ("interface", "wan0"),
            ("new_dhcp6_ia_pd1_iaid", "00000001"),
            ("new_dhcp6_ia_pd1_prefix1", "2001:db8:42:a700::"),
            ("new_dhcp6_ia_pd1_prefix1_length", "56"),
            ("new_dhcp6_ia_pd1_prefix1_pltime", "30"),
            ("new_dhcp6_ia_pd1_prefix1_vltime", "14400"),
        ];
        let expected = HookAction::Set("2001:db8:42:a700::/56".parse().unwrap(), 14400);
        assert_eq!(hook_action(env(&vars)).unwrap(), expected);
        for reason in ["RENEW6", "REBIND6", "REBOOT6"] {
            let mut v = vars;
            v[0].1 = reason;
            assert_eq!(hook_action(env(&v)).unwrap(), expected);
        }
    }

    #[test]
    fn hook_skips_prefix_with_zero_lifetime() {
        // 更新でプレフィックスが変わった場合：古いものは有効期間 0、新しいものが 2 つ目に入る
        let vars = [
            ("reason", "RENEW6"),
            ("new_dhcp6_ia_pd1_iaid", "00000001"),
            ("new_dhcp6_ia_pd1_prefix1", "2001:db8:42:a700::"),
            ("new_dhcp6_ia_pd1_prefix1_length", "56"),
            ("new_dhcp6_ia_pd1_prefix1_vltime", "0"),
            ("new_dhcp6_ia_pd1_prefix2", "2001:db8:42:a800::"),
            ("new_dhcp6_ia_pd1_prefix2_length", "56"),
            ("new_dhcp6_ia_pd1_prefix2_vltime", "600"),
        ];
        assert_eq!(
            hook_action(env(&vars)).unwrap(),
            HookAction::Set("2001:db8:42:a800::/56".parse().unwrap(), 600)
        );
        // 有効なものが 1 つも無ければ Clear
        assert_eq!(hook_action(env(&vars[..5])).unwrap(), HookAction::Clear);
    }

    #[test]
    fn expire_before_the_deadline_keeps_the_prefix() {
        let lease = |expires| Lease {
            prefix: "2001:db8:42:a700::/56".parse().unwrap(),
            expires,
            dns: Vec::new(),
        };
        // 期限の前（リンク断など）：保持する
        assert_eq!(keep_on_expire(Some(&lease(Some(1100))), 1000), Some(100));
        assert_eq!(keep_on_expire(Some(&lease(Some(1006))), 1000), Some(6));
        // 期限どおり（残りがほぼ 0）・期限の後：消す
        assert_eq!(keep_on_expire(Some(&lease(Some(1005))), 1000), None);
        assert_eq!(keep_on_expire(Some(&lease(Some(1000))), 1000), None);
        assert_eq!(keep_on_expire(Some(&lease(Some(900))), 1000), None);
        // 期限が無い・状態ファイルが無い：消す
        assert_eq!(keep_on_expire(Some(&lease(None)), 1000), None);
        assert_eq!(keep_on_expire(None, 1000), None);
    }

    #[test]
    fn hook_other_reasons() {
        assert_eq!(
            hook_action(env(&[("reason", "EXPIRE6")])).unwrap(),
            HookAction::Clear
        );
        assert_eq!(
            hook_action(env(&[("reason", "RELEASE6")])).unwrap(),
            HookAction::Clear
        );
        for reason in [
            "STOP6",
            "NOCARRIER",
            "CARRIER",
            "ROUTERADVERT",
            "PREINIT",
            "STOPPED",
            "",
        ] {
            assert_eq!(
                hook_action(env(&[("reason", reason)])).unwrap(),
                HookAction::Ignore,
                "{reason}"
            );
        }
        assert_eq!(hook_action(env(&[])).unwrap(), HookAction::Ignore);
        // プレフィックスの委任の情報が無い BOUND6（アドレスだけの割り当てなど）はエラー
        assert!(hook_action(env(&[("reason", "BOUND6")])).is_err());
        // 長さが無い・読めない
        let bad = [
            ("reason", "BOUND6"),
            ("new_dhcp6_ia_pd1_prefix1", "2001:db8::"),
            ("new_dhcp6_ia_pd1_prefix1_vltime", "10"),
        ];
        assert!(hook_action(env(&bad)).is_err());
    }
}
