//! gratuitous ARP の送信。
//!
//! ルーターを入れ替えると、LAN の端末は、同じアドレスに対して前のルーターの MAC アドレスを覚えたままになる。
//! Linux は、アドレスを付けたときに gratuitous ARP を送らないので、端末が ARP をやり直すまで通信できない。
//! そこで、LAN 側の IF に付いている IPv4 アドレスを、自分の MAC アドレスで通知する。
//! 外部コマンドは使わず、AF_PACKET のソケットで直接送る。

use std::{
    net::Ipv4Addr,
    os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd},
    time::{Duration, Instant},
};

use anyhow::{Context as _, bail};

const FRAME_LEN: usize = 42;
const OP_REQUEST: u16 = 1;
const OP_REPLY: u16 = 2;
/// 1 回の通知で送る回数と、最短の間隔
const ROUNDS: u32 = 3;
const POLL: Duration = Duration::from_millis(100);

/// gratuitous ARP のフレーム（イーサネットのヘッダー 14 バイト + ARP 28 バイト）。宛先はブロードキャスト、
/// 送信元と対象のアドレスはどちらも `ip`。`op` が応答のときは、対象の MAC アドレスもブロードキャストにする。
fn frame(mac: [u8; 6], ip: Ipv4Addr, op: u16) -> [u8; FRAME_LEN] {
    let mut f = [0u8; FRAME_LEN];
    f[0..6].copy_from_slice(&[0xff; 6]);
    f[6..12].copy_from_slice(&mac);
    f[12..14].copy_from_slice(&(libc::ETH_P_ARP as u16).to_be_bytes());
    f[14..16].copy_from_slice(&1u16.to_be_bytes()); // ハードウェアの種類：イーサネット
    f[16..18].copy_from_slice(&(libc::ETH_P_IP as u16).to_be_bytes());
    f[18] = 6;
    f[19] = 4;
    f[20..22].copy_from_slice(&op.to_be_bytes());
    f[22..28].copy_from_slice(&mac);
    f[28..32].copy_from_slice(&ip.octets());
    if op == OP_REPLY {
        f[32..38].copy_from_slice(&[0xff; 6]);
    }
    f[38..42].copy_from_slice(&ip.octets());
    f
}

pub(crate) fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let mut mac = [0u8; 6];
    let mut parts = text.trim().split(':');
    for b in &mut mac {
        *b = u8::from_str_radix(parts.next()?, 16).ok()?;
    }
    parts.next().is_none().then_some(mac)
}

/// `ip -o -4 addr show dev <IF>` の出力から、付いているアドレスを取り出す。
fn parse_addrs(text: &str) -> Vec<Ipv4Addr> {
    text.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace().skip_while(|w| *w != "inet");
            words.nth(1)?.split('/').next()?.parse().ok()
        })
        .collect()
}

pub(crate) fn carrier(iface: &str) -> bool {
    std::fs::read_to_string(format!("/sys/class/net/{iface}/carrier"))
        .is_ok_and(|t| t.trim() == "1")
}

/// IF に付いている IPv4 アドレスと、IF の MAC アドレス。
fn addrs_of(iface: &str) -> anyhow::Result<([u8; 6], Vec<Ipv4Addr>)> {
    let mac = std::fs::read_to_string(format!("/sys/class/net/{iface}/address"))
        .with_context(|| format!("IF {iface} の MAC アドレスを読めない"))?;
    let mac = parse_mac(&mac).with_context(|| format!("IF {iface} の MAC アドレスの形式"))?;
    let out = std::process::Command::new("ip")
        .args(["-o", "-4", "addr", "show", "dev", iface])
        .output()
        .context("ip addr show")?;
    Ok((mac, parse_addrs(&String::from_utf8_lossy(&out.stdout))))
}

/// 各アドレスの gratuitous ARP（要求の形と応答の形を 1 個ずつ）を、IF から 1 回送る。
fn send_once(iface: &str, mac: [u8; 6], addrs: &[Ipv4Addr]) -> anyhow::Result<()> {
    let name = std::ffi::CString::new(iface)?;
    // SAFETY: 引数は有効な C 文字列
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    if index == 0 {
        bail!("IF {iface} が見つからない");
    }
    // SAFETY: 戻り値を確認してから OwnedFd に渡す
    let fd = unsafe { libc::socket(libc::AF_PACKET, libc::SOCK_RAW | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("AF_PACKET のソケット");
    }
    // SAFETY: fd は直前に作った有効なソケット
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: sockaddr_ll は、すべて 0 で有効な値
    let mut sll: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
    sll.sll_family = libc::AF_PACKET as u16;
    sll.sll_protocol = (libc::ETH_P_ARP as u16).to_be();
    sll.sll_ifindex = index as i32;
    sll.sll_halen = 6;
    sll.sll_addr[..6].copy_from_slice(&[0xff; 6]);
    for ip in addrs {
        for op in [OP_REQUEST, OP_REPLY] {
            let f = frame(mac, *ip, op);
            // SAFETY: バッファーとアドレスは、呼び出しのあいだ有効
            let n = unsafe {
                libc::sendto(
                    fd.as_raw_fd(),
                    f.as_ptr().cast(),
                    f.len(),
                    0,
                    (&raw const sll).cast(),
                    size_of::<libc::sockaddr_ll>() as u32,
                )
            };
            if n < 0 {
                return Err(std::io::Error::last_os_error())
                    .with_context(|| format!("{iface} から gratuitous ARP を送れない"));
            }
        }
    }
    Ok(())
}

/// IF に付いている IPv4 アドレスの gratuitous ARP を、`interval` の間隔で 3 回送る。
///
/// リンクが上がるまで、最大 `window` 待つ。送った後でリンクが落ちた場合は、戻ってから 3 回送り直す
/// （XDP を載せた直後のリンク断に対応するため）。`window` を過ぎたら、途中でも終える。
/// 戻り値は、送ったアドレスと、最後に送り終えた回数（0 なら、リンクが上がらず送れなかった）。
pub fn announce(
    iface: &str,
    window: Duration,
    interval: Duration,
) -> anyhow::Result<(Vec<Ipv4Addr>, u32)> {
    let (mac, addrs) = addrs_of(iface)?;
    if addrs.is_empty() {
        return Ok((addrs, 0));
    }
    let deadline = Instant::now() + window;
    let mut rounds = 0;
    let mut last: Option<Instant> = None;
    loop {
        if !carrier(iface) {
            rounds = 0;
            last = None;
        } else if last.is_none_or(|t| t.elapsed() >= interval) {
            send_once(iface, mac, &addrs)?;
            rounds += 1;
            last = Some(Instant::now());
            if rounds >= ROUNDS {
                return Ok((addrs, rounds));
            }
        }
        if Instant::now() >= deadline {
            return Ok((addrs, rounds));
        }
        std::thread::sleep(POLL);
    }
}

/// `announce` の結果の表示。
pub fn describe(iface: &str, result: &anyhow::Result<(Vec<Ipv4Addr>, u32)>) -> String {
    match result {
        Ok((addrs, _)) if addrs.is_empty() => {
            format!("gratuitous ARP：{iface} に IPv4 アドレスが無いので送らない")
        }
        Ok((_, 0)) => {
            format!("gratuitous ARP：{iface} のリンクが上がらないので送れなかった")
        }
        Ok((addrs, rounds)) => {
            let list: Vec<String> = addrs.iter().map(Ipv4Addr::to_string).collect();
            format!(
                "gratuitous ARP：{iface} から {} を {rounds} 回送った",
                list.join("・")
            )
        }
        Err(e) => format!("gratuitous ARP：{iface} で失敗（{e:#}）"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_layout() {
        let mac = [0x02, 0, 0, 0, 0, 0x01];
        let ip = Ipv4Addr::new(192, 168, 1, 1);
        let f = frame(mac, ip, OP_REQUEST);
        assert_eq!(f[0..6], [0xff; 6]);
        assert_eq!(f[6..12], mac);
        assert_eq!(f[12..14], [0x08, 0x06]);
        // イーサネット、IPv4、長さ 6・4、要求
        assert_eq!(f[14..22], [0, 1, 0x08, 0, 6, 4, 0, 1]);
        assert_eq!(f[22..28], mac);
        assert_eq!(f[28..32], [192, 168, 1, 1]);
        assert_eq!(f[32..38], [0; 6]);
        assert_eq!(f[38..42], [192, 168, 1, 1]);
        let r = frame(mac, ip, OP_REPLY);
        assert_eq!(r[20..22], [0, 2]);
        assert_eq!(r[32..38], [0xff; 6]);
        assert_eq!(r[28..32], r[38..42]);
    }

    #[test]
    fn parse() {
        assert_eq!(parse_mac("02:00:00:00:00:0a\n"), Some([2, 0, 0, 0, 0, 10]));
        assert_eq!(parse_mac("02:00:00:00:00"), None);
        assert_eq!(parse_mac("02:00:00:00:00:0a:01"), None);
        let text = "3: lan0    inet 192.168.1.1/24 brd 192.168.1.255 scope global lan0\\       valid_lft forever\n\
                    3: lan0    inet 192.0.2.9/32 scope global lan0\n";
        assert_eq!(
            parse_addrs(text),
            [Ipv4Addr::new(192, 168, 1, 1), Ipv4Addr::new(192, 0, 2, 9)]
        );
        assert!(parse_addrs("").is_empty());
    }

    #[test]
    fn describe_results() {
        let ip = Ipv4Addr::new(192, 168, 1, 1);
        assert!(describe("lan0", &Ok((vec![], 0))).contains("アドレスが無い"));
        assert!(describe("lan0", &Ok((vec![ip], 0))).contains("送れなかった"));
        assert_eq!(
            describe("lan0", &Ok((vec![ip], 3))),
            "gratuitous ARP：lan0 から 192.168.1.1 を 3 回送った"
        );
    }
}
