//! 診断：ping・traceroute・DNS。
//!
//! 画面からの入力をコマンドの引数に渡すのは、このファイルだけ。
//! - 宛先は、IP アドレスかホスト名の形だけを受け付ける（先頭が `-` のもの、空白・記号を含むものは拒否する）
//! - コマンドは、シェルを経由せず、引数の配列で実行する。環境変数は PATH と LC_ALL だけ
//! - 同時に実行できる数、実行時間、出力の大きさに上限を置く
//! - DNS は、外部のコマンドを使わず、UDP のクエリを自分で送る

use std::net::{IpAddr, SocketAddr};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::AsyncReadExt as _;

pub const MAX_CONCURRENT: usize = 2;
const TIMEOUT: Duration = Duration::from_secs(20);
const MAX_OUTPUT: usize = 64 * 1024;
const CMD_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Addr(IpAddr),
    Name(String),
}

impl Target {
    fn text(&self) -> String {
        match self {
            Target::Addr(a) => a.to_string(),
            Target::Name(n) => n.clone(),
        }
    }
}

/// 宛先を検査する。IP アドレス、または RFC 1123 の形のホスト名（253 文字まで、ラベルは英数字と `-`）。
pub fn parse_target(input: &str) -> Result<Target, &'static str> {
    if input.is_empty() {
        return Err("宛先を入力してください。");
    }
    if input.len() > 253 {
        return Err("宛先は 253 文字以内で入力してください。");
    }
    if let Ok(addr) = input.parse::<IpAddr>() {
        return Ok(Target::Addr(addr));
    }
    let name = input.strip_suffix('.').unwrap_or(input);
    let label_ok = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    if name.is_empty() || !name.split('.').all(label_ok) {
        return Err("宛先には IP アドレスまたはホスト名を入力してください。");
    }
    // 数字と点だけの名前は、アドレスの書き間違い（例：203.0.113）として扱う
    if name.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return Err("正しい IPv4 アドレスを入力してください。");
    }
    Ok(Target::Name(name.to_string()))
}

/// コマンドを実行して、出力（標準出力と標準エラー）を返す。
async fn run(program: &str, args: &[String]) -> Value {
    run_with(program, args, TIMEOUT).await
}

pub(super) async fn run_with(program: &str, args: &[String], limit: Duration) -> Value {
    let started = Instant::now();
    let child = tokio::process::Command::new(program)
        .args(args)
        .env_clear()
        .env("PATH", CMD_PATH)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return json!({ "ok": false, "error": "tool_missing", "tool": program });
        }
        Err(e) => {
            return json!({ "ok": false, "error": "spawn_failed", "tool": program, "detail": e.to_string() });
        }
    };
    // 出力は読めた分から溜める。時間切れでも、そこまでの出力を返す
    let (mut stdout, mut stderr) = (child.stdout.take(), child.stderr.take());
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let (mut out_open, mut err_open) = (stdout.is_some(), stderr.is_some());
    let (mut buf_out, mut buf_err) = ([0u8; 4096], [0u8; 4096]);
    let deadline = tokio::time::Instant::now() + limit;
    let mut timed_out = false;
    while out_open || err_open {
        tokio::select! {
            r = async { stdout.as_mut().unwrap().read(&mut buf_out).await }, if out_open => match r {
                Ok(n) if n > 0 => out.extend_from_slice(&buf_out[..n.min(MAX_OUTPUT.saturating_sub(out.len()))]),
                _ => out_open = false,
            },
            r = async { stderr.as_mut().unwrap().read(&mut buf_err).await }, if err_open => match r {
                Ok(n) if n > 0 => err.extend_from_slice(&buf_err[..n.min(MAX_OUTPUT.saturating_sub(err.len()))]),
                _ => err_open = false,
            },
            _ = tokio::time::sleep_until(deadline) => {
                timed_out = true;
                break;
            }
        }
    }
    let exit_code = if timed_out {
        None
    } else {
        match tokio::time::timeout_at(deadline, child.wait()).await {
            Ok(status) => status.ok().and_then(|s| s.code()),
            Err(_) => {
                timed_out = true;
                None
            }
        }
    };
    if timed_out {
        let _ = child.kill().await;
    }
    let mut text = String::from_utf8_lossy(&out).into_owned();
    if !err.is_empty() {
        text.push_str(&String::from_utf8_lossy(&err));
    }
    json!({
        "ok": true,
        "tool": program,
        "exit_code": exit_code,
        "timed_out": timed_out,
        "timeout_secs": limit.as_secs(),
        "output": text,
        "elapsed_ms": started.elapsed().as_millis() as u64,
    })
}

pub async fn ping(target: &Target) -> Value {
    // -n：名前に変換しない。-c 4：4 回。-W 2：応答を待つ秒数。-w 10：全体の上限
    let mut args: Vec<String> = ["-n", "-c", "4", "-W", "2", "-w", "10"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    args.push("--".to_string());
    args.push(target.text());
    run("ping", &args).await
}

pub async fn traceroute(target: &Target) -> Value {
    // -w 1・-q 1・-m 15：応答が無い経路でも、15 秒で終わる（上限の 20 秒に収める）。
    // traceroute が無ければ tracepath（iputils）を使う。tracepath は待つ時間を指定できないので、
    // 上限に達することがある（そこまでの出力を返す）
    let t = target.text();
    let first = run(
        "traceroute",
        &["-n", "-w", "1", "-q", "1", "-m", "15", "--", &t].map(String::from),
    )
    .await;
    if first["error"] != "tool_missing" {
        return first;
    }
    let second = run("tracepath", &["-n", "-m", "15", "--", &t].map(String::from)).await;
    if second["error"] == "tool_missing" {
        return json!({ "ok": false, "error": "tool_missing", "tool": "traceroute / tracepath" });
    }
    second
}

// ---- DNS ---------------------------------------------------------------

const TYPE_A: u16 = 1;
const TYPE_CNAME: u16 = 5;
const TYPE_AAAA: u16 = 28;

fn build_query(id: u16, name: &str, qtype: u16) -> Vec<u8> {
    let mut q = Vec::with_capacity(32 + name.len());
    q.extend_from_slice(&id.to_be_bytes());
    q.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]); // RD、質問 1 件
    for label in name.split('.').filter(|l| !l.is_empty()) {
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.push(0);
    q.extend_from_slice(&qtype.to_be_bytes());
    q.extend_from_slice(&[0, 1]); // IN
    q
}

/// 名前を読む（圧縮に対応）。戻り値は（名前、名前の次の位置）。
fn read_name(msg: &[u8], mut pos: usize) -> Option<(String, usize)> {
    let mut name = String::new();
    let mut end = None;
    for _ in 0..64 {
        let len = *msg.get(pos)? as usize;
        if len == 0 {
            return Some((name, end.unwrap_or(pos + 1)));
        }
        if len & 0xc0 == 0xc0 {
            let ptr = ((len & 0x3f) << 8) | *msg.get(pos + 1)? as usize;
            end.get_or_insert(pos + 2);
            pos = ptr;
            continue;
        }
        let label = msg.get(pos + 1..pos + 1 + len)?;
        if !name.is_empty() {
            name.push('.');
        }
        name.push_str(&String::from_utf8_lossy(label));
        pos += 1 + len;
    }
    None
}

#[derive(Debug, PartialEq, Eq)]
struct Answer {
    rcode: u8,
    records: Vec<(String, &'static str, u32, String)>,
}

fn parse_response(msg: &[u8], id: u16) -> Option<Answer> {
    if msg.len() < 12 || u16::from_be_bytes([msg[0], msg[1]]) != id || msg[2] & 0x80 == 0 {
        return None;
    }
    let rcode = msg[3] & 0x0f;
    let qd = u16::from_be_bytes([msg[4], msg[5]]);
    let an = u16::from_be_bytes([msg[6], msg[7]]);
    let mut pos = 12;
    for _ in 0..qd {
        pos = read_name(msg, pos)?.1 + 4;
    }
    let mut records = Vec::new();
    for _ in 0..an {
        let (name, next) = read_name(msg, pos)?;
        let head = msg.get(next..next + 10)?;
        let rtype = u16::from_be_bytes([head[0], head[1]]);
        let ttl = u32::from_be_bytes([head[4], head[5], head[6], head[7]]);
        let rdlen = u16::from_be_bytes([head[8], head[9]]) as usize;
        let rdata = msg.get(next + 10..next + 10 + rdlen)?;
        match rtype {
            TYPE_A if rdlen == 4 => {
                let a = std::net::Ipv4Addr::new(rdata[0], rdata[1], rdata[2], rdata[3]);
                records.push((name, "A", ttl, a.to_string()));
            }
            TYPE_AAAA if rdlen == 16 => {
                let mut b = [0u8; 16];
                b.copy_from_slice(rdata);
                records.push((name, "AAAA", ttl, std::net::Ipv6Addr::from(b).to_string()));
            }
            TYPE_CNAME => {
                let (target, _) = read_name(msg, next + 10)?;
                records.push((name, "CNAME", ttl, target));
            }
            _ => {}
        }
        pos = next + 10 + rdlen;
    }
    Some(Answer { rcode, records })
}

fn rcode_name(rcode: u8) -> &'static str {
    match rcode {
        0 => "NOERROR",
        1 => "FORMERR",
        2 => "SERVFAIL",
        3 => "NXDOMAIN",
        4 => "NOTIMP",
        5 => "REFUSED",
        _ => "OTHER",
    }
}

async fn query(server: SocketAddr, name: &str, qtype: u16) -> Result<(Answer, u64), String> {
    let bind: SocketAddr = if server.is_ipv4() {
        "0.0.0.0:0".parse().unwrap()
    } else {
        "[::]:0".parse().unwrap()
    };
    let socket = tokio::net::UdpSocket::bind(bind)
        .await
        .map_err(|e| e.to_string())?;
    socket.connect(server).await.map_err(|e| e.to_string())?;
    let mut id = [0u8; 2];
    rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut id);
    let id = u16::from_be_bytes(id);
    let started = Instant::now();
    socket
        .send(&build_query(id, name, qtype))
        .await
        .map_err(|e| e.to_string())?;
    let mut buf = [0u8; 4096];
    let deadline = Duration::from_secs(3);
    loop {
        let left = deadline
            .checked_sub(started.elapsed())
            .ok_or("3 秒以内に応答がありませんでした。")?;
        let n = tokio::time::timeout(left, socket.recv(&mut buf))
            .await
            .map_err(|_| "3 秒以内に応答がありませんでした。".to_string())?
            .map_err(|e| e.to_string())?;
        if let Some(answer) = parse_response(&buf[..n], id) {
            return Ok((answer, started.elapsed().as_millis() as u64));
        }
    }
}

/// DNS：`server` に A と AAAA を問い合わせる。
pub async fn dns(name: &str, server: IpAddr) -> Value {
    let addr = SocketAddr::new(server, 53);
    let mut results = Vec::new();
    for (qtype, label) in [(TYPE_A, "A"), (TYPE_AAAA, "AAAA")] {
        results.push(match query(addr, name, qtype).await {
            Ok((answer, ms)) => json!({
                "type": label,
                "ok": true,
                "rcode": rcode_name(answer.rcode),
                "elapsed_ms": ms,
                "records": answer.records.iter().map(|(n, t, ttl, v)| json!({
                    "name": n, "type": t, "ttl": ttl, "value": v,
                })).collect::<Vec<_>>(),
            }),
            Err(e) => json!({ "type": label, "ok": false, "error": e }),
        });
    }
    json!({ "ok": true, "server": server, "name": name, "queries": results })
}

/// `/etc/resolv.conf` の最初の nameserver。
pub fn system_resolver() -> Option<IpAddr> {
    std::fs::read_to_string("/etc/resolv.conf")
        .ok()?
        .lines()
        .filter_map(|l| l.strip_prefix("nameserver"))
        .find_map(|v| v.trim().parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets() {
        assert_eq!(
            parse_target("203.0.113.10"),
            Ok(Target::Addr("203.0.113.10".parse().unwrap()))
        );
        assert_eq!(
            parse_target("2001:db8::1"),
            Ok(Target::Addr("2001:db8::1".parse().unwrap()))
        );
        assert_eq!(
            parse_target("host-1.example.com."),
            Ok(Target::Name("host-1.example.com".to_string()))
        );
        for bad in [
            "",
            "-c",
            "-h.example",
            "a b",
            "a;b",
            "$(id)",
            "`id`",
            "a|b",
            "a/b",
            "host_name",
            "a..b",
            "203.0.113",
            "example.com\n-c",
            "-",
            "ex ample",
            "日本語",
            "a%20b",
            "fe80::1%eth0",
        ] {
            assert!(parse_target(bad).is_err(), "{bad:?}");
        }
        assert!(parse_target(&"a".repeat(64)).is_err());
        assert!(parse_target(&format!("{}.com", "a.".repeat(130))).is_err());
    }

    #[test]
    fn dns_message_round_trip() {
        let q = build_query(0x1234, "www.example.com", TYPE_A);
        assert_eq!(&q[..2], &[0x12, 0x34]);
        assert_eq!(read_name(&q, 12).unwrap().0, "www.example.com");
        // 応答：質問 + CNAME（圧縮）+ A
        let mut r = q.clone();
        r[2] = 0x81;
        r[3] = 0x80;
        r[7] = 2;
        // www.example.com CNAME host.example.com（"host" + 例の名前の example.com へのポインター）
        r.extend_from_slice(&[
            0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 60, 0, 7, 4, b'h', b'o', b's', b't', 0xc0, 16,
        ]);
        let cname_rdata = r.len() - 7;
        r.extend_from_slice(&[
            0xc0,
            cname_rdata as u8,
            0,
            1,
            0,
            1,
            0,
            0,
            1,
            44,
            0,
            4,
            203,
            0,
            113,
            10,
        ]);
        let a = parse_response(&r, 0x1234).unwrap();
        assert_eq!(a.rcode, 0);
        assert_eq!(
            a.records,
            vec![
                (
                    "www.example.com".to_string(),
                    "CNAME",
                    60,
                    "host.example.com".to_string()
                ),
                (
                    "host.example.com".to_string(),
                    "A",
                    300,
                    "203.0.113.10".to_string()
                ),
            ]
        );
        // ID が違う応答・質問そのもの（QR が 0）は受け付けない
        assert!(parse_response(&r, 0x9999).is_none());
        assert!(parse_response(&q, 0x1234).is_none());
        // 途中で切れた応答、自分を指すポインター
        assert!(parse_response(&r[..r.len() - 3], 0x1234).is_none());
        assert!(read_name(&[0xc0, 0], 0).is_none());
    }

    #[tokio::test]
    async fn timeout_returns_partial_output() {
        let args = [
            "-c".to_string(),
            "echo first; sleep 30; echo second".to_string(),
        ];
        let r = run_with("sh", &args, Duration::from_secs(1)).await;
        assert_eq!(r["ok"], true);
        assert_eq!(r["timed_out"], true);
        assert_eq!(r["output"], "first\n");
        assert!(r["elapsed_ms"].as_u64().unwrap() < 5000);
        let r = run_with(
            "sh",
            &["-c".to_string(), "echo done".to_string()],
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(
            (r["timed_out"].as_bool(), r["exit_code"].as_i64()),
            (Some(false), Some(0))
        );
    }
}
