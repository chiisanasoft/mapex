//! 予備の回線への切り替え（設定の `[backup]`。既定は無効）。
//!
//! - 予備の回線は IPv4 だけで、通常経路（Linux の転送と masquerade）で転送する。XDP の対象にしない
//! - 予備の回線の IF のアドレスと既定の経路は、DHCP クライアント（dhcpcd）が受け取る。フックが
//!   `mapex backup hook` を実行し、状態ファイルに記録して、予備の回線の経路表に既定の経路を入れる
//! - 監視は `mapex run` が行う：トンネル（主回線）越しの ICMP echo。連続して失敗したら予備の回線へ
//!   切り替え、連続して成功したら主回線へ切り戻す
//! - 切り替えの対象は、LAN 側（家の LAN と、インターネットへ出すセグメント）から来る IPv4 全体。IPv6 は切り替えない

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use serde::Deserialize;

/// DHCP で受け取った内容の状態ファイルの既定の場所。
pub const DEFAULT_STATE: &str = "/run/mapex/backup";

/// 設定ファイルの `[backup]`。
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileBackup {
    #[serde(default)]
    pub enabled: bool,
    /// 予備の回線の IF（`[interfaces]` の論理名か、物理 IF の名前）
    pub iface: Option<String>,
    /// 監視の宛先（主回線のトンネル越しに ICMP echo を送る IPv4 アドレス）
    pub monitor_target: Option<Ipv4Addr>,
    /// 監視の間隔（秒。既定 10）
    pub interval_secs: Option<u64>,
    /// 応答を待つ時間（秒。既定 2）
    pub timeout_secs: Option<u64>,
    /// 連続してこの回数失敗したら、予備の回線へ切り替える（既定 3）
    pub fail_count: Option<u32>,
    /// 連続してこの回数成功したら、主回線へ切り戻す（既定 3）
    pub recover_count: Option<u32>,
    /// DHCP で受け取った内容の状態ファイル（既定 /run/mapex/backup）
    pub state: Option<PathBuf>,
}

/// 検査済みの設定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backup {
    pub iface: String,
    pub target: Ipv4Addr,
    pub interval: Duration,
    pub timeout: Duration,
    pub fail_count: u32,
    pub recover_count: u32,
    pub state: PathBuf,
}

impl Backup {
    /// 設定を検査する。無効なら None。`iface` は、物理 IF の名前に直したもの。
    pub fn resolve(file: FileBackup, iface: Option<String>) -> anyhow::Result<Option<Self>> {
        if !file.enabled {
            return Ok(None);
        }
        let iface = iface.ok_or_else(|| anyhow!("[backup] iface が無い"))?;
        let target = file.monitor_target.ok_or_else(|| {
            anyhow!("[backup] monitor_target（監視の宛先の IPv4 アドレス）が無い")
        })?;
        if target.is_unspecified() || target.is_loopback() || target.is_multicast() {
            bail!("[backup] monitor_target = \"{target}\" は使えない");
        }
        let nonzero = |key: &str, v: u64| -> anyhow::Result<u64> {
            if v == 0 {
                bail!("[backup] {key} は 1 以上");
            }
            Ok(v)
        };
        Ok(Some(Self {
            iface,
            target,
            interval: Duration::from_secs(nonzero(
                "interval_secs",
                file.interval_secs.unwrap_or(10),
            )?),
            timeout: Duration::from_secs(nonzero("timeout_secs", file.timeout_secs.unwrap_or(2))?),
            fail_count: nonzero("fail_count", file.fail_count.unwrap_or(3).into())? as u32,
            recover_count: nonzero("recover_count", file.recover_count.unwrap_or(3).into())? as u32,
            state: file.state.unwrap_or_else(|| DEFAULT_STATE.into()),
        }))
    }
}

/// DHCP で受け取った内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    /// 既定の経路の中継先
    pub gateway: Ipv4Addr,
    /// DNS サーバー
    pub dns: Vec<Ipv4Addr>,
}

impl Lease {
    fn to_text(&self) -> String {
        let dns: Vec<String> = self.dns.iter().map(|a| a.to_string()).collect();
        format!("gateway={}\ndns={}\n", self.gateway, dns.join(","))
    }

    fn parse(text: &str) -> anyhow::Result<Self> {
        let mut gateway = None;
        let mut dns = Vec::new();
        for line in text.lines() {
            match line.split_once('=') {
                Some(("gateway", v)) => gateway = Some(v.parse().context("gateway")?),
                Some(("dns", v)) => {
                    for a in v.split(',').filter(|a| !a.is_empty()) {
                        dns.push(a.parse().context("dns")?);
                    }
                }
                _ => {}
            }
        }
        Ok(Self {
            gateway: gateway.ok_or_else(|| anyhow!("gateway が無い"))?,
            dns,
        })
    }
}

/// 状態ファイルを読む。無ければ None。
pub fn read(path: &Path) -> anyhow::Result<Option<Lease>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Lease::parse(&text)
            .map(Some)
            .with_context(|| format!("状態ファイル {} を読めない", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("状態ファイル {} を読めない", path.display())),
    }
}

/// 状態ファイルを書く（一時ファイルに書いてから置き換える）。
pub fn write(path: &Path, lease: &Lease) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("{} を作れない", dir.display()))?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, lease.to_text())
        .with_context(|| format!("{} を書けない", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("{} を書けない", path.display()))
}

/// 状態ファイルを消す（無ければ何もしない）。
pub fn clear(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("{} を消せない", path.display())),
    }
}

/// dhcpcd のフックで行うこと。
#[derive(Debug, PartialEq, Eq)]
pub enum HookAction {
    Set(Lease),
    Clear,
    Ignore,
}

/// dhcpcd がフックに渡す環境変数（DHCPv4）から、行うことを決める。
pub fn hook_action(env: impl Fn(&str) -> Option<String>) -> anyhow::Result<HookAction> {
    let reason = env("reason").unwrap_or_default();
    match reason.as_str() {
        "BOUND" | "RENEW" | "REBIND" | "REBOOT" => {
            let routers = env("new_routers").unwrap_or_default();
            let Some(first) = routers.split_whitespace().next() else {
                // 既定の経路を受け取れなければ、予備の回線として使えない
                return Ok(HookAction::Clear);
            };
            let gateway = first
                .parse()
                .with_context(|| format!("new_routers = \"{routers}\" を読めない"))?;
            let dns = env("new_domain_name_servers")
                .unwrap_or_default()
                .split_whitespace()
                .filter_map(|a| a.parse().ok())
                .collect();
            Ok(HookAction::Set(Lease { gateway, dns }))
        }
        "EXPIRE" | "NAK" | "FAIL" | "STOP" | "STOPPED" | "RELEASE" | "NOCARRIER" | "DEPARTED" => {
            Ok(HookAction::Clear)
        }
        _ => Ok(HookAction::Ignore),
    }
}

/// 監視の判定（連続した失敗・成功の回数から、主回線が使えるかどうかを決める）。
#[derive(Debug)]
pub struct Judge {
    up: bool,
    streak: u32,
    fail_count: u32,
    recover_count: u32,
}

impl Judge {
    pub fn new(up: bool, fail_count: u32, recover_count: u32) -> Self {
        Self {
            up,
            streak: 0,
            fail_count,
            recover_count,
        }
    }

    /// 1 回の監視の結果を入れる。戻り値は、主回線が使えるかどうか。
    pub fn feed(&mut self, ok: bool) -> bool {
        if ok == self.up {
            // 現在の判定と同じ結果は、反対の結果の連続を打ち切る
            self.streak = 0;
        } else {
            self.streak += 1;
            let need = if self.up {
                self.fail_count
            } else {
                self.recover_count
            };
            if self.streak >= need {
                self.up = ok;
                self.streak = 0;
            }
        }
        self.up
    }
}

/// 主回線の監視（別のスレッドで動く）。
pub struct Monitor {
    up: Arc<AtomicBool>,
}

impl Monitor {
    /// 監視を始める。`up` は最初の判定（予備の回線に切り替わった状態で起動した場合は false）。
    /// `tunnel` は主回線のトンネルの IF。監視の ICMP echo のソケットをこの IF に固定するので、予備の回線に切り替わっているあいだも、
    /// 監視は主回線を通る。
    pub fn start(backup: &Backup, tunnel: &str, up: bool) -> Self {
        let flag = Arc::new(AtomicBool::new(up));
        let shared = flag.clone();
        let (backup, tunnel) = (backup.clone(), tunnel.to_string());
        std::thread::spawn(move || {
            let mut judge = Judge::new(up, backup.fail_count, backup.recover_count);
            // ICMP の ID は、動いているあいだ変えない（probe の説明）
            let id = std::process::id() as u16;
            let mut seq = 0u16;
            loop {
                std::thread::sleep(backup.interval);
                seq = seq.wrapping_add(1);
                let ok = probe(&tunnel, backup.target, backup.timeout, id, seq);
                shared.store(judge.feed(ok), Ordering::Relaxed);
            }
        });
        Self { up: flag }
    }

    /// 主回線が使えるか（監視の現在の判定）。
    pub fn main_up(&self) -> bool {
        self.up.load(Ordering::Relaxed)
    }
}

/// 監視の ping に付ける印（fwmark）。`mapex net up` が、この印の通信に主回線の経路表を引かせる `ip rule` を入れる。
/// 予備の回線に切り替わっているあいだも、監視が主回線を通るようにするため。
pub const MONITOR_MARK: u32 = 0x6d70;

/// ICMP echo request（ヘッダー 8 バイト＋データ 8 バイト）を作る。
fn echo_request(id: u16, seq: u16) -> [u8; 16] {
    let mut p = [0u8; 16];
    p[0] = 8;
    p[4..6].copy_from_slice(&id.to_be_bytes());
    p[6..8].copy_from_slice(&seq.to_be_bytes());
    p[8..16].copy_from_slice(b"mapexmon");
    let mut sum = 0u32;
    for pair in p.chunks(2) {
        sum += u32::from(u16::from_be_bytes([pair[0], pair[1]]));
    }
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    p[2..4].copy_from_slice(&(!(sum as u16)).to_be_bytes());
    p
}

/// raw ソケットで受け取ったパケット（IPv4 ヘッダーから）が、送った echo request への応答か。
fn is_echo_reply(packet: &[u8], target: Ipv4Addr, id: u16, seq: u16) -> bool {
    let Some(&first) = packet.first() else {
        return false;
    };
    let ihl = usize::from(first & 0x0f) * 4;
    if first >> 4 != 4 || ihl < 20 || packet.len() < ihl + 8 {
        return false;
    }
    let icmp = &packet[ihl..];
    packet[12..16] == target.octets()
        && icmp[0] == 0
        && icmp[1] == 0
        && icmp[4..6] == id.to_be_bytes()
        && icmp[6..8] == seq.to_be_bytes()
}

/// トンネル越しに ICMP echo を 1 回送り、応答があれば true。トンネルが無い場合も false
/// （ソケットをトンネルの IF に固定しているので、トンネルが無ければ失敗し、ほかの経路へは出ない）。
///
/// `id` は、`mapex run` が動いているあいだ同じ値を使う。監視のたびに ID が変わると、通常経路の conntrack の項目が
/// 監視 1 回ごとに 1 つ増え（ICMP の項目は 30 秒残る）、通常経路に残したポート（既定 16 個。ICMP では ID）を
/// 監視だけで使い切る。使い切ると、監視そのものと、通常経路で転送する ICMP が通らなくなる。
fn probe(tunnel: &str, target: Ipv4Addr, timeout: Duration, id: u16, seq: u16) -> bool {
    let Ok(name) = std::ffi::CString::new(tunnel) else {
        return false;
    };
    let request = echo_request(id, seq);
    let mark = MONITOR_MARK;
    let deadline = std::time::Instant::now() + timeout;
    // SAFETY: ソケットを作り、固定の長さのバッファを送受信して閉じるだけ
    unsafe {
        let fd = libc::socket(
            libc::AF_INET,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            libc::IPPROTO_ICMP,
        );
        if fd < 0 {
            return false;
        }
        let ok = (|| {
            let opt = |level, key, value: *const libc::c_void, len: usize| {
                libc::setsockopt(fd, level, key, value, len as libc::socklen_t) == 0
            };
            if !opt(
                libc::SOL_SOCKET,
                libc::SO_BINDTODEVICE,
                name.as_ptr().cast(),
                name.as_bytes_with_nul().len(),
            ) || !opt(
                libc::SOL_SOCKET,
                libc::SO_MARK,
                (&raw const mark).cast(),
                std::mem::size_of::<u32>(),
            ) {
                return false;
            }
            let mut to: libc::sockaddr_in = std::mem::zeroed();
            to.sin_family = libc::AF_INET as libc::sa_family_t;
            to.sin_addr.s_addr = u32::from(target).to_be();
            if libc::sendto(
                fd,
                request.as_ptr().cast(),
                request.len(),
                0,
                (&raw const to).cast(),
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            ) < 0
            {
                return false;
            }
            // raw ソケットには、ほかの ICMP も届く。期限まで、自分の応答を待つ
            let mut buf = [0u8; 256];
            loop {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    return false;
                }
                let tv = libc::timeval {
                    tv_sec: left.as_secs() as libc::time_t,
                    tv_usec: left.subsec_micros().max(1) as libc::suseconds_t,
                };
                if !opt(
                    libc::SOL_SOCKET,
                    libc::SO_RCVTIMEO,
                    (&raw const tv).cast(),
                    std::mem::size_of::<libc::timeval>(),
                ) {
                    return false;
                }
                let n = libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0);
                if n < 0 {
                    let e = std::io::Error::last_os_error().raw_os_error();
                    if e == Some(libc::EINTR) {
                        continue;
                    }
                    return false;
                }
                if is_echo_reply(&buf[..n as usize], target, id, seq) {
                    return true;
                }
            }
        })();
        libc::close(fd);
        ok
    }
}

/// IPv4 の conntrack の項目をすべて消す（netlink。`conntrack -F -f ipv4` と同じ）。
///
/// 回線を切り替えると、通常経路で転送していた通信の conntrack の項目に、前の回線の NAT（送信元の変換）が
/// 残る。残したままだと、同じ送信元ポートで送り続ける通信（UDP など）が、前の回線のアドレスのまま新しい回線へ
/// 出て、届かない状態が続く。
pub fn flush_conntrack_ipv4() -> anyhow::Result<()> {
    const NETLINK_NETFILTER: libc::c_int = 12;
    const NFNL_SUBSYS_CTNETLINK: u16 = 1;
    const IPCTNL_MSG_CT_DELETE: u16 = 2;
    // nlmsghdr（16 バイト）＋ nfgenmsg（4 バイト）。属性なしの DELETE は、表を消す指定になる。
    // nfgenmsg の version を 1 にすると、family（IPv4）の項目だけが対象になる（0 だと全部）
    let mut msg = [0u8; 20];
    msg[0..4].copy_from_slice(&20u32.to_ne_bytes());
    msg[4..6].copy_from_slice(&((NFNL_SUBSYS_CTNETLINK << 8) | IPCTNL_MSG_CT_DELETE).to_ne_bytes());
    msg[6..8].copy_from_slice(&((libc::NLM_F_REQUEST | libc::NLM_F_ACK) as u16).to_ne_bytes());
    msg[8..12].copy_from_slice(&1u32.to_ne_bytes());
    msg[16] = libc::AF_INET as u8;
    msg[17] = 1;
    let os_err = |what: &str| anyhow!("{what}: {}", std::io::Error::last_os_error());
    // SAFETY: ソケットを作り、固定の長さのバッファを送受信して閉じるだけ
    unsafe {
        let fd = libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            NETLINK_NETFILTER,
        );
        if fd < 0 {
            return Err(os_err("netlink のソケットを作れない"));
        }
        let result = (|| {
            let tv = libc::timeval {
                tv_sec: 2,
                tv_usec: 0,
            };
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                (&raw const tv).cast(),
                size_of::<libc::timeval>() as libc::socklen_t,
            );
            if libc::send(fd, msg.as_ptr().cast(), msg.len(), 0) < 0 {
                return Err(os_err("conntrack を消す要求を送れない"));
            }
            let mut buf = [0u8; 256];
            let n = libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0);
            if n < 20 {
                return Err(os_err("conntrack を消す要求の応答を受け取れない"));
            }
            // 応答は nlmsgerr：nlmsghdr の直後の 4 バイトがエラーの番号（0 は成功、負の値は errno）
            let kind = u16::from_ne_bytes([buf[4], buf[5]]);
            let code = i32::from_ne_bytes([buf[16], buf[17], buf[18], buf[19]]);
            if kind == libc::NLMSG_ERROR as u16 && code != 0 {
                bail!(
                    "conntrack を消せない: {}",
                    std::io::Error::from_raw_os_error(-code)
                );
            }
            Ok(())
        })();
        libc::close(fd);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(text: &str) -> FileBackup {
        toml::from_str(text).unwrap()
    }

    #[test]
    fn disabled_by_default() {
        assert_eq!(Backup::resolve(FileBackup::default(), None).unwrap(), None);
        assert_eq!(
            Backup::resolve(file("iface = \"backup0\""), Some("eth9".into())).unwrap(),
            None
        );
    }

    #[test]
    fn defaults_and_values() {
        let b = Backup::resolve(
            file("enabled = true\niface = \"backup0\"\nmonitor_target = \"203.0.113.10\""),
            Some("eth9".into()),
        )
        .unwrap()
        .unwrap();
        assert_eq!(b.iface, "eth9");
        assert_eq!(b.interval, Duration::from_secs(10));
        assert_eq!(b.timeout, Duration::from_secs(2));
        assert_eq!((b.fail_count, b.recover_count), (3, 3));
        assert_eq!(b.state, PathBuf::from(DEFAULT_STATE));
        let b = Backup::resolve(
            file(
                "enabled = true\nmonitor_target = \"203.0.113.10\"\ninterval_secs = 1\ntimeout_secs = 1\nfail_count = 2\nrecover_count = 5\nstate = \"/tmp/x\"",
            ),
            Some("eth9".into()),
        )
        .unwrap()
        .unwrap();
        assert_eq!(b.interval, Duration::from_secs(1));
        assert_eq!((b.fail_count, b.recover_count), (2, 5));
        assert_eq!(b.state, PathBuf::from("/tmp/x"));
    }

    #[test]
    fn errors() {
        for (text, iface) in [
            ("enabled = true\nmonitor_target = \"203.0.113.10\"", None),
            ("enabled = true", Some("eth9")),
            ("enabled = true\nmonitor_target = \"0.0.0.0\"", Some("eth9")),
            (
                "enabled = true\nmonitor_target = \"203.0.113.10\"\ninterval_secs = 0",
                Some("eth9"),
            ),
            (
                "enabled = true\nmonitor_target = \"203.0.113.10\"\nfail_count = 0",
                Some("eth9"),
            ),
        ] {
            assert!(
                Backup::resolve(file(text), iface.map(str::to_string)).is_err(),
                "{text}"
            );
        }
    }

    #[test]
    fn lease_text_round_trip() {
        let lease = Lease {
            gateway: "198.51.100.1".parse().unwrap(),
            dns: vec![
                "198.51.100.1".parse().unwrap(),
                "198.51.100.2".parse().unwrap(),
            ],
        };
        assert_eq!(Lease::parse(&lease.to_text()).unwrap(), lease);
        let none = Lease {
            gateway: "198.51.100.1".parse().unwrap(),
            dns: vec![],
        };
        assert_eq!(Lease::parse(&none.to_text()).unwrap(), none);
        assert!(Lease::parse("dns=198.51.100.1\n").is_err());
    }

    #[test]
    fn hook_actions() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert_eq!(
            hook_action(env(&[
                ("reason", "BOUND"),
                ("new_routers", "198.51.100.1 198.51.100.2"),
                ("new_domain_name_servers", "198.51.100.53 198.51.100.54"),
            ]))
            .unwrap(),
            HookAction::Set(Lease {
                gateway: "198.51.100.1".parse().unwrap(),
                dns: vec![
                    "198.51.100.53".parse().unwrap(),
                    "198.51.100.54".parse().unwrap()
                ],
            })
        );
        // 既定の経路が無い割り当ては使えない
        assert_eq!(
            hook_action(env(&[("reason", "RENEW")])).unwrap(),
            HookAction::Clear
        );
        for reason in ["EXPIRE", "STOP", "NOCARRIER", "RELEASE", "NAK", "FAIL"] {
            let r: &'static str = reason;
            assert_eq!(
                hook_action(move |k: &str| (k == "reason").then(|| r.to_string())).unwrap(),
                HookAction::Clear,
                "{reason}"
            );
        }
        for reason in ["PREINIT", "CARRIER", "ROUTERADVERT", ""] {
            let r: &'static str = reason;
            assert_eq!(
                hook_action(move |k: &str| (k == "reason").then(|| r.to_string())).unwrap(),
                HookAction::Ignore,
                "{reason}"
            );
        }
        assert!(hook_action(env(&[("reason", "BOUND"), ("new_routers", "x")])).is_err());
    }

    #[test]
    fn judge_needs_consecutive_results() {
        let mut j = Judge::new(true, 3, 2);
        // 失敗 2 回の後に成功すると、数え直す
        assert!(j.feed(false));
        assert!(j.feed(false));
        assert!(j.feed(true));
        assert!(j.feed(false));
        assert!(j.feed(false));
        // 3 回目の連続した失敗で、使えない判定になる
        assert!(!j.feed(false));
        assert!(!j.feed(false));
        // 成功 1 回の後に失敗すると、数え直す
        assert!(!j.feed(true));
        assert!(!j.feed(false));
        assert!(!j.feed(true));
        // 2 回目の連続した成功で、使える判定に戻る
        assert!(j.feed(true));
        // 予備の回線に切り替わった状態から始める場合
        let mut j = Judge::new(false, 3, 2);
        assert!(!j.feed(true));
        assert!(j.feed(true));
    }
    #[test]
    fn echo_request_and_reply() {
        let req = echo_request(0x1234, 7);
        assert_eq!(&req[..2], [8, 0]);
        assert_eq!(&req[4..8], [0x12, 0x34, 0, 7]);
        // チェックサムを含めて合計すると 0xffff になる
        let mut sum = 0u32;
        for pair in req.chunks(2) {
            sum += u32::from(u16::from_be_bytes([pair[0], pair[1]]));
        }
        assert_eq!((sum & 0xffff) + (sum >> 16), 0xffff);
        // 応答：IPv4 ヘッダー（20 バイト）＋ ICMP
        let target = Ipv4Addr::new(203, 0, 113, 10);
        let mut reply = vec![0u8; 20];
        reply[0] = 0x45;
        reply[12..16].copy_from_slice(&target.octets());
        reply.extend_from_slice(&req);
        reply[20] = 0;
        assert!(is_echo_reply(&reply, target, 0x1234, 7));
        assert!(!is_echo_reply(&reply, target, 0x1234, 8));
        assert!(!is_echo_reply(&reply, target, 0x1235, 7));
        assert!(!is_echo_reply(
            &reply,
            Ipv4Addr::new(203, 0, 113, 11),
            0x1234,
            7
        ));
        // 自分の送った echo request（type 8）や、短いパケットは応答ではない
        reply[20] = 8;
        assert!(!is_echo_reply(&reply, target, 0x1234, 7));
        assert!(!is_echo_reply(&reply[..24], target, 0x1234, 7));
        assert!(!is_echo_reply(&[], target, 0x1234, 7));
        // IP オプション付き（ヘッダー 24 バイト）
        let mut opt = vec![0u8; 24];
        opt[0] = 0x46;
        opt[12..16].copy_from_slice(&target.octets());
        opt.extend_from_slice(&req);
        opt[24] = 0;
        assert!(is_echo_reply(&opt, target, 0x1234, 7));
    }
}
