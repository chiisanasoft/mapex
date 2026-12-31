//! HTTPS 用の自己署名証明書。初回の起動時に生成して、ディレクトリ（既定は `/etc/mapex/console/`）に置く。
//!
//! - `cert.pem`（644）、`key.pem`（600）、`cert.expires`（期限の UNIX 時刻）
//! - 有効期間は 820 日（825 日を超える証明書を受け付けないブラウザーがあるため）。期限まで 30 日を切ると、
//!   次の起動で作り直す。作り直すと指紋が変わるので、ブラウザーの警告がもう一度出る
//! - 待ち受けるアドレスが変わった場合も作り直す（証明書の SAN に、待ち受けるアドレスを入れているため）

use std::io::Write as _;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context as _;

pub const DEFAULT_CERT_DIR: &str = "/etc/mapex/console";
const VALID_DAYS: u64 = 820;
const RENEW_BEFORE_DAYS: u64 = 30;
const DAY: u64 = 86400;

pub struct CertFiles {
    pub cert: PathBuf,
    pub key: PathBuf,
    /// 証明書（DER）の SHA-256
    pub fingerprint: String,
    pub generated: bool,
}

/// UNIX 時刻の日数から、年・月・日を求める（グレゴリオ暦）。
pub(super) fn civil_from_days(days: i64) -> (i32, u8, u8) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u8;
    let y = (yoe + era * 400 + i64::from(m <= 2)) as i32;
    (y, m, d)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn write_mode(path: &Path, content: &[u8], mode: u32) -> anyhow::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let _ = std::fs::remove_file(path);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .with_context(|| format!("{} を作れない", path.display()))?;
    f.write_all(content)?;
    f.sync_all()?;
    Ok(())
}

fn fingerprint(der: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, der)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn pem_to_der(pem: &str) -> Option<Vec<u8>> {
    let body: String = pem
        .lines()
        .skip_while(|l| !l.starts_with("-----BEGIN CERTIFICATE"))
        .skip(1)
        .take_while(|l| !l.starts_with("-----END"))
        .collect();
    base64_decode(&body)
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in text.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\r' | b'\n' | b' ' => continue,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

fn san_line(addrs: &[IpAddr]) -> String {
    let mut list: Vec<String> = addrs.iter().map(|a| a.to_string()).collect();
    list.sort();
    list.join(",")
}

/// 証明書と鍵を用意する。無い・期限が近い・待ち受けるアドレスが変わった場合は生成する。
pub fn ensure(dir: &Path, addrs: &[IpAddr], hostname: &str) -> anyhow::Result<CertFiles> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).with_context(|| format!("{} を作れない", dir.display()))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).ok();
    let (cert, key, meta) = (
        dir.join("cert.pem"),
        dir.join("key.pem"),
        dir.join("cert.expires"),
    );
    let now = now_secs();
    let san = san_line(addrs);
    // cert.expires の内容：1 行目が期限（UNIX 時刻）、2 行目が SAN に入れたアドレス
    let current = std::fs::read_to_string(&meta).ok().and_then(|t| {
        let mut lines = t.lines();
        let expires: u64 = lines.next()?.trim().parse().ok()?;
        Some((expires, lines.next().unwrap_or("").trim().to_string()))
    });
    let usable = cert.exists()
        && key.exists()
        && current
            .as_ref()
            .is_some_and(|(e, s)| *e > now + RENEW_BEFORE_DAYS * DAY && *s == san);
    if usable
        && let Some(der) = std::fs::read_to_string(&cert)
            .ok()
            .as_deref()
            .and_then(pem_to_der)
    {
        return Ok(CertFiles {
            cert,
            key,
            fingerprint: fingerprint(&der),
            generated: false,
        });
    }

    let mut names: Vec<String> = addrs.iter().map(|a| a.to_string()).collect();
    if !hostname.is_empty() {
        names.push(hostname.to_string());
    }
    names.push("localhost".to_string());
    let mut params = rcgen::CertificateParams::new(names).context("証明書の内容を作れない")?;
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "mapex console");
    let expires = now + VALID_DAYS * DAY;
    let (y, m, d) = civil_from_days(((now - DAY) / DAY) as i64);
    params.not_before = rcgen::date_time_ymd(y, m, d);
    let (y, m, d) = civil_from_days((expires / DAY) as i64);
    params.not_after = rcgen::date_time_ymd(y, m, d);
    let key_pair = rcgen::KeyPair::generate().context("鍵を生成できない")?;
    let certificate = params
        .self_signed(&key_pair)
        .context("証明書に署名できない")?;
    write_mode(&key, key_pair.serialize_pem().as_bytes(), 0o600)?;
    write_mode(&cert, certificate.pem().as_bytes(), 0o644)?;
    // 期限は、日の単位に切り捨てた値（証明書の not_after と同じ日の 0 時）
    write_mode(
        &meta,
        format!("{}\n{san}\n", expires / DAY * DAY).as_bytes(),
        0o644,
    )?;
    Ok(CertFiles {
        cert,
        key,
        fingerprint: fingerprint(certificate.der()),
        generated: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        assert_eq!(civil_from_days(20_818), (2026, 12, 31));
    }

    #[test]
    fn base64() {
        assert_eq!(base64_decode("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(base64_decode("aGVs\nbG8h").unwrap(), b"hello!");
        assert!(base64_decode("***").is_none());
    }

    #[test]
    fn generate_then_reuse_then_regenerate_on_address_change() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("mapex-console-tls-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a: Vec<IpAddr> = vec!["192.168.1.1".parse().unwrap()];
        let first = ensure(&dir, &a, "router").unwrap();
        assert!(first.generated);
        assert_eq!(
            std::fs::metadata(&first.key).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let second = ensure(&dir, &a, "router").unwrap();
        assert!(!second.generated);
        assert_eq!(first.fingerprint, second.fingerprint);
        let b: Vec<IpAddr> = vec![
            "192.168.1.1".parse().unwrap(),
            "198.51.100.1".parse().unwrap(),
        ];
        let third = ensure(&dir, &b, "router").unwrap();
        assert!(third.generated);
        assert_ne!(first.fingerprint, third.fingerprint);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
