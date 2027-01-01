//! システム診断：ルーターが正常に・安全に動いているかを、項目ごとに点検する。
//!
//! - 項目ごとに、状態（正常・注意・異常・確認できない）、結果の要約、理由（何を見て判断したか）、対処を返す
//! - 読み取りだけを行う（設定・状態は変更しない）。外部へ送るのは、疎通の確認の ping と DNS のクエリだけ
//! - 全体の上限は 15 秒。終わらなかった項目は「確認できない」にする。同時の実行は 1 つ
//! - 結果に、秘密の値（community、パスワードのハッシュ）と、契約者固有の値（プレフィックス、CE アドレス、
//!   共有 IPv4 アドレス、WAN 側のアドレス）を入れない（結果は、ダウンロードして人に渡すことがあるため）
//! - 判定（`judge_*`）は、読み取った値だけを受け取る関数にして、単体テストで確認する

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde_json::{Value, json};

use super::conf::Loaded;
use super::{App, auth, collect, conf, diag, tls};
use crate::config::{Datapath, Mode, Settings, TUNNEL_IFACE};
use crate::net;

/// 全体の上限。超えた項目は「確認できない」にする
const TOTAL_LIMIT: Duration = Duration::from_secs(15);
const PING_LIMIT: Duration = Duration::from_secs(6);
const APT_LIMIT: Duration = Duration::from_secs(10);
/// 破棄の増加を見る時間
const DROP_WINDOW: Duration = Duration::from_secs(600);

/// 疎通の確認の宛先の既定値（`[console] check_ipv4`・`check_ipv6`・`check_name` で変えられる）。
/// アドレスは、公開されている DNS サービス（Google Public DNS）のもの
const DEFAULT_IPV4: Ipv4Addr = Ipv4Addr::new(8, 8, 8, 8);
const DEFAULT_IPV6: Ipv6Addr = Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888);
const DEFAULT_NAME: &str = "example.com";

const DAY: u64 = 86400;

// ---- 結果の形 --------------------------------------------------------------

/// 項目の状態。重いほうが大きい。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Ok,
    Unknown,
    Warn,
    Err,
}

impl Level {
    fn name(self) -> &'static str {
        match self {
            Level::Ok => "ok",
            Level::Unknown => "unknown",
            Level::Warn => "warn",
            Level::Err => "err",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Level::Ok => "正常",
            Level::Unknown => "確認できない",
            Level::Warn => "注意",
            Level::Err => "異常",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Item {
    id: &'static str,
    level: Level,
    summary: String,
    /// 理由：何を見て、どう判断したか
    reasons: Vec<(Level, String)>,
    actions: Vec<String>,
}

impl Item {
    fn unknown(id: &'static str, reason: &str) -> Self {
        let mut j = Judge::new(id);
        j.unknown(reason);
        j.finish("")
    }
}

/// 1 つの項目の判定を組み立てる。
struct Judge {
    id: &'static str,
    reasons: Vec<(Level, String)>,
    actions: Vec<String>,
}

impl Judge {
    fn new(id: &'static str) -> Self {
        Self {
            id,
            reasons: Vec::new(),
            actions: Vec::new(),
        }
    }

    /// 判断の材料（問題ではないもの）。
    fn note(&mut self, text: impl Into<String>) {
        self.reasons.push((Level::Ok, text.into()));
    }

    fn raise(&mut self, level: Level, text: impl Into<String>) {
        self.reasons.push((level, text.into()));
    }

    fn warn(&mut self, text: impl Into<String>) {
        self.raise(Level::Warn, text);
    }

    fn err(&mut self, text: impl Into<String>) {
        self.raise(Level::Err, text);
    }

    fn unknown(&mut self, text: impl Into<String>) {
        self.raise(Level::Unknown, text);
    }

    fn action(&mut self, text: impl Into<String>) {
        let text = text.into();
        if !self.actions.contains(&text) {
            self.actions.push(text);
        }
    }

    fn level(&self) -> Level {
        self.reasons
            .iter()
            .map(|(l, _)| *l)
            .max()
            .unwrap_or(Level::Ok)
    }

    /// `ok_summary`：問題が無いときの要約。問題があるときは、いちばん重い問題の 1 件目を要約にする。
    fn finish(mut self, ok_summary: impl Into<String>) -> Item {
        let level = self.level();
        // 重いものから並べる（同じ重さの中は、足した順）
        self.reasons.sort_by(|a, b| b.0.cmp(&a.0));
        let problems = self.reasons.iter().filter(|(l, _)| *l != Level::Ok).count();
        let summary = match self.reasons.first() {
            Some((l, text)) if *l != Level::Ok => {
                if problems > 1 {
                    format!("{text}（ほか {} 件）", problems - 1)
                } else {
                    text.clone()
                }
            }
            _ => ok_summary.into(),
        };
        Item {
            id: self.id,
            level,
            summary,
            reasons: self.reasons,
            // 問題が無ければ、対処は出さない
            actions: if level == Level::Ok {
                Vec::new()
            } else {
                self.actions
            },
        }
    }
}

const GROUPS: [(&str, &str); 3] = [
    ("operation", "動作"),
    ("host", "ホスト"),
    ("security", "セキュリティ"),
];

/// 項目の一覧（表示の順）。（id、区分、項目名）
const ITEMS: &[(&str, &str, &str)] = &[
    ("units", "operation", "mapex のサービス（unit）"),
    ("datapath", "operation", "データパス（XDP）"),
    ("prefix", "operation", "プレフィックス（DHCPv6-PD）"),
    ("ipv4", "operation", "IPv4 の疎通（トンネル越し）"),
    ("ipv6", "operation", "IPv6 の疎通"),
    ("dns", "operation", "名前解決"),
    ("time", "operation", "時刻の同期"),
    ("routing", "operation", "ip rule と nftables のテーブル"),
    ("link", "operation", "WAN・LAN のリンク"),
    ("nat", "operation", "NAT 表"),
    ("nic", "operation", "NIC の設定（LRO・RSS）"),
    ("backup", "operation", "予備の回線"),
    ("config", "operation", "設定の適用の状態"),
    ("disk", "host", "ディスクの空き"),
    ("memory", "host", "メモリー・負荷"),
    ("updates", "host", "OS の更新"),
    ("auto_update", "host", "自動更新（unattended-upgrades）"),
    ("reboot", "host", "再起動の要否"),
    ("boot", "host", "起動オプション（IOMMU）"),
    ("cert", "host", "管理画面の証明書"),
    (
        "wan_listen",
        "security",
        "WAN 側から届く待ち受け（待ち受けと nftables）",
    ),
    (
        "forward",
        "security",
        "トンネルから入る転送の制限（nftables）",
    ),
    ("ssh", "security", "SSH の設定"),
    ("console", "security", "管理画面の待ち受けとパスワード"),
    ("files", "security", "秘密の値を持つファイルの権限"),
    ("sysctl", "security", "カーネルの設定（sysctl）"),
];

fn dur_text(secs: u64) -> String {
    if secs >= DAY {
        format!("{} 日 {} 時間", secs / DAY, secs % DAY / 3600)
    } else if secs >= 3600 {
        format!("{} 時間 {} 分", secs / 3600, secs % 3600 / 60)
    } else if secs >= 60 {
        format!("{} 分", secs / 60)
    } else {
        format!("{secs} 秒")
    }
}

fn speed_text(mbps: u64) -> String {
    if mbps >= 1000 && mbps % 1000 == 0 {
        format!("{} Gbps", mbps / 1000)
    } else if mbps >= 1000 {
        format!("{:.1} Gbps", mbps as f64 / 1000.0)
    } else {
        format!("{mbps} Mbps")
    }
}

fn bytes_text(v: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let g = v as f64 / GIB;
    if g >= 1.0 {
        format!("{g:.1} GiB")
    } else {
        format!("{:.0} MiB", v as f64 / (1024.0 * 1024.0))
    }
}

fn err_text(e: anyhow::Error) -> String {
    format!("{e:#}")
}

// ---- A. 動作 ---------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct Unit {
    id: String,
    load: String,
    active: String,
    sub: String,
    enabled: String,
    restarts: u32,
}

/// `systemctl show -p Id,LoadState,ActiveState,SubState,UnitFileState,NRestarts <unit>...` の出力。
fn parse_units(text: &str) -> Vec<Unit> {
    text.split("\n\n")
        .filter(|b| !b.trim().is_empty())
        .filter_map(|block| {
            let get = |key: &str| {
                block
                    .lines()
                    .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
                    .unwrap_or("")
                    .to_string()
            };
            let id = get("Id");
            (!id.is_empty()).then(|| Unit {
                id,
                load: get("LoadState"),
                active: get("ActiveState"),
                sub: get("SubState"),
                enabled: get("UnitFileState"),
                restarts: get("NRestarts").parse().unwrap_or(0),
            })
        })
        .collect()
}

/// `systemctl list-units --failed --no-legend --plain` の出力から、unit の名前を取り出す。
fn parse_failed(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| l.split_whitespace().find(|w| *w != "●"))
        .map(str::to_string)
        .collect()
}

/// 動いているはずの unit と、動いていないときの重さ。
struct Want {
    name: String,
    level: Level,
}

fn wanted_units(s: &Settings) -> Vec<Want> {
    let mut list = vec![Want {
        name: "mapex-net.service".into(),
        level: Level::Err,
    }];
    let mut push = |name: String, level: Level| list.push(Want { name, level });
    if s.datapath == Datapath::Xdp {
        push("mapex-run.service".into(), Level::Err);
    }
    if s.prefix.is_none() {
        push(format!("mapex-dhcpcd@{}.service", s.wan_iface), Level::Err);
    }
    if s.lan_services.needs_dnsmasq() {
        push("mapex-dnsmasq.service".into(), Level::Err);
    }
    if s.snmp.is_some() {
        push("mapex-snmpd.service".into(), Level::Warn);
    }
    if let Some(b) = &s.backup {
        push(
            format!("mapex-dhcpcd-backup@{}.service", b.iface),
            Level::Warn,
        );
    }
    push("mapex-console.service".into(), Level::Warn);
    push("chrony.service".into(), Level::Warn);
    list
}

fn judge_units(
    wants: &[Want],
    units: Result<Vec<Unit>, String>,
    failed: Result<Vec<String>, String>,
) -> Item {
    let mut j = Judge::new("units");
    match &units {
        Err(e) => j.unknown(format!("unit の状態を読めない：{e}")),
        Ok(units) => {
            for w in wants {
                let name = w.name.trim_end_matches(".service");
                let Some(u) = units.iter().find(|u| u.id == w.name) else {
                    j.unknown(format!("{name} の状態を読めない"));
                    continue;
                };
                if u.load == "not-found" {
                    j.raise(w.level, format!("{name} が導入されていない"));
                    j.action("crates/mapex/systemd/README.md の「導入の手順」で unit を導入する。");
                    continue;
                }
                if u.active != "active" {
                    j.raise(
                        w.level,
                        format!("{name} が動いていない（{}・{}）", u.active, u.sub),
                    );
                    j.action(format!(
                        "journalctl -u {name} で原因を確認し、sudo systemctl start {name} で起動する。起動の回数の制限で止まった場合は、先に sudo systemctl reset-failed {name} を実行する。"
                    ));
                } else {
                    j.note(format!("{name}：active（{}）", u.sub));
                }
                if u.enabled == "disabled" {
                    j.warn(format!(
                        "{name} の自動起動が無効（本体の再起動の後に起動しない）"
                    ));
                    j.action(format!(
                        "sudo systemctl enable {name} で自動起動を有効にする。"
                    ));
                }
                if u.restarts > 0 {
                    j.note(format!(
                        "{name} の自動の起動し直し：{} 回（unit を読み込んでからの合計）",
                        u.restarts
                    ));
                }
            }
        }
    }
    match failed {
        Err(e) => j.unknown(format!("失敗した unit の一覧を読めない：{e}")),
        Ok(list) if list.is_empty() => j.note("失敗した unit（systemctl --failed）：0"),
        Ok(list) => {
            let level = if list.iter().any(|u| u.starts_with("mapex-")) {
                Level::Err
            } else {
                Level::Warn
            };
            j.raise(level, format!("失敗した unit がある：{}", list.join("、")));
            j.action("systemctl status <unit> と journalctl -u <unit> で原因を確認する。");
        }
    }
    let n = wants.len();
    j.finish(format!(
        "設定で使う unit {n} 個がすべて active。失敗した unit は 0"
    ))
}

#[derive(Debug, Clone)]
struct IfInfo {
    /// 表示用の役割（WAN、LAN、セグメント srv、予備の回線）
    role: String,
    name: String,
    present: bool,
    carrier: Option<bool>,
    speed: Option<u64>,
    xdp: bool,
    xdp_mode: Option<String>,
    /// リンクが落ちているときの重さ
    link_level: Level,
}

fn judge_datapath(
    cfg_xdp: bool,
    cfg_native: bool,
    run_active: bool,
    forwarding: bool,
    state: &str,
    ifs: &[IfInfo],
) -> Item {
    let mut j = Judge::new("datapath");
    if !cfg_xdp {
        for i in ifs.iter().filter(|i| i.xdp) {
            j.warn(format!(
                "設定は通常経路（fallback）だが、{}（{}）に XDP が載っている",
                i.name, i.role
            ));
            j.action("mapex-run が動いていないか確認する（fallback では動かさない）。");
        }
        j.note(
            "設定（[datapath] mode）：fallback。転送は ip6tnl と nftables で行う（XDP より遅い）",
        );
        return j.finish("設定どおり、通常経路（fallback）で動作。XDP は使っていない");
    }
    j.note("設定（[datapath] mode）：xdp");
    if !run_active {
        j.err("mapex run が動いていない（XDP は載らず、通常経路に残したポートだけで転送する）");
        j.action(
            "journalctl -u mapex-run で原因を確認し、sudo systemctl reset-failed mapex-run の後に sudo systemctl start mapex-run で起動する（起動のときに WAN・LAN のリンクが数秒落ちる）。",
        );
    }
    for i in ifs {
        if !i.present {
            j.err(format!("{} の IF（{}）が無い", i.role, i.name));
            continue;
        }
        if !i.xdp {
            if run_active {
                j.err(format!("{}（{}）に XDP が載っていない", i.name, i.role));
                j.action("sudo systemctl restart mapex-run で載せ直す（WAN・LAN のリンクが数秒落ち、NAT 表が消える）。");
            }
            continue;
        }
        match i.xdp_mode.as_deref() {
            Some("native") => j.note(format!("{}（{}）：XDP（native）", i.name, i.role)),
            Some(mode) => {
                if cfg_native {
                    j.warn(format!(
                        "{}（{}）の XDP が native ではない（{mode}）",
                        i.name, i.role
                    ));
                } else {
                    j.warn(format!(
                        "{}（{}）の XDP が汎用モード（{mode}）。設定（xdp_mode）どおりだが、native より遅い",
                        i.name, i.role
                    ));
                }
            }
            None => j.unknown(format!("{}（{}）の XDP のモードを読めない", i.name, i.role)),
        }
    }
    if run_active && !forwarding {
        match state {
            "backup" => j.note("予備の回線に切り替わっているので、XDP の転送は止めている"),
            "no_prefix" => {
                j.note("プレフィックスが無いので、XDP は設定を入れずに通常経路へ渡している")
            }
            _ => j.warn("XDP は載っているが、転送が止まっている"),
        }
    }
    j.finish("XDP（native）が載り、XDP で転送中")
}

fn judge_link(ifs: &[IfInfo]) -> Item {
    let mut j = Judge::new("link");
    let mut parts = Vec::new();
    for i in ifs {
        if !i.present {
            j.raise(
                i.link_level,
                format!("{} の IF（{}）が無い", i.role, i.name),
            );
            continue;
        }
        if i.carrier != Some(true) {
            j.raise(
                i.link_level,
                format!("{}（{}）のリンクが落ちている", i.role, i.name),
            );
            j.action("ケーブルと、相手の機器（ONU・スイッチ）の電源とポートを確認する。");
            continue;
        }
        match i.speed {
            Some(mbps) if mbps < 1000 => {
                j.warn(format!(
                    "{}（{}）が {} でリンクしている",
                    i.role,
                    i.name,
                    speed_text(mbps)
                ));
                j.action(
                    "ケーブルの規格（Cat5e 以上。10G は Cat6A）と、相手のポートの速度を確認する。",
                );
            }
            Some(mbps) => {
                j.note(format!(
                    "{}（{}）：リンクあり、{}",
                    i.role,
                    i.name,
                    speed_text(mbps)
                ));
                parts.push(format!("{} {}", i.role, speed_text(mbps)));
            }
            None => {
                j.note(format!(
                    "{}（{}）：リンクあり（速度は読めない）",
                    i.role, i.name
                ));
                parts.push(format!("{} リンクあり", i.role));
            }
        }
    }
    j.finish(parts.join("・"))
}

fn judge_prefix(fixed: bool, present: bool, expires_in: Option<u64>, map_error: bool) -> Item {
    let mut j = Judge::new("prefix");
    let wan_action = "WAN のケーブルと ONU を確認する。journalctl -u 'mapex-dhcpcd@*' で DHCPv6 の記録を確認する。";
    if map_error {
        j.err("プレフィックスから MAP-E の値を計算できない（MAP ルールに合わない）");
        j.action("「MAP-E 設定」の画面でエラーの内容を確認し、設定ファイルの [map] を見直す。");
        return j.finish("");
    }
    if !present {
        j.err("プレフィックスを取得していない（IPv4 の転送ができない）");
        j.action(wan_action);
        return j.finish("");
    }
    if fixed {
        j.note("設定ファイル（[map] prefix）で固定している。DHCPv6-PD の期限は無い");
        return j.finish("固定で指定したプレフィックスを使用中");
    }
    match expires_in {
        None => {
            j.note("状態ファイルに期限が無い（mapex prefix set で手動で設定した値）");
            j.finish("取得済み（期限なし）")
        }
        Some(left) => {
            j.note(format!("状態ファイルの期限までの残り：{}", dur_text(left)));
            if left < 600 {
                j.err(format!(
                    "期限まで {}。更新できていない（期限を過ぎると転送が止まる）",
                    dur_text(left)
                ));
                j.action(wan_action);
            } else if left < 3600 {
                j.warn(format!(
                    "期限まで {}。更新（renew・rebind）が遅れている可能性がある",
                    dur_text(left)
                ));
                j.action(wan_action);
            }
            j.finish(format!("取得済み。期限まで {}", dur_text(left)))
        }
    }
}

#[derive(Debug, PartialEq)]
struct PingStat {
    sent: u32,
    received: u32,
    avg_ms: Option<f64>,
}

/// iputils の ping の出力から、送信・受信の数と、往復時間の平均を取り出す。
fn parse_ping(output: &str) -> Option<PingStat> {
    let line = output.lines().find(|l| l.contains("packets transmitted"))?;
    let mut words = line.split_whitespace();
    let sent = words.next()?.parse().ok()?;
    let received = line
        .split(',')
        .find(|p| p.contains("received"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    let avg_ms = output
        .lines()
        .find(|l| l.starts_with("rtt ") || l.starts_with("round-trip "))
        .and_then(|l| l.split('=').nth(1))
        .and_then(|v| v.trim().split('/').nth(1))
        .and_then(|v| v.parse().ok());
    Some(PingStat {
        sent,
        received,
        avg_ms,
    })
}

/// `result`：`diag::run_with` の戻り値。`fail`：応答が無いときの重さ。
fn judge_ping(
    id: &'static str,
    target: &str,
    via: &str,
    result: &Value,
    fail: Level,
    action: &str,
) -> Item {
    let mut j = Judge::new(id);
    j.note(format!(
        "ルーター自身から {target} へ ping を 2 回送信（{via}）"
    ));
    if result["ok"] != true {
        j.unknown("ping を実行できない（コマンドが無い、または起動に失敗した）");
        return j.finish("");
    }
    let output = result["output"].as_str().unwrap_or("");
    match parse_ping(output) {
        None => {
            let first = output.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
            j.raise(fail, format!("ping が失敗した：{}", first.trim()));
            j.action(action);
            j.finish("")
        }
        Some(st) if st.received == 0 => {
            j.raise(
                fail,
                format!("{target} から応答が無い（{} 回送信、応答 0）", st.sent),
            );
            j.action(action);
            j.finish("")
        }
        Some(st) => {
            let avg = st
                .avg_ms
                .map(|v| format!("、平均 {v:.1} ms"))
                .unwrap_or_default();
            if st.received < st.sent {
                j.warn(format!(
                    "{target} からの応答が一部だけ（{}/{}）",
                    st.received, st.sent
                ));
                j.action(action);
            }
            j.finish(format!(
                "{target} から応答あり（{}/{}{avg}）",
                st.received, st.sent
            ))
        }
    }
}

/// `result`：`diag::dns` の戻り値。`relay`：クエリ先が、ルーターの DNS の中継か。
fn judge_dns(server: &str, relay: bool, name: &str, result: &Value) -> Item {
    let mut j = Judge::new("dns");
    let action = if relay {
        "mapex-dnsmasq の状態（システムの画面）と、上流の DNS サーバー（LAN の画面）を確認する。プレフィックスの取得の前は、上流が無いので拒否（REFUSED）を返す。"
    } else {
        "/etc/resolv.conf の DNS サーバーと、そこへの経路を確認する。"
    };
    j.note(if relay {
        format!("クエリ先：{server}（ルーターの DNS の中継。LAN の端末と同じ経路）")
    } else {
        format!("クエリ先：{server}（DNS の中継が無効なので、ルーター自身の設定の DNS サーバー）")
    });
    let query = |qtype: &str| {
        result["queries"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|q| q["type"] == qtype)
            .cloned()
            .unwrap_or(Value::Null)
    };
    let a = query("A");
    if a["ok"] != true {
        j.err(format!(
            "{name} の A レコードを問い合わせたが、応答が無い：{}",
            a["error"].as_str().unwrap_or("")
        ));
        j.action(action);
        return j.finish("");
    }
    let rcode = a["rcode"].as_str().unwrap_or("");
    let records = a["records"].as_array().map_or(0, Vec::len);
    if rcode != "NOERROR" {
        j.err(format!("{name} の A レコードの応答が {rcode}"));
        j.action(action);
    } else if records == 0 {
        j.warn(format!("{name} の A レコードの応答が空"));
        j.action("[console] check_name に、A レコードのある名前を指定する。");
    }
    let aaaa = query("AAAA");
    if aaaa["ok"] == true {
        j.note(format!(
            "AAAA：{}（{} 件）",
            aaaa["rcode"].as_str().unwrap_or(""),
            aaaa["records"].as_array().map_or(0, Vec::len)
        ));
    }
    j.finish(format!(
        "{name} を解決できた（A {records} 件、{} ms）",
        a["elapsed_ms"].as_u64().unwrap_or(0)
    ))
}

/// `v`：`collect::time_sync` の戻り値。
fn judge_time(v: &Value) -> Item {
    let mut j = Judge::new("time");
    if v["available"] != true {
        j.unknown(format!(
            "chronyc tracking を読めない：{}",
            v["reason"].as_str().unwrap_or("")
        ));
        return j.finish("");
    }
    let offset = v["offset_secs"].as_f64().unwrap_or(0.0).abs();
    let stratum = v["stratum"].as_u64().unwrap_or(0);
    j.note(format!(
        "chronyc tracking：状態 {}、stratum {stratum}、ずれ {:.3} 秒",
        v["leap_status"].as_str().unwrap_or(""),
        offset
    ));
    let action = "chronyc sources で上流の状態を確認する。上流へは回線を経由するので、IPv4・IPv6 の疎通と名前解決を先に確認する。";
    if v["synced"] != true {
        j.err("時刻が同期していない");
        j.action(action);
    } else if offset >= 1.0 {
        j.warn(format!("時刻のずれが大きい（{offset:.1} 秒）"));
        j.action(action);
    }
    j.finish(format!(
        "同期済み（ずれ {:.1} ms、stratum {stratum}）",
        offset * 1000.0
    ))
}

fn has_rule(rules: &Value, pref: u32, iif: Option<&str>, table: u32) -> bool {
    let table = table.to_string();
    rules.as_array().into_iter().flatten().any(|r| {
        r["priority"].as_u64() == Some(u64::from(pref))
            && r["table"].as_str() == Some(table.as_str())
            && iif.is_none_or(|i| r["iif"].as_str() == Some(i))
    })
}

/// `nft list tables` の出力（`table inet mapex_fw` の形の行）。
fn parse_nft_tables(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            (w.next() == Some("table")).then_some(())?;
            Some((w.next()?.to_string(), w.next()?.to_string()))
        })
        .collect()
}

/// `has_params`：プレフィックスから MAP-E の値を計算できているか（できていなければ、トンネル用の
/// `ip rule` と NAT のテーブルは入らない）。
fn judge_routing(
    has_params: bool,
    lan: &str,
    rules: Result<Value, String>,
    tables: Result<Vec<(String, String)>, String>,
) -> Item {
    let mut j = Judge::new("routing");
    let restart = "sudo systemctl restart mapex-net で設定し直す（mapex のサービスがすべて起動し直され、通信が一度止まる）。";
    match &tables {
        Err(e) => j.unknown(format!("nftables のテーブルの一覧を読めない：{e}")),
        Ok(tables) => {
            let has =
                |family: &str, name: &str| tables.iter().any(|(f, n)| f == family && n == name);
            if has("inet", net::FW_TABLE) {
                j.note(format!("nftables：inet {} あり", net::FW_TABLE));
            } else {
                j.err(format!(
                    "nftables のテーブル inet {} が無い（ルーター自身宛ての通信の制限が入っていない）",
                    net::FW_TABLE
                ));
                j.action(restart);
            }
            if has_params {
                if has("ip", net::NAT_TABLE) {
                    j.note(format!("nftables：ip {} あり", net::NAT_TABLE));
                } else {
                    j.err(format!(
                        "nftables のテーブル ip {} が無い（通常経路の NAT が入っていない）",
                        net::NAT_TABLE
                    ));
                    j.action(restart);
                }
            }
        }
    }
    if !has_params {
        j.note("プレフィックスが無いあいだ、トンネル用の ip rule と NAT のテーブルは入らない（判定しない）");
        return j.finish(format!("nftables の {} あり", net::FW_TABLE));
    }
    match &rules {
        Err(e) => j.unknown(format!("ip rule を読めない：{e}")),
        Ok(rules) => {
            let checks = [
                (
                    net::RULE_PREF_LAN,
                    Some(lan),
                    "LAN から来た通信をトンネルへ送る",
                ),
                (
                    net::RULE_PREF_SELF,
                    None,
                    "ルーター自身の通信をトンネルへ送る",
                ),
            ];
            for (pref, iif, what) in checks {
                if has_rule(rules, pref, iif, net::ROUTE_TABLE) {
                    j.note(format!("ip rule：優先度 {pref}（{what}）あり"));
                } else {
                    j.err(format!("ip rule の優先度 {pref}（{what}）が無い"));
                    j.action(
                        "mapex run が 10 秒ごとに確認して入れ直す。繰り返し消える場合は、/etc/systemd/networkd.conf.d/10-mapex.conf（ManageForeignRoutingPolicyRules=no）があるか確認する。",
                    );
                }
            }
        }
    }
    j.finish("mapex の ip rule と nftables のテーブルは、すべて入っている")
}

/// 破棄のカウンターの履歴（1 秒ごと）。直近のあいだに増えた数を求める。
#[derive(Default)]
pub struct DropHistory {
    /// （時刻、lan_drop_full_* の合計、lan_drop_race）
    points: VecDeque<(Instant, u64, u64)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DropDelta {
    pub window_secs: u64,
    pub full: u64,
    pub race: u64,
}

impl DropHistory {
    pub fn push(&mut self, at: Instant, full: u64, race: u64) {
        while self
            .points
            .front()
            .is_some_and(|(t, _, _)| at.duration_since(*t) > DROP_WINDOW)
        {
            self.points.pop_front();
        }
        self.points.push_back((at, full, race));
    }

    /// 直近（最大 10 分）に増えた数。`mapex run` が起動し直すとカウンターは 0 に戻るので、減ったときは
    /// 戻った後の値を増えた分として数える。
    pub fn delta(&self, now: Instant) -> Option<DropDelta> {
        let recent: Vec<_> = self
            .points
            .iter()
            .filter(|(t, _, _)| now.duration_since(*t) <= DROP_WINDOW)
            .collect();
        let (first, last) = (recent.first()?, recent.last()?);
        let grow = |a: u64, b: u64| if b >= a { b - a } else { b };
        let (mut full, mut race) = (0, 0);
        for pair in recent.windows(2) {
            full += grow(pair[0].1, pair[1].1);
            race += grow(pair[0].2, pair[1].2);
        }
        Some(DropDelta {
            window_secs: last.0.duration_since(first.0).as_secs(),
            full,
            race,
        })
    }
}

struct NatUse {
    proto: &'static str,
    used: u64,
    shared: u64,
}

fn judge_nat(
    slots: u64,
    uses: &[NatUse],
    shared_max: u64,
    drops: Option<DropDelta>,
    full_total: u64,
    race_total: u64,
) -> Item {
    let mut j = Judge::new("nat");
    for u in uses {
        j.note(format!(
            "{}：{slots} ポート中 {} を使用、使い回しの通信 {} 件",
            u.proto, u.used, u.shared
        ));
    }
    let shared: u64 = uses.iter().map(|u| u.shared).sum();
    j.note(format!(
        "使い回しの通信の合計：{shared} 件（上限 {shared_max}）"
    ));
    j.note(format!(
        "mapex run の起動からの破棄：割り当てできず {full_total} 個（lan_drop_full_*）、やり直しの上限 {race_total} 個（lan_drop_race）"
    ));
    let action = "「接続機器」の画面で、使用ポートの多い端末を確認する。続く場合は、UDP のタイムアウト（[timeouts]）を短くする、使い回しの上限（[datapath] max_shared_conns）を増やす。";
    match drops {
        None => j.note("破棄の増加は、管理画面が状態を 2 回以上読んだ後に判定する"),
        Some(d) => {
            let window = dur_text(d.window_secs.max(1));
            if d.full > 0 {
                j.err(format!(
                    "直近 {window}のあいだに、NAT の割り当てができず、新しい通信のパケットを {} 個破棄した",
                    d.full
                ));
                j.action(action);
            }
            if d.race > 0 {
                j.warn(format!(
                    "直近 {window}のあいだに、割り当てのやり直しが上限を超え、パケットを {} 個破棄した（NAT 表が満杯のときにも増える）",
                    d.race
                ));
                j.action(action);
            }
            if d.full == 0 && d.race == 0 {
                j.note(format!("直近 {window}のあいだの破棄の増加：0"));
            }
        }
    }
    if shared_max > 0 && shared * 100 >= shared_max * 80 {
        j.warn(format!(
            "使い回しの通信が、上限の 80% を超えている（{shared}/{shared_max}）"
        ));
        j.action(action);
    }
    let used: Vec<String> = uses
        .iter()
        .map(|u| format!("{} {}", u.proto, u.used))
        .collect();
    j.finish(format!(
        "使用中のポート：{}（各 {slots} 中）。直近の破棄は 0",
        used.join("・")
    ))
}

fn judge_backup(on_backup: bool, run_active: bool, has_gateway: bool) -> Item {
    let mut j = Judge::new("backup");
    if on_backup {
        j.warn("予備の回線で動作中（主回線の監視が失敗している）");
        j.action("WAN のケーブルと ONU、プレフィックスの状態を確認する。主回線の監視が続けて成功すると、自動で切り戻す。");
    } else {
        j.note("現在の回線：主回線");
    }
    if !run_active {
        j.warn("mapex run が止まっている（そのあいだ、主回線の監視も切り替えも行わない）");
    }
    if !has_gateway {
        j.warn("予備の回線が既定の経路を受け取っていない（主回線が止まっても切り替えられない）");
        j.action("予備の回線の機器と、journalctl -u 'mapex-dhcpcd-backup@*' の記録を確認する。");
    } else {
        j.note("予備の回線：DHCP で既定の経路を受け取り済み");
    }
    j.finish("主回線で動作中。予備の回線は待機")
}

/// `state`：`mapex config status` の状態。`stale`：設定ファイルが変わったのに、読み直せていない。
fn judge_config(state: &str, stale: bool) -> Item {
    let mut j = Judge::new("config");
    match state {
        "idle" => j.note("mapex config status：idle"),
        "pending_confirm" => {
            j.warn("設定の適用が確認待ち（確定しなければ、時間切れで元の設定に戻る）");
            j.action("画面の上部の案内から、確定するか、元に戻す。");
        }
        "applying" => j.warn("設定を適用している途中"),
        "interrupted" => {
            j.err("設定の適用が途中で中断された");
            j.action("画面の上部の案内から「元に戻す」を実行する（SSH からは sudo mapex config rollback）。");
        }
        _ => j.unknown("設定の適用の状態（mapex config status）を読めない"),
    }
    if stale {
        j.err("設定ファイルが変更されたが、内容を読めない（管理画面は、前の設定で表示している）");
        j.action("sudo mapex config validate --file /etc/mapex/mapex.toml で、設定ファイルの誤りを確認する。");
    }
    j.finish("確認待ち・中断された適用は無い")
}

// ---- B. ホスト -------------------------------------------------------------

struct Fs {
    path: &'static str,
    total: u64,
    avail: u64,
    files: u64,
    files_free: u64,
}

fn statvfs(path: &'static str) -> Option<Fs> {
    let c = std::ffi::CString::new(path).ok()?;
    // SAFETY: statvfs は、渡した構造体に結果を書くだけ。失敗したときは読まない
    let st = unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut st) != 0 {
            return None;
        }
        st
    };
    let unit = st.f_frsize as u64;
    Some(Fs {
        path,
        total: st.f_blocks as u64 * unit,
        avail: st.f_bavail as u64 * unit,
        files: st.f_files as u64,
        files_free: st.f_favail as u64,
    })
}

fn judge_disk(list: &[Fs]) -> Item {
    let mut j = Judge::new("disk");
    if list.is_empty() {
        j.unknown("ファイルシステムの空きを読めない");
        return j.finish("");
    }
    let action = "sudo journalctl --vacuum-size=200M、sudo apt-get clean、sudo apt autoremove（古いカーネルの削除）で空きを作る。";
    let mut parts = Vec::new();
    for f in list.iter().filter(|f| f.total > 0) {
        let pct = f.avail * 100 / f.total;
        let text = format!(
            "{}：空き {}（{pct}%、全体 {}）",
            f.path,
            bytes_text(f.avail),
            bytes_text(f.total)
        );
        if pct < 3 {
            j.err(format!(
                "{} の空きが残り {pct}%（{}）",
                f.path,
                bytes_text(f.avail)
            ));
            j.action(action);
        } else if pct < 10 {
            j.warn(format!(
                "{} の空きが残り {pct}%（{}）",
                f.path,
                bytes_text(f.avail)
            ));
            j.action(action);
        } else {
            j.note(text);
        }
        if f.files > 0 && f.files_free * 100 / f.files < 5 {
            j.warn(format!("{} の inode の空きが 5% を下回っている", f.path));
            j.action(action);
        }
        parts.push(format!("{} の空き {pct}%", f.path));
    }
    j.finish(parts.join("、"))
}

fn judge_memory(
    mem_total: Option<u64>,
    mem_avail: Option<u64>,
    load: Option<[f64; 3]>,
    cpus: u64,
    uptime: Option<u64>,
) -> Item {
    let mut j = Judge::new("memory");
    let mut parts = Vec::new();
    match (mem_total, mem_avail) {
        (Some(total), Some(avail)) if total > 0 => {
            let pct = avail * 100 / total;
            if pct < 5 {
                j.err(format!(
                    "使えるメモリーが残り {pct}%（{}）",
                    bytes_text(avail)
                ));
            } else if pct < 10 {
                j.warn(format!(
                    "使えるメモリーが残り {pct}%（{}）",
                    bytes_text(avail)
                ));
            } else {
                j.note(format!(
                    "メモリー：使える量 {}（{pct}%、全体 {}）",
                    bytes_text(avail),
                    bytes_text(total)
                ));
            }
            if pct < 10 {
                j.action("ps aux --sort=-rss | head で、メモリーを使っているプロセスを確認する。");
            }
            parts.push(format!("メモリーの空き {pct}%"));
        }
        _ => j.unknown("/proc/meminfo を読めない"),
    }
    match load {
        Some([l1, l5, l15]) => {
            let n = cpus.max(1) as f64;
            if l5 > n * 2.0 {
                j.err(format!("負荷が高い（5 分の平均 {l5:.2}、CPU {cpus} 個）"));
            } else if l5 > n {
                j.warn(format!("負荷が高い（5 分の平均 {l5:.2}、CPU {cpus} 個）"));
            } else {
                j.note(format!(
                    "負荷（1・5・15 分の平均）：{l1:.2}・{l5:.2}・{l15:.2}（CPU {cpus} 個）"
                ));
            }
            if l5 > n {
                j.action("top で、CPU を使っているプロセスを確認する。XDP の転送の負荷は、この値には入らない。");
            }
            parts.push(format!("負荷 {l5:.2}"));
        }
        None => j.unknown("/proc/loadavg を読めない"),
    }
    if let Some(up) = uptime {
        j.note(format!("起動からの時間：{}", dur_text(up)));
        parts.push(format!("起動から {}", dur_text(up)));
    }
    j.finish(parts.join("、"))
}

#[derive(Debug, PartialEq, Eq)]
struct Updates {
    total: u32,
    security: u32,
}

/// `apt-get -s dist-upgrade` の出力（`Inst <パッケージ> ...` の行）を数える。
fn parse_apt_sim(text: &str) -> Updates {
    let inst: Vec<&str> = text.lines().filter(|l| l.starts_with("Inst ")).collect();
    Updates {
        total: inst.len() as u32,
        security: inst
            .iter()
            .filter(|l| l.to_ascii_lowercase().contains("security"))
            .count() as u32,
    }
}

/// `has_lists`：パッケージの一覧（apt update の結果）があるか。`age`：一覧の最終更新からの秒数。
fn judge_updates(sim: Result<Updates, String>, has_lists: bool, age: Option<u64>) -> Item {
    let mut j = Judge::new("updates");
    let up = match sim {
        Err(e) => {
            j.unknown(format!(
                "未適用の更新を数えられない（apt-get -s dist-upgrade）：{e}"
            ));
            return j.finish("");
        }
        Ok(up) => up,
    };
    if !has_lists {
        j.unknown(
            "パッケージの一覧が無い（apt update を実行していない）ので、更新の有無を判定できない",
        );
        j.action("sudo apt update を実行してから、もう一度診断する。");
        return j.finish("");
    }
    j.note(format!(
        "apt-get -s dist-upgrade（変更はしない）：更新 {} 件、うちセキュリティの更新 {} 件",
        up.total, up.security
    ));
    let apply = "保守の時間に sudo apt update && sudo apt upgrade を実行する。カーネルの更新の後は、本体の再起動が要る（再起動のあいだ、通信が止まる）。";
    if up.security > 0 {
        j.warn(format!(
            "セキュリティの更新が {} 件、未適用（更新は全部で {} 件）",
            up.security, up.total
        ));
        j.action(apply);
    }
    match age {
        Some(secs) if secs > 7 * DAY => {
            j.warn(format!(
                "パッケージの一覧の最終更新が {} 日前（新しい更新を判定できていない）",
                secs / DAY
            ));
            j.action("sudo apt update を実行する。自動更新が無効の場合は、「自動更新」の項目の対処を行う。");
        }
        Some(secs) => j.note(format!("パッケージの一覧の最終更新：{}前", dur_text(secs))),
        None => j.note("パッケージの一覧の最終更新の日時は読めない"),
    }
    if up.total > 0 {
        j.finish(format!(
            "未適用の更新 {} 件（セキュリティの更新は 0）",
            up.total
        ))
    } else {
        j.finish("未適用の更新は無い")
    }
}

/// `apt-config dump` の出力（`KEY "VALUE";` の形の行）。
fn parse_apt_config(text: &str) -> HashMap<String, String> {
    text.lines()
        .filter_map(|l| {
            let (key, value) = l.split_once(' ')?;
            let value = value.trim().strip_suffix(';')?.trim_matches('"');
            Some((key.to_string(), value.to_string()))
        })
        .collect()
}

/// `installed`：unattended-upgrade の実行ファイルがあるか。`timer`：apt-daily-upgrade.timer が active か。
fn judge_auto_update(
    conf: Result<HashMap<String, String>, String>,
    installed: bool,
    timer: Option<bool>,
) -> Item {
    let mut j = Judge::new("auto_update");
    let conf = match conf {
        Err(e) => {
            j.unknown(format!("apt の設定（apt-config dump）を読めない：{e}"));
            return j.finish("");
        }
        Ok(c) => c,
    };
    let on = |key: &str| conf.get(key).is_some_and(|v| v != "0" && !v.is_empty());
    let enable = "sudo apt install unattended-upgrades の後、sudo dpkg-reconfigure -plow unattended-upgrades で有効にする（/etc/apt/apt.conf.d/20auto-upgrades に、APT::Periodic::Update-Package-Lists \"1\"; と APT::Periodic::Unattended-Upgrade \"1\"; が入る）。";
    if !installed {
        j.warn("unattended-upgrades が導入されていない（セキュリティの更新が自動で入らない）");
        j.action(enable);
    }
    if !on("APT::Periodic::Update-Package-Lists") {
        j.warn("パッケージの一覧の自動更新（APT::Periodic::Update-Package-Lists）が無効");
        j.action(enable);
    } else {
        j.note("APT::Periodic::Update-Package-Lists：有効");
    }
    if !on("APT::Periodic::Unattended-Upgrade") {
        j.warn("自動更新（APT::Periodic::Unattended-Upgrade）が無効（セキュリティの更新が自動で入らない）");
        j.action(enable);
    } else {
        j.note("APT::Periodic::Unattended-Upgrade：有効");
    }
    match timer {
        Some(true) => j.note("apt-daily-upgrade.timer：active"),
        Some(false) => {
            j.warn("apt-daily-upgrade.timer が動いていない（自動更新が実行されない）");
            j.action("sudo systemctl enable --now apt-daily.timer apt-daily-upgrade.timer で有効にする。");
        }
        None => j.note("apt-daily-upgrade.timer の状態は読めない"),
    }
    if conf
        .get("Unattended-Upgrade::Automatic-Reboot")
        .is_some_and(|v| v == "true" || v == "1")
    {
        j.warn("更新の後に、自動で本体を再起動する設定（Unattended-Upgrade::Automatic-Reboot）。再起動のあいだ、通信が止まる");
        j.action("再起動の時刻（Unattended-Upgrade::Automatic-Reboot-Time）を、通信を使わない時間にする。または、自動の再起動を無効にして、手動で再起動する。");
    } else {
        j.note("更新の後の自動の再起動：無効（再起動が必要な更新は、「再起動の要否」に出る）");
    }
    j.finish("セキュリティの更新を自動で適用する設定。自動の再起動は無効")
}

fn judge_reboot(required: bool, pkgs: &[String]) -> Item {
    let mut j = Judge::new("reboot");
    j.note("/run/reboot-required の有無で判定");
    if required {
        let by = if pkgs.is_empty() {
            String::new()
        } else {
            format!("（{}）", pkgs.join("、"))
        };
        j.warn(format!("更新を有効にするために、本体の再起動が必要{by}"));
        j.action("保守の時間に、「システム」の画面の「本体の再起動」か、sudo reboot で再起動する（再起動のあいだ、通信が止まる）。");
    }
    j.finish("再起動が必要な更新は無い")
}

/// `iommu`：IOMMU が有効か（/sys/class/iommu に項目があるか）。
fn judge_boot(cmdline: Option<&str>, iommu: bool) -> Item {
    let mut j = Judge::new("boot");
    let Some(cmdline) = cmdline else {
        j.unknown("/proc/cmdline を読めない");
        return j.finish("");
    };
    let found = cmdline.split_whitespace().find(|w| {
        matches!(
            *w,
            "iommu.passthrough=1" | "intel_iommu=off" | "amd_iommu=off" | "iommu=pt" | "iommu=off"
        )
    });
    if let Some(opt) = found {
        j.note(format!("起動オプションに {opt} がある"));
        return j.finish(format!("{opt} で起動している"));
    }
    if !iommu {
        j.note("IOMMU は有効になっていない（/sys/class/iommu が空）");
        return j.finish("IOMMU は使われていない");
    }
    j.warn(
        "IOMMU が有効で、起動オプションに iommu.passthrough=1 が無い（XDP の転送が大幅に遅くなる）",
    );
    j.action("/etc/default/grub の GRUB_CMDLINE_LINUX_DEFAULT に iommu.passthrough=1 を足し、sudo update-grub の後に再起動する（手順は bench/fwd/README.md）。");
    j.finish("")
}

fn judge_cert(expires: Option<u64>, now: u64) -> Item {
    let mut j = Judge::new("cert");
    let Some(expires) = expires else {
        j.unknown("証明書の期限（cert.expires）を読めない");
        return j.finish("");
    };
    j.note("自己署名証明書。期限まで 30 日を切ると、管理画面の次の起動で作り直す");
    if expires <= now {
        j.err("証明書の期限が切れている");
        j.action("sudo systemctl restart mapex-console で作り直す（指紋が変わるので、ブラウザーの警告がもう一度出る）。");
        return j.finish("");
    }
    let days = (expires - now) / DAY;
    if days < 30 {
        j.warn(format!(
            "証明書の期限まで {days} 日（管理画面の次の起動で作り直され、指紋が変わる）"
        ));
        j.action("都合のよいときに sudo systemctl restart mapex-console で作り直し、ブラウザーの警告で新しい指紋を確認する。");
    }
    j.finish(format!("期限まで {days} 日"))
}

// ---- C. セキュリティ -------------------------------------------------------

/// 待ち受けているソケット（`ss -H -lntup` の 1 行）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Sock {
    proto: String,
    /// アドレス（`*`・`0.0.0.0`・`::` は全アドレス）
    addr: String,
    /// 束縛している IF（`%lan0` の部分）
    dev: Option<String>,
    port: u16,
    procs: Vec<String>,
}

fn parse_ss(text: &str) -> Vec<Sock> {
    text.lines()
        .filter_map(|line| {
            let w: Vec<&str> = line.split_whitespace().collect();
            let proto = *w.first()?;
            if proto != "tcp" && proto != "udp" {
                return None;
            }
            let (host, port) = w.get(4)?.rsplit_once(':')?;
            let port = port.parse().ok()?;
            let (addr, dev) = match host.split_once('%') {
                Some((a, d)) => (a, Some(d.to_string())),
                None => (host, None),
            };
            let addr = addr.trim_start_matches('[').trim_end_matches(']');
            // users:(("sshd",pid=1,fd=3),("systemd",pid=1,fd=4))
            let mut procs: Vec<String> = line
                .split("(\"")
                .skip(1)
                .filter_map(|p| p.split('"').next())
                .map(str::to_string)
                .collect();
            procs.sort();
            procs.dedup();
            Some(Sock {
                proto: proto.to_string(),
                addr: addr.to_string(),
                dev,
                port,
                procs,
            })
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Scope {
    Loopback,
    /// 全アドレス（IF を束縛していない）
    Wildcard,
    /// WAN 側の IF（WAN・トンネル・予備の回線）のアドレス、またはその IF に束縛
    WanSide(String),
    /// LAN 側・管理用の IF
    Inside,
}

/// WAN 側の IF と、そこに付いているアドレス。
struct Sides {
    wan_ifaces: Vec<String>,
    wan_addrs: Vec<(String, IpAddr)>,
}

fn scope(sock: &Sock, sides: &Sides) -> Scope {
    if let Some(dev) = &sock.dev {
        if dev == "lo" {
            return Scope::Loopback;
        }
        if sides.wan_ifaces.contains(dev) {
            return Scope::WanSide(dev.clone());
        }
    }
    let Ok(addr) = sock.addr.parse::<IpAddr>() else {
        // `*`（IPv4・IPv6 の両方）
        return if sock.dev.is_some() {
            Scope::Inside
        } else {
            Scope::Wildcard
        };
    };
    let addr = addr.to_canonical();
    if addr.is_unspecified() {
        return if sock.dev.is_some() {
            Scope::Inside
        } else {
            Scope::Wildcard
        };
    }
    if addr.is_loopback() {
        return Scope::Loopback;
    }
    match sides
        .wan_addrs
        .iter()
        .find(|(_, a)| a.to_canonical() == addr)
    {
        Some((iface, _)) => Scope::WanSide(iface.clone()),
        None => Scope::Inside,
    }
}

fn sock_label(s: &Sock) -> String {
    if s.procs.is_empty() {
        format!("{} {}", s.proto, s.port)
    } else {
        format!("{} {}（{}）", s.proto, s.port, s.procs.join("・"))
    }
}

fn labels<'a>(socks: impl Iterator<Item = &'a Sock>) -> String {
    let set: BTreeSet<String> = socks.map(sock_label).collect();
    set.into_iter().collect::<Vec<_>>().join("、")
}

/// nftables の `inet mapex_fw` の、WAN 側からのルーター自身宛ての通信の制限を確認した結果。
#[derive(Debug, Default, PartialEq, Eq)]
struct FwCheck {
    /// input のチェーンに、WAN の IF から in_wan への振り分けがある
    wan_jump: bool,
    /// input のチェーンに、トンネルの IF からの通信を破棄する規則がある
    tunnel_drop: bool,
    /// 予備の回線の IF から in_backup への振り分けがある（予備の回線が無ければ None）
    backup_jump: Option<bool>,
    /// input のチェーンの、WAN 側の通信に当たりうる「通す」規則（lo・応答以外）
    early_accept: Vec<String>,
    /// in_wan の末尾が、条件の無い破棄になっている
    final_drop: bool,
    /// in_wan の、設計に無い「通す」規則
    unexpected: Vec<String>,
}

impl FwCheck {
    fn sound(&self) -> bool {
        self.wan_jump
            && self.tunnel_drop
            && self.backup_jump != Some(false)
            && self.early_accept.is_empty()
            && self.final_drop
            && self.unexpected.is_empty()
    }
}

/// チェーンの規則（`expr` の配列）を、並んでいる順に返す。
fn chain_rules<'a>(json: &'a Value, chain: &str) -> Vec<&'a [Value]> {
    json["nftables"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|item| &item["rule"])
        .filter(|r| r["chain"].as_str() == Some(chain))
        .filter_map(|r| r["expr"].as_array().map(Vec::as_slice))
        .collect()
}

/// 規則の条件（match）の一覧。（左辺の名前、右辺）
fn matches(expr: &[Value]) -> Vec<(String, &Value)> {
    expr.iter()
        .filter_map(|e| {
            let m = e.get("match")?;
            let left = &m["left"];
            let name = if let Some(p) = left.get("payload") {
                format!(
                    "{} {}",
                    p["protocol"].as_str().unwrap_or("?"),
                    p["field"].as_str().unwrap_or("?")
                )
            } else if let Some(k) = left.get("meta") {
                format!("meta {}", k["key"].as_str().unwrap_or("?"))
            } else if let Some(k) = left.get("ct") {
                format!("ct {}", k["key"].as_str().unwrap_or("?"))
            } else {
                "?".to_string()
            };
            Some((name, &m["right"]))
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict<'a> {
    Accept,
    Drop,
    Jump(&'a str),
    Other,
}

fn verdict(expr: &[Value]) -> Verdict<'_> {
    for e in expr {
        if e.get("accept").is_some() {
            return Verdict::Accept;
        }
        if e.get("drop").is_some() || e.get("reject").is_some() {
            return Verdict::Drop;
        }
        if let Some(t) = e
            .get("jump")
            .or_else(|| e.get("goto"))
            .and_then(|j| j["target"].as_str())
        {
            return Verdict::Jump(t);
        }
    }
    Verdict::Other
}

/// 右辺の値（1 つの値か、集合）を並べる。
fn right_values(right: &Value) -> Vec<String> {
    let text = |v: &Value| match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    match right {
        Value::Array(a) => a.iter().map(text).collect(),
        Value::Object(o) => match o.get("set").and_then(Value::as_array) {
            Some(a) => a.iter().map(text).collect(),
            None => vec![right.to_string()],
        },
        other => vec![text(other)],
    }
}

/// 規則を、読める形の 1 行にする（設計に無い規則の表示用）。アドレスは書かない。
fn describe(expr: &[Value]) -> String {
    let mut parts: Vec<String> = matches(expr)
        .into_iter()
        .map(|(name, right)| {
            if name.ends_with("addr") {
                format!("{name} <アドレス>")
            } else {
                format!("{name} {}", right_values(right).join(","))
            }
        })
        .collect();
    parts.push(
        match verdict(expr) {
            Verdict::Accept => "accept",
            Verdict::Drop => "drop",
            Verdict::Jump(t) => t,
            Verdict::Other => "",
        }
        .to_string(),
    );
    parts.retain(|p| !p.is_empty());
    parts.join(" ")
}

fn iif_of<'a>(expr: &'a [Value]) -> Option<Vec<String>> {
    matches(expr)
        .into_iter()
        .find(|(name, _)| name == "meta iifname" || name == "meta iif")
        .map(|(_, right)| right_values(right))
}

/// `nft -j list table inet mapex_fw` の出力から、WAN 側からのルーター自身宛ての通信の制限を確認する。
fn check_fw(json: &Value, wan: &str, tunnel: &str, backup: Option<&str>) -> FwCheck {
    let mut c = FwCheck {
        backup_jump: backup.map(|_| false),
        ..FwCheck::default()
    };
    let wan_side: Vec<&str> = [Some(wan), Some(tunnel), backup]
        .into_iter()
        .flatten()
        .collect();
    for expr in chain_rules(json, "input") {
        let iif = iif_of(expr);
        let only = |name: &str| iif.as_ref().is_some_and(|v| v.len() == 1 && v[0] == name);
        match verdict(expr) {
            Verdict::Jump("in_wan") if only(wan) => c.wan_jump = true,
            Verdict::Drop if only(tunnel) => c.tunnel_drop = true,
            Verdict::Jump("in_backup") if backup.is_some_and(only) => c.backup_jump = Some(true),
            Verdict::Accept if !(c.wan_jump && c.tunnel_drop && c.backup_jump != Some(false)) => {
                // WAN 側の振り分け・破棄より前にある「通す」規則。lo と、応答（ct state）だけが設計どおり。
                // LAN 側・管理用の IF に限った規則は、WAN 側の通信には当たらない
                let m = matches(expr);
                let reply = m.len() == 1
                    && m[0].0 == "ct state"
                    && right_values(m[0].1)
                        .iter()
                        .all(|v| v == "established" || v == "related");
                let inside = iif
                    .as_ref()
                    .is_some_and(|v| v.iter().all(|i| !wan_side.contains(&i.as_str())));
                if !reply && !inside {
                    c.early_accept.push(describe(expr));
                }
            }
            _ => {}
        }
    }
    let in_wan = chain_rules(json, "in_wan");
    c.final_drop = in_wan
        .last()
        .is_some_and(|e| verdict(e) == Verdict::Drop && matches(e).is_empty());
    for expr in &in_wan {
        match verdict(expr) {
            Verdict::Drop => {}
            Verdict::Accept => {
                let m = matches(expr);
                let find = |name: &str| m.iter().find(|(n, _)| n == name).map(|(_, r)| *r);
                let expected = if let Some(types) = find("icmpv6 type") {
                    // 近隣探索・RA・エラーだけ。echo-request（ping）は通さない設計
                    !right_values(types)
                        .iter()
                        .any(|t| t == "echo-request" || t == "128")
                } else if let Some(port) = find("udp dport") {
                    // DHCPv6 クライアント宛て
                    right_values(port) == ["546"]
                } else {
                    // BR からの IPv4-in-IPv6
                    find("ip6 saddr").is_some() && find("meta l4proto").is_some()
                };
                if !expected {
                    c.unexpected.push(describe(expr));
                }
            }
            _ => c.unexpected.push(describe(expr)),
        }
    }
    c
}

/// WAN 側の IF で、設計どおりに届く待ち受けか（DHCPv6 クライアント、予備の回線の DHCP クライアント）。
fn expected_wan_sock(sock: &Sock, iface: &str, backup: Option<&str>) -> bool {
    sock.proto == "udp" && (sock.port == 546 || (backup == Some(iface) && sock.port == 68))
}

/// `fw`：Err は nftables を読めない、Ok(None) はテーブルが無い。
fn judge_wan_listen(
    socks: &Result<Vec<Sock>, String>,
    fw: &Result<Option<FwCheck>, String>,
    sides: &Sides,
    wan: &str,
    backup: Option<&str>,
) -> Item {
    let mut j = Judge::new("wan_listen");
    let restart = "sudo systemctl restart mapex-net で規則を入れ直す（mapex のサービスがすべて起動し直され、通信が一度止まる）。直らなければ、sudo nft list table inet mapex_fw と journalctl -u mapex-net を確認する。";
    let empty = Vec::new();
    let list = match socks {
        Ok(list) => list,
        Err(e) => {
            j.unknown(format!("待ち受けの一覧（ss）を読めない：{e}"));
            &empty
        }
    };
    let wildcard: Vec<&Sock> = list
        .iter()
        .filter(|s| scope(s, sides) == Scope::Wildcard)
        .collect();
    let wan_side: Vec<(&Sock, String)> = list
        .iter()
        .filter_map(|s| match scope(s, sides) {
            Scope::WanSide(iface) => Some((s, iface)),
            _ => None,
        })
        .collect();
    let stray: Vec<&Sock> = wan_side
        .iter()
        .filter(|(s, iface)| !expected_wan_sock(s, iface, backup))
        .map(|(s, _)| *s)
        .collect();
    let mut sound = false;
    match fw {
        Err(e) => j.unknown(format!("nftables の規則を読めない：{e}")),
        Ok(None) => {
            j.err(format!(
                "nftables のテーブル inet {} が無く、WAN 側からルーター自身宛ての通信を制限していない",
                net::FW_TABLE
            ));
            j.action(restart);
        }
        Ok(Some(c)) => {
            sound = c.sound();
            if !c.wan_jump {
                j.err(format!(
                    "nftables の input に、WAN の IF（{wan}）の通信を in_wan へ振り分ける規則が無い"
                ));
            }
            if !c.final_drop {
                j.err("nftables の in_wan の末尾に、残りをすべて破棄する規則が無い");
            }
            if !c.tunnel_drop {
                j.err("nftables の input に、トンネルから届くルーター自身宛ての通信を破棄する規則が無い");
            }
            if c.backup_jump == Some(false) {
                j.err("nftables の input に、予備の回線の IF の通信を in_backup へ振り分ける規則が無い");
            }
            for r in &c.early_accept {
                j.err(format!(
                    "nftables の input に、WAN 側の制限より前に通す規則がある：{r}"
                ));
            }
            for r in &c.unexpected {
                j.err(format!("nftables の in_wan に、設計に無い規則がある：{r}"));
            }
            if sound {
                j.note("nftables（inet mapex_fw）：WAN の IF から通すのは、ICMPv6 の近隣探索・RA・エラー、DHCPv6 クライアント宛て（UDP 546）、BR からの IPv4-in-IPv6 だけ。残りは破棄する。トンネルから届くルーター自身宛ての通信は、すべて破棄する");
            } else {
                j.action(restart);
            }
        }
    }
    if !wildcard.is_empty() {
        let text = labels(wildcard.iter().copied());
        if sound {
            j.note(format!(
                "全アドレスで待ち受けているサービス（WAN 側からは nftables が破棄する）：{text}"
            ));
        } else if fw.is_ok() {
            j.err(format!(
                "全アドレスで待ち受けていて、WAN 側から届く可能性があるサービス：{text}"
            ));
        } else {
            j.note(format!("全アドレスで待ち受けているサービス：{text}"));
        }
    }
    let expected: Vec<&Sock> = wan_side
        .iter()
        .filter(|(s, iface)| expected_wan_sock(s, iface, backup))
        .map(|(s, _)| *s)
        .collect();
    if !expected.is_empty() {
        j.note(format!(
            "WAN 側の IF で待ち受けているクライアント（設計どおり）：{}",
            labels(expected.iter().copied())
        ));
    }
    if !stray.is_empty() {
        let text = labels(stray.iter().copied());
        if sound {
            j.warn(format!(
                "WAN 側の IF のアドレスで待ち受けているサービスがある（nftables が破棄している）：{text}"
            ));
        } else {
            j.err(format!(
                "WAN 側の IF のアドレスで待ち受けているサービスがある：{text}"
            ));
        }
        j.action(
            "そのサービスの待ち受けを、LAN 側のアドレスに限定する。使っていないサービスは止める。",
        );
    }
    let services = labels(wildcard.iter().copied())
        .split('、')
        .filter(|s| !s.is_empty())
        .count();
    let base = "WAN 側から届くのは、DHCPv6 クライアントと ICMPv6 の一部だけ";
    j.finish(if services == 0 {
        format!("{base}。WAN 側で待ち受けているサービスは無い")
    } else {
        format!("{base}。全アドレスで待ち受けているサービス {services} 件は、nftables が破棄する")
    })
}

/// nftables の `inet mapex_fw` の forward の、トンネルの IF から入る転送の制限を確認した結果。
#[derive(Debug, Default, PartialEq, Eq)]
struct FwdCheck {
    /// トンネルの IF から入る転送を、条件なしで破棄する規則がある
    tunnel_drop: bool,
    /// その規則より前にある、トンネルから入る転送に当たりうる「通す」規則（応答だけを通す規則は除く）
    early_accept: Vec<String>,
    /// カウンター forward_tunnel_dropped の値（パケット数）
    dropped: Option<u64>,
}

impl FwdCheck {
    fn sound(&self) -> bool {
        self.tunnel_drop && self.early_accept.is_empty()
    }
}

/// `nft -j list table inet mapex_fw` の出力から、トンネルの IF から入る転送の制限を確認する。
fn check_forward(json: &Value, tunnel: &str) -> FwdCheck {
    let mut c = FwdCheck::default();
    for expr in chain_rules(json, "forward") {
        // 入力の IF を限らない規則と、トンネルの IF を含む規則だけが、トンネルから入る転送に当たる
        let iif = iif_of(expr);
        if iif.as_ref().is_some_and(|v| !v.iter().any(|i| i == tunnel)) {
            continue;
        }
        let only_tunnel = iif.as_ref().is_some_and(|v| v.len() == 1);
        let m = matches(expr);
        match verdict(expr) {
            Verdict::Drop if only_tunnel && m.len() == 1 => {
                c.tunnel_drop = true;
                break;
            }
            Verdict::Accept => {
                // 応答（ct state established・related）だけを通す規則は、設計どおり
                let rest: Vec<_> = m
                    .iter()
                    .filter(|(n, _)| n != "meta iifname" && n != "meta iif")
                    .collect();
                let reply = rest.len() == 1
                    && rest[0].0 == "ct state"
                    && right_values(rest[0].1)
                        .iter()
                        .all(|v| v == "established" || v == "related");
                if !reply {
                    c.early_accept.push(describe(expr));
                }
            }
            _ => {}
        }
    }
    c.dropped = json["nftables"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|item| &item["counter"])
        .find(|v| v["name"].as_str() == Some("forward_tunnel_dropped"))
        .and_then(|v| v["packets"].as_u64());
    c
}

/// `fw`：Err は nftables を読めない、Ok(None) はテーブルが無い。
fn judge_forward(fw: &Result<Option<FwdCheck>, String>) -> Item {
    let mut j = Judge::new("forward");
    let restart = "sudo systemctl restart mapex-net で規則を入れ直す（mapex のサービスがすべて起動し直され、通信が一度止まる）。実行ファイルが古い（この規則を入れない版の）場合は、更新してから起動し直す。";
    match fw {
        Err(e) => j.unknown(format!("nftables の規則を読めない：{e}")),
        Ok(None) => {
            j.err(format!(
                "nftables のテーブル inet {} が無く、トンネルから入る転送を制限していない",
                net::FW_TABLE
            ));
            j.action(restart);
        }
        Ok(Some(c)) => {
            if !c.tunnel_drop {
                j.err("nftables の forward に、トンネルの IF から入る転送を破棄する規則（forward_tunnel_dropped）が無い。XDP を載せていないあいだ、外から LAN の端末宛てに始まる通信が転送される");
            }
            for r in &c.early_accept {
                j.err(format!(
                    "nftables の forward に、トンネルから入る転送を通す、設計に無い規則がある：{r}"
                ));
            }
            if c.sound() {
                j.note("nftables（inet mapex_fw）の forward：トンネルの IF から入る転送は、LAN 側から始まった通信の応答（established・related）だけ通し、残りは forward_tunnel_dropped に数えて破棄する");
                if let Some(n) = c.dropped {
                    j.note(format!(
                        "破棄したパケット（forward_tunnel_dropped。mapex-net の起動から）：{n} 個"
                    ));
                }
            } else {
                j.action(restart);
            }
        }
    }
    j.finish("トンネルから入る転送は、応答だけ通している（外から始まる通信は破棄する）")
}

/// `sshd -T` の出力（`キー 値` の行。キーは小文字）。
fn parse_sshd(text: &str) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for line in text.lines() {
        if let Some((key, value)) = line.trim().split_once(' ') {
            map.entry(key.to_ascii_lowercase())
                .or_default()
                .push(value.trim().to_string());
        }
    }
    map
}

fn judge_ssh(
    conf: Result<HashMap<String, Vec<String>>, String>,
    socks: Option<&[Sock]>,
    sides: &Sides,
) -> Item {
    let mut j = Judge::new("ssh");
    let conf = match conf {
        Err(e) => {
            j.unknown(format!("sshd -T で、有効な設定を読めない：{e}"));
            return j.finish("");
        }
        Ok(c) => c,
    };
    let get = |key: &str| {
        conf.get(key)
            .and_then(|v| v.first())
            .map(String::as_str)
            .unwrap_or("")
    };
    let edit = "/etc/ssh/sshd_config.d/ に設定のファイルを置き、sudo sshd -t で確認してから sudo systemctl reload ssh で反映する。変更の前に、公開鍵でログインできることを確認する。";
    match get("passwordauthentication") {
        "no" => j.note("PasswordAuthentication no（パスワードでのログインは無効）"),
        "yes" => {
            j.err("SSH のパスワード認証が有効（PasswordAuthentication yes）");
            j.action(format!("PasswordAuthentication no にする。{edit}"));
        }
        _ => j.unknown("PasswordAuthentication の値を読めない"),
    }
    if get("permitemptypasswords") == "yes" {
        j.err("空のパスワードでのログインを許可している（PermitEmptyPasswords yes）");
        j.action(format!("PermitEmptyPasswords no にする。{edit}"));
    }
    if get("kbdinteractiveauthentication") == "yes"
        || get("challengeresponseauthentication") == "yes"
    {
        j.warn("キーボード対話の認証が有効（KbdInteractiveAuthentication yes。PAM を経由して、パスワードでログインできることがある）");
        j.action(format!("KbdInteractiveAuthentication no にする。{edit}"));
    }
    let root = get("permitrootlogin");
    match root {
        "yes" => {
            j.warn("root のログインを許可している（PermitRootLogin yes）");
            j.action(format!(
                "PermitRootLogin no（または prohibit-password）にする。{edit}"
            ));
        }
        "" => j.unknown("PermitRootLogin の値を読めない"),
        v => j.note(format!("PermitRootLogin {v}")),
    }
    if get("pubkeyauthentication") == "yes" {
        j.note("PubkeyAuthentication yes（公開鍵の認証）");
    }
    let ports: Vec<u16> = conf
        .get("port")
        .map(|v| v.iter().filter_map(|p| p.parse().ok()).collect())
        .filter(|v: &Vec<u16>| !v.is_empty())
        .unwrap_or_else(|| vec![22]);
    match socks {
        None => j.note("待ち受けのアドレスは読めない（ss を実行できない）"),
        Some(socks) => {
            let mine: Vec<&Sock> = socks
                .iter()
                .filter(|s| s.proto == "tcp" && ports.contains(&s.port))
                .collect();
            if mine.is_empty() {
                j.note(format!(
                    "TCP {} の待ち受けは見つからない",
                    ports
                        .iter()
                        .map(u16::to_string)
                        .collect::<Vec<_>>()
                        .join("・")
                ));
            }
            let mut seen = BTreeSet::new();
            for s in mine {
                match scope(s, sides) {
                    Scope::WanSide(iface) => {
                        if seen.insert(format!("wan {iface} {}", s.port)) {
                            j.warn(format!(
                                "SSH が、WAN 側の IF（{iface}）のアドレスで待ち受けている（TCP {}）",
                                s.port
                            ));
                            j.action(format!(
                                "ListenAddress を LAN 側のアドレスに限定する。{edit}"
                            ));
                        }
                    }
                    Scope::Wildcard => {
                        if seen.insert(format!("any {}", s.port)) {
                            j.note(format!(
                                "待ち受け：全アドレスの TCP {}（WAN・トンネルからは nftables が破棄する。LAN 側と管理用の IF からは届く）",
                                s.port
                            ));
                        }
                    }
                    Scope::Loopback | Scope::Inside => {
                        if seen.insert(format!("{} {}", s.addr, s.port)) {
                            j.note(format!("待ち受け：{} の TCP {}", s.addr, s.port));
                        }
                    }
                }
            }
        }
    }
    j.finish(format!(
        "パスワード認証は無効（公開鍵だけ）。root のログインは {root}"
    ))
}

/// `passwd_age`：パスワードのファイルの最終更新からの秒数。`legacy_left`：以前の置き場所にファイルが残っている。
fn judge_console(
    port: u16,
    socks: Option<&[Sock]>,
    sides: &Sides,
    mgmt_addrs: &[IpAddr],
    passwd_age: Option<u64>,
    legacy_left: bool,
) -> Item {
    let mut j = Judge::new("console");
    let listen = "設定ファイルの [console] listen を、LAN 側のアドレスだけにして、sudo systemctl restart mapex-console で反映する。";
    match socks {
        None => j.unknown("待ち受けのアドレスを読めない（ss を実行できない）"),
        Some(socks) => {
            let mut seen = BTreeSet::new();
            for s in socks.iter().filter(|s| s.proto == "tcp" && s.port == port) {
                if !seen.insert((s.addr.clone(), s.dev.clone())) {
                    continue;
                }
                match scope(s, sides) {
                    Scope::Wildcard => {
                        j.err(format!(
                            "管理画面が、全アドレスで待ち受けている（TCP {port}）"
                        ));
                        j.action(listen);
                    }
                    Scope::WanSide(iface) => {
                        j.err(format!(
                            "管理画面が、WAN 側の IF（{iface}）のアドレスで待ち受けている（TCP {port}）"
                        ));
                        j.action(listen);
                    }
                    Scope::Loopback => j.note(format!("待ち受け：{}（TCP {port}）", s.addr)),
                    Scope::Inside => {
                        let mgmt = s
                            .addr
                            .parse::<IpAddr>()
                            .is_ok_and(|a| mgmt_addrs.contains(&a));
                        if mgmt {
                            j.warn(format!(
                                "管理画面が、管理用の IF のアドレス（{}）で待ち受けている（nftables は、管理用の IF で管理画面のポートを通していない）",
                                s.addr
                            ));
                            j.action(listen);
                        } else {
                            j.note(format!("待ち受け：{}（TCP {port}。LAN 側）", s.addr));
                        }
                    }
                }
            }
            if seen.is_empty() {
                j.unknown(format!("TCP {port} の待ち受けが、一覧（ss）に見つからない"));
            }
        }
    }
    match passwd_age {
        None => j.unknown("管理者パスワードのファイルの更新日時を読めない"),
        Some(age) if age > 365 * DAY => {
            j.warn(format!(
                "管理者パスワードを、{} 日のあいだ変更していない",
                age / DAY
            ));
            j.action("「システム」の画面の「管理者パスワードの変更」で変更する。");
        }
        Some(age) => j.note(format!(
            "管理者パスワードの最終変更：{}前（argon2id のハッシュで保存。1 年を超えると注意にする）",
            dur_text(age)
        )),
    }
    if legacy_left {
        j.warn(format!(
            "以前の置き場所（{}）に、パスワードのファイルが残っている",
            auth::LEGACY_PASSWD_FILE
        ));
        j.action(format!(
            "画面から管理者パスワードを変更した後に、sudo rm {} で消す。",
            auth::LEGACY_PASSWD_FILE
        ));
    }
    j.finish(match passwd_age {
        Some(age) => format!(
            "待ち受けは LAN 側のアドレスだけ。管理者パスワードの最終変更は {}前",
            dur_text(age)
        ),
        None => "待ち受けは LAN 側のアドレスだけ".to_string(),
    })
}

/// 権限を確認するファイル。
struct FileCheck {
    path: PathBuf,
    /// 権限とファイルの持ち主の uid（無ければ None）
    meta: Option<(u32, u32)>,
    /// 立っていてはいけない権限のビット
    forbidden: u32,
    level: Level,
    /// 立っていたときの説明
    why: &'static str,
}

fn judge_files(list: &[FileCheck]) -> Item {
    let mut j = Judge::new("files");
    let mut checked = 0;
    for f in list {
        let Some((mode, uid)) = f.meta else {
            continue;
        };
        checked += 1;
        let path = f.path.display();
        let mode = mode & 0o777;
        if mode & f.forbidden != 0 {
            j.raise(f.level, format!("{path} の権限が {mode:03o}（{}）", f.why));
            j.action(format!(
                "sudo chmod {:03o} {path} で、権限を絞る。",
                mode & !f.forbidden
            ));
        } else {
            j.note(format!("{path}：{mode:03o}"));
        }
        if uid != 0 {
            j.warn(format!("{path} の持ち主が root ではない（uid {uid}）"));
            j.action(format!(
                "sudo chown root:root {path} で、持ち主を root にする。"
            ));
        }
    }
    if checked == 0 {
        j.unknown("確認するファイルが見つからない");
    }
    j.finish(format!(
        "パスワード・鍵・設定のファイル {checked} 個の権限は、設計どおり"
    ))
}

/// 確認する sysctl の値。
struct Sysctl {
    key: String,
    actual: Option<String>,
    want: &'static str,
    level: Level,
    /// 違っていたときの影響
    why: &'static str,
}

fn judge_sysctl(checks: &[Sysctl], notes: Vec<String>) -> Item {
    let mut j = Judge::new("sysctl");
    for c in checks {
        match c.actual.as_deref() {
            None => j.unknown(format!("{} を読めない", c.key)),
            Some(v) if v == c.want => j.note(format!("{} = {v}（設計どおり）", c.key)),
            Some(v) => {
                j.raise(
                    c.level,
                    format!("{} = {v}（設計は {}。{}）", c.key, c.want, c.why),
                );
                j.action("sudo systemctl restart mapex-net で設定し直す（mapex のサービスがすべて起動し直され、通信が一度止まる）。元に戻る場合は、/etc/sysctl.d のほかの設定が上書きしていないか確認する。");
            }
        }
    }
    for n in notes {
        j.note(n);
    }
    j.finish(format!(
        "mapex が設定する {} 個の値は、設計どおり",
        checks.len()
    ))
}

// ---- 読み取り --------------------------------------------------------------

/// 点検のあいだ変わらない値。
struct Env {
    loaded: Arc<Loaded>,
    bpf: Arc<Result<collect::Bpf, String>>,
    net_state: PathBuf,
    port: u16,
    /// 証明書・パスワード・保留中の設定の置き場所
    state_dir: PathBuf,
    /// `mapex config` の状態の置き場所
    config_state_dir: PathBuf,
    console_path: PathBuf,
    passwd_file: PathBuf,
    legacy_left: bool,
    cfg_state: String,
    config_stale: bool,
    drops: Option<DropDelta>,
    now: u64,
}

impl Env {
    fn new(app: &App) -> Self {
        let loaded = app.loaded.read().unwrap().clone();
        let (passwd_file, legacy_left) = app.auth.passwd_files();
        Self {
            config_stale: conf::mtime(&app.config_path) != loaded.mtime,
            loaded,
            bpf: app.bpf.read().unwrap().clone(),
            net_state: app.net_state.clone(),
            port: app.port,
            state_dir: app.state_dir.clone(),
            config_state_dir: app.cli.state_dir(),
            console_path: app.console_path.clone(),
            passwd_file,
            legacy_left,
            cfg_state: app.cfg_status.lock().unwrap()["state"]
                .as_str()
                .unwrap_or("unknown")
                .to_string(),
            drops: app.selfcheck.drops.lock().unwrap().delta(Instant::now()),
            now: crate::prefix::now(),
        }
    }

    fn s(&self) -> &Settings {
        &self.loaded.settings
    }

    fn ctx(&self) -> collect::Ctx<'_> {
        collect::Ctx {
            loaded: &self.loaded,
            net_state: &self.net_state,
            bpf: &self.bpf,
        }
    }

    fn xdp(&self) -> bool {
        self.s().datapath == Datapath::Xdp
    }

    /// この設定で、点検する項目か。
    fn applies(&self, id: &str) -> bool {
        match id {
            "nat" | "nic" | "boot" => self.xdp(),
            "backup" => self.s().backup.is_some(),
            _ => true,
        }
    }

    fn sides(&self) -> Sides {
        let s = self.s();
        let wan_ifaces: Vec<String> = [Some(s.wan_iface.clone()), Some(TUNNEL_IFACE.to_string())]
            .into_iter()
            .flatten()
            .chain(s.backup.as_ref().map(|b| b.iface.clone()))
            .collect();
        let wan_addrs = wan_ifaces
            .iter()
            .flat_map(|i| {
                collect::iface_addrs(i)
                    .into_iter()
                    .map(move |a| (i.clone(), a))
            })
            .collect();
        Sides {
            wan_ifaces,
            wan_addrs,
        }
    }
}

fn check_units(env: &Env) -> Vec<Item> {
    let wants = wanted_units(env.s());
    let mut args = vec![
        "show",
        "--no-pager",
        "-p",
        "Id,LoadState,ActiveState,SubState,UnitFileState,NRestarts",
    ];
    args.extend(wants.iter().map(|w| w.name.as_str()));
    let units = collect::cmd("systemctl", &args)
        .map(|t| parse_units(&t))
        .map_err(err_text);
    let failed = collect::cmd(
        "systemctl",
        &[
            "list-units",
            "--failed",
            "--no-legend",
            "--plain",
            "--no-pager",
        ],
    )
    .map(|t| parse_failed(&t))
    .map_err(err_text);
    vec![judge_units(&wants, units, failed)]
}

fn check_net(env: &Env) -> Vec<Item> {
    let s = env.s();
    let ctx = env.ctx();
    let status = collect::status(&ctx);
    let ifs = collect::interfaces(&ctx);
    if let Some(e) = ifs["error"].as_str() {
        let reason = format!("IF の一覧（ip addr）を読めない：{e}");
        return vec![
            Item::unknown("datapath", &reason),
            Item::unknown("link", &reason),
        ];
    }
    let info = |role: String, name: &str, link_level: Level| {
        let v = ifs["interfaces"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|i| i["ifname"].as_str() == Some(name));
        IfInfo {
            role,
            name: name.to_string(),
            present: v.is_some_and(|v| v["present"] == true),
            carrier: v.and_then(|v| v["carrier"].as_bool()),
            speed: v.and_then(|v| v["speed_mbps"].as_u64()),
            xdp: v.is_some_and(|v| v["xdp"]["attached"] == true),
            xdp_mode: v
                .and_then(|v| v["xdp"]["mode"].as_str())
                .map(str::to_string),
            link_level,
        }
    };
    let mut xdp_ifs = vec![
        info("WAN".into(), &s.wan_iface, Level::Err),
        info("LAN".into(), &s.lan_iface, Level::Err),
    ];
    let mut links = xdp_ifs.clone();
    for g in &s.segments.segments {
        let i = info(format!("セグメント {}", g.name), &g.iface, Level::Warn);
        if g.xdp {
            xdp_ifs.push(i.clone());
        }
        links.push(i);
    }
    if let Some(b) = &s.backup {
        links.push(info("予備の回線".into(), &b.iface, Level::Warn));
    }
    vec![
        judge_datapath(
            env.xdp(),
            s.xdp_mode == Mode::Native,
            status["datapath"]["run_active"] == true,
            status["datapath"]["forwarding"] == true,
            status["state"].as_str().unwrap_or(""),
            &xdp_ifs,
        ),
        judge_link(&links),
    ]
}

fn check_state(env: &Env) -> Vec<Item> {
    let s = env.s();
    let status = collect::status(&env.ctx());
    let mut out = vec![judge_prefix(
        s.prefix.is_some(),
        !status["prefix"]["value"].is_null(),
        status["prefix"]["expires_in_secs"].as_u64(),
        !status["prefix"]["error"].is_null(),
    )];
    if env.xdp() {
        out.push(match env.bpf.as_ref() {
            Err(_) => Item::unknown("nat", "mapex run が動いていないので、NAT 表を読めない"),
            Ok(b) => {
                let sum = b.nat_summaries();
                let uses: Vec<NatUse> = [("TCP", "tcp"), ("UDP", "udp"), ("ICMP", "icmp")]
                    .into_iter()
                    .map(|(proto, key)| NatUse {
                        proto,
                        used: sum[key]["used"].as_u64().unwrap_or(0),
                        shared: sum[key]["shared_conns"].as_u64().unwrap_or(0),
                    })
                    .collect();
                judge_nat(
                    sum["slots"].as_u64().unwrap_or(0),
                    &uses,
                    u64::from(s.max_shared_conns),
                    env.drops,
                    b.stat("lan_drop_full_tcp")
                        + b.stat("lan_drop_full_udp")
                        + b.stat("lan_drop_full_icmp"),
                    b.stat("lan_drop_race"),
                )
            }
        });
    }
    if s.backup.is_some() {
        out.push(judge_backup(
            status["line"]["current"] == "backup",
            status["datapath"]["run_active"] == true,
            !status["line"]["backup_gateway"].is_null(),
        ));
    }
    out.push(judge_config(&env.cfg_state, env.config_stale));
    out
}

async fn check_ipv4(env: Arc<Env>) -> Vec<Item> {
    let s = env.s();
    let target = env
        .loaded
        .console
        .check_ipv4
        .or(s.backup.as_ref().map(|b| b.target))
        .unwrap_or(DEFAULT_IPV4)
        .to_string();
    let action = "プレフィックスの取得、WAN のリンク、mapex のサービスの項目を先に確認する。宛先だけが応答しない場合は、[console] check_ipv4 で宛先を変える。";
    if !Path::new(&format!("/sys/class/net/{TUNNEL_IFACE}")).exists() {
        let mut j = Judge::new("ipv4");
        j.err(format!(
            "トンネルの IF（{TUNNEL_IFACE}）が無い（プレフィックスを取得していない、または mapex-net が動いていない）"
        ));
        j.action(action);
        return vec![j.finish("")];
    }
    let args = [
        "-4",
        "-n",
        "-c",
        "2",
        "-W",
        "2",
        "-w",
        "4",
        "-I",
        TUNNEL_IFACE,
        "--",
        &target,
    ]
    .map(String::from);
    let result = diag::run_with("ping", &args, PING_LIMIT).await;
    // 予備の回線に切り替わっているあいだは、主回線が通らないことが分かっている
    let on_backup = s.backup.is_some() && net::backup_active(&env.net_state);
    let fail = if on_backup { Level::Warn } else { Level::Err };
    vec![judge_ping(
        "ipv4",
        &target,
        &format!("MAP-E のトンネル {TUNNEL_IFACE} を経由。通常経路に残したポートを使う"),
        &result,
        fail,
        action,
    )]
}

async fn check_ipv6(env: Arc<Env>) -> Vec<Item> {
    let target = env
        .loaded
        .console
        .check_ipv6
        .unwrap_or(DEFAULT_IPV6)
        .to_string();
    let args = ["-6", "-n", "-c", "2", "-W", "2", "-w", "4", "--", &target].map(String::from);
    let result = diag::run_with("ping", &args, PING_LIMIT).await;
    // LAN 側へ IPv6 を提供していなければ、端末の通信への影響は無い
    let fail = if env.s().lan_ipv6_subnet.is_some() {
        Level::Err
    } else {
        Level::Warn
    };
    vec![judge_ping(
        "ipv6",
        &target,
        "WAN の IF から、RA で受け取った既定の経路を使う",
        &result,
        fail,
        "WAN のリンクと、ip -6 route の既定の経路（RA）を確認する。宛先だけが応答しない場合は、[console] check_ipv6 で宛先を変える。",
    )]
}

async fn check_dns(env: Arc<Env>) -> Vec<Item> {
    let s = env.s();
    let name = env
        .loaded
        .console
        .check_name
        .clone()
        .unwrap_or_else(|| DEFAULT_NAME.to_string());
    let relay = s
        .lan_services
        .dns
        .as_ref()
        .and(s.lan_address)
        .map(|(a, _)| IpAddr::V4(a));
    let Some(server) = relay.or_else(diag::system_resolver) else {
        return vec![Item::unknown(
            "dns",
            "クエリ先の DNS サーバーが分からない（DNS の中継が無効で、/etc/resolv.conf にも無い）",
        )];
    };
    let result = diag::dns(&name, server).await;
    vec![judge_dns(
        &server.to_string(),
        relay.is_some(),
        &name,
        &result,
    )]
}

fn check_time(_: &Env) -> Vec<Item> {
    vec![judge_time(&collect::time_sync())]
}

fn check_routing(env: &Env) -> Vec<Item> {
    let status = collect::status(&env.ctx());
    let rules = collect::cmd_json("ip", &["-j", "rule", "show"]).map_err(err_text);
    let tables = collect::cmd("nft", &["list", "tables"])
        .map(|t| parse_nft_tables(&t))
        .map_err(err_text);
    vec![judge_routing(
        !status["map"].is_null(),
        &env.s().lan_iface,
        rules,
        tables,
    )]
}

fn check_nic(env: &Env) -> Vec<Item> {
    if !env.xdp() {
        return Vec::new();
    }
    let s = env.s();
    let mut j = Judge::new("nic");
    j.note("ethtool で、WAN・LAN の IF の LRO と、LAN の IF の UDP の RSS の対象を確認");
    for w in net::nic_warnings(&s.wan_iface, &s.lan_iface) {
        j.warn(w);
        j.action("sudo systemctl restart mapex-net で設定し直す（mapex のサービスがすべて起動し直され、通信が一度止まる）。");
    }
    vec![j.finish("LRO は off、LAN の UDP の RSS は設計どおり（読めない NIC は判定しない）")]
}

fn mtime_age(path: &Path, now: u64) -> Option<u64> {
    let t = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(now.saturating_sub(t.duration_since(UNIX_EPOCH).ok()?.as_secs()))
}

fn check_host(env: &Env) -> Vec<Item> {
    let mut out = Vec::new();
    // 同じファイルシステムは 1 回だけ数える
    let mut seen = BTreeSet::new();
    let disks: Vec<Fs> = ["/", "/var", "/var/log", "/boot"]
        .into_iter()
        .filter(|p| {
            std::fs::metadata(p)
                .map(|m| seen.insert(m.dev()))
                .unwrap_or(false)
        })
        .filter_map(statvfs)
        .collect();
    out.push(judge_disk(&disks));

    let (mem_total, mem_avail) = collect::meminfo();
    let load = collect::read_trim("/proc/loadavg").and_then(|t| {
        let v: Vec<f64> = t
            .split_whitespace()
            .take(3)
            .filter_map(|v| v.parse().ok())
            .collect();
        <[f64; 3]>::try_from(v).ok()
    });
    let uptime = collect::read_trim("/proc/uptime")
        .and_then(|t| t.split_whitespace().next()?.parse::<f64>().ok())
        .map(|v| v as u64);
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get() as u64);
    out.push(judge_memory(mem_total, mem_avail, load, cpus, uptime));

    let pkgs: Vec<String> = std::fs::read_to_string("/run/reboot-required.pkgs")
        .unwrap_or_default()
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .take(5)
        .collect();
    out.push(judge_reboot(
        Path::new("/run/reboot-required").exists(),
        &pkgs,
    ));

    if env.xdp() {
        let cmdline = std::fs::read_to_string("/proc/cmdline").ok();
        let iommu = std::fs::read_dir("/sys/class/iommu").is_ok_and(|mut d| d.next().is_some());
        out.push(judge_boot(cmdline.as_deref(), iommu));
    }

    let expires = std::fs::read_to_string(env.state_dir.join("cert.expires"))
        .ok()
        .and_then(|t| t.lines().next()?.trim().parse().ok());
    out.push(judge_cert(expires, env.now));
    out
}

fn check_updates(env: &Env) -> Vec<Item> {
    // -s：変更しない。Debug::NoLocking：ロックのファイルを作らない（unit は、/var に書き込めない）
    let sim = collect::cmd_with(
        "apt-get",
        &["-s", "-o", "Debug::NoLocking=true", "dist-upgrade"],
        APT_LIMIT,
    )
    .map(|t| parse_apt_sim(&t))
    .map_err(err_text);
    let has_lists = std::fs::read_dir("/var/lib/apt/lists").is_ok_and(|d| {
        d.flatten().any(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.ends_with("Release") || name.ends_with("_Packages")
        })
    });
    // apt update が成功したときに更新されるファイル（無ければ、パッケージのキャッシュ）
    let age = [
        "/var/lib/apt/periodic/update-success-stamp",
        "/var/cache/apt/pkgcache.bin",
    ]
    .iter()
    .filter_map(|p| mtime_age(Path::new(p), env.now))
    .min();
    vec![judge_updates(sim, has_lists, age)]
}

fn check_auto_update(_: &Env) -> Vec<Item> {
    let conf = collect::cmd("apt-config", &["dump"])
        .map(|t| parse_apt_config(&t))
        .map_err(err_text);
    let installed = Path::new("/usr/bin/unattended-upgrade").exists();
    let timer = collect::cmd(
        "systemctl",
        &[
            "show",
            "--no-pager",
            "-p",
            "ActiveState",
            "--value",
            "apt-daily-upgrade.timer",
        ],
    )
    .ok()
    .map(|t| t.trim() == "active");
    vec![judge_auto_update(conf, installed, timer)]
}

fn check_secnet(env: &Env) -> Vec<Item> {
    let s = env.s();
    let sides = env.sides();
    let backup = s.backup.as_ref().map(|b| b.iface.as_str());
    let socks = collect::cmd("ss", &["-H", "-l", "-n", "-t", "-u", "-p"])
        .map(|t| parse_ss(&t))
        .map_err(err_text);
    let table: Result<Option<Value>, String> = collect::cmd("nft", &["list", "tables"])
        .map_err(err_text)
        .and_then(|t| {
            let present = parse_nft_tables(&t)
                .iter()
                .any(|(f, n)| f == "inet" && n == net::FW_TABLE);
            if !present {
                return Ok(None);
            }
            collect::cmd_json("nft", &["-j", "list", "table", "inet", net::FW_TABLE])
                .map(Some)
                .map_err(err_text)
        });
    let table = table.as_ref().map(Option::as_ref).map_err(String::clone);
    let fw = table
        .clone()
        .map(|t| t.map(|v| check_fw(v, &s.wan_iface, TUNNEL_IFACE, backup)));
    let fwd = table.map(|t| t.map(|v| check_forward(v, TUNNEL_IFACE)));
    let sshd = collect::cmd("sshd", &["-T"])
        .map(|t| parse_sshd(&t))
        .map_err(err_text);
    let mgmt_addrs: Vec<IpAddr> = s
        .mgmt_ifaces
        .iter()
        .flat_map(|i| collect::iface_addrs(i))
        .collect();
    let list = socks.as_ref().ok().map(Vec::as_slice);
    vec![
        judge_wan_listen(&socks, &fw, &sides, &s.wan_iface, backup),
        judge_forward(&fwd),
        judge_ssh(sshd, list, &sides),
        judge_console(
            env.port,
            list,
            &sides,
            &mgmt_addrs,
            mtime_age(&env.passwd_file, env.now),
            env.legacy_left,
        ),
    ]
}

fn check_hardening(env: &Env) -> Vec<Item> {
    let s = env.s();
    let meta = |p: &Path| std::fs::metadata(p).ok().map(|m| (m.mode(), m.uid()));
    let file = |path: PathBuf, forbidden: u32, level: Level, why: &'static str| FileCheck {
        meta: meta(&path),
        path,
        forbidden,
        level,
        why,
    };
    let others = "ほかのユーザーが読める";
    let mut files = vec![
        file(env.passwd_file.clone(), 0o077, Level::Err, others),
        file(env.state_dir.join("key.pem"), 0o077, Level::Err, others),
        file(
            env.state_dir.join("sessions.json"),
            0o077,
            Level::Warn,
            others,
        ),
        file(
            env.state_dir.join("pending.toml"),
            0o077,
            Level::Warn,
            others,
        ),
        file(
            env.state_dir.clone(),
            0o077,
            Level::Warn,
            "ほかのユーザーが中を読める",
        ),
        file(
            env.config_state_dir.clone(),
            0o077,
            Level::Warn,
            "ほかのユーザーが中を読める",
        ),
    ];
    // 設定ファイル：community（[snmp]）を書いているあいだは、ほかのユーザーが読めないようにする
    let config = env.loaded.config_path.clone();
    if s.snmp.is_some() {
        files.push(file(
            config,
            0o026,
            Level::Warn,
            "SNMP の community を含むファイルを、ほかのユーザーが読める・書ける",
        ));
    } else {
        files.push(file(
            config,
            0o022,
            Level::Err,
            "root 以外のユーザーが書ける",
        ));
    }
    if env.console_path != env.loaded.config_path {
        files.push(file(
            env.console_path.clone(),
            0o022,
            Level::Err,
            "root 以外のユーザーが書ける",
        ));
    }

    let read = |key: &str| collect::read_trim(format!("/proc/sys/{}", key.replace('.', "/")));
    // IF 名に点が入ることがあるので、IF ごとの値はパスで読む
    let read_if = |family: &str, iface: &str, name: &str| {
        collect::read_trim(format!("/proc/sys/net/{family}/conf/{iface}/{name}"))
    };
    let mut checks = vec![Sysctl {
        key: "net.ipv4.ip_forward".into(),
        actual: read("net.ipv4.ip_forward"),
        want: "1",
        level: Level::Err,
        why: "IPv4 を転送できない",
    }];
    let lan6 = s.lan_ipv6_subnet.is_some();
    checks.push(Sysctl {
        key: "net.ipv6.conf.all.forwarding".into(),
        actual: read("net.ipv6.conf.all.forwarding"),
        want: if lan6 { "1" } else { "0" },
        level: if lan6 { Level::Err } else { Level::Warn },
        why: if lan6 {
            "LAN 側の IPv6 を転送できない"
        } else {
            "設定では LAN 側へ IPv6 を提供していないのに、IPv6 の転送が有効"
        },
    });
    for m in &s.mgmt_ifaces {
        if !Path::new(&format!("/proc/sys/net/ipv4/conf/{m}")).exists() {
            continue;
        }
        for (name, want) in [("arp_ignore", "1"), ("arp_announce", "2")] {
            checks.push(Sysctl {
                key: format!("net.ipv4.conf.{m}.{name}"),
                actual: read_if("ipv4", m, name),
                want,
                level: Level::Warn,
                why: "管理用の IF が、LAN 側のアドレスへの ARP に応答することがある",
            });
        }
    }
    if let Some(b) = &s.backup {
        checks.push(Sysctl {
            key: format!("net.ipv6.conf.{}.disable_ipv6", b.iface),
            actual: read_if("ipv6", &b.iface, "disable_ipv6"),
            want: "1",
            level: Level::Warn,
            why: "予備の回線の IF で IPv6 が有効",
        });
    }
    let rp: Vec<String> = ["all", "default", &s.wan_iface, &s.lan_iface, TUNNEL_IFACE]
        .iter()
        .filter_map(|i| Some(format!("{i}={}", read_if("ipv4", i, "rp_filter")?)))
        .collect();
    let notes = vec![format!(
        "rp_filter（mapex は設定しない。値の表示だけ）：{}",
        rp.join("、")
    )];
    vec![judge_files(&files), judge_sysctl(&checks, notes)]
}

// ---- 実行 ------------------------------------------------------------------

/// システム診断の状態：同時の実行の制限、直近の結果、破棄のカウンターの履歴。
pub struct State {
    gate: tokio::sync::Mutex<()>,
    last: Mutex<Option<Arc<Value>>>,
    drops: Mutex<DropHistory>,
}

impl State {
    pub fn new() -> Self {
        Self {
            gate: tokio::sync::Mutex::new(()),
            last: Mutex::new(None),
            drops: Mutex::new(DropHistory::default()),
        }
    }

    /// 直近の結果（管理画面が起動してから、まだ実行していなければ None）。
    pub fn last(&self) -> Option<Arc<Value>> {
        self.last.lock().unwrap().clone()
    }

    pub fn running(&self) -> bool {
        self.gate.try_lock().is_err()
    }

    /// 1 秒ごとの状態の読み取りから呼ぶ。
    pub fn record_drops(&self, full: u64, race: u64) {
        self.drops.lock().unwrap().push(Instant::now(), full, race);
    }
}

fn item_json(item: &Item, title: &str) -> Value {
    json!({
        "id": item.id,
        "title": title,
        "level": item.level.name(),
        "summary": item.summary,
        "reasons": item.reasons.iter()
            .map(|(l, t)| json!({ "level": l.name(), "text": t }))
            .collect::<Vec<_>>(),
        "actions": item.actions,
    })
}

/// 項目を、区分ごと・決まった順に並べて、結果の JSON にする。
fn report(items: &[Item], ran_at: u64, elapsed_ms: u64, timed_out: bool) -> Value {
    let count = |level: Level| items.iter().filter(|i| i.level == level).count();
    let groups: Vec<Value> = GROUPS
        .iter()
        .map(|(gid, gtitle)| {
            let list: Vec<Value> = ITEMS
                .iter()
                .filter(|(_, g, _)| g == gid)
                .filter_map(|(id, _, title)| {
                    items
                        .iter()
                        .find(|i| i.id == *id)
                        .map(|i| item_json(i, title))
                })
                .collect();
            json!({ "id": gid, "title": gtitle, "items": list })
        })
        .collect();
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "ran_at_unix": ran_at,
        "elapsed_ms": elapsed_ms,
        "timed_out": timed_out,
        "limit_secs": TOTAL_LIMIT.as_secs(),
        "counts": {
            "ok": count(Level::Ok),
            "warn": count(Level::Warn),
            "err": count(Level::Err),
            "unknown": count(Level::Unknown),
        },
        "groups": groups,
    })
}

/// システム診断を 1 回実行して、結果を返す。ほかの実行が終わっていなければ None。
pub async fn run(app: Arc<App>) -> Option<Arc<Value>> {
    let Ok(_guard) = app.selfcheck.gate.try_lock() else {
        return None;
    };
    let started = Instant::now();
    let env = Arc::new(Env::new(&app));
    let deadline = tokio::time::Instant::now() + TOTAL_LIMIT;

    type Task = (&'static [&'static str], tokio::task::JoinHandle<Vec<Item>>);
    let blocking = |ids: &'static [&'static str], f: fn(&Env) -> Vec<Item>| -> Task {
        let env = env.clone();
        (ids, tokio::task::spawn_blocking(move || f(&env)))
    };
    // 項目は並行に点検する。疎通（ping・DNS）は待ち時間が長いので、ほかの項目を待たせない
    let tasks: Vec<Task> = vec![
        blocking(&["units"], check_units),
        blocking(&["datapath", "link"], check_net),
        blocking(&["prefix", "nat", "backup", "config"], check_state),
        (&["ipv4"], tokio::spawn(check_ipv4(env.clone()))),
        (&["ipv6"], tokio::spawn(check_ipv6(env.clone()))),
        (&["dns"], tokio::spawn(check_dns(env.clone()))),
        blocking(&["time"], check_time),
        blocking(&["routing"], check_routing),
        blocking(&["nic"], check_nic),
        blocking(&["disk", "memory", "reboot", "boot", "cert"], check_host),
        blocking(&["updates"], check_updates),
        blocking(&["auto_update"], check_auto_update),
        blocking(&["wan_listen", "forward", "ssh", "console"], check_secnet),
        blocking(&["files", "sysctl"], check_hardening),
    ];
    let mut items = Vec::new();
    let mut timed_out = false;
    for (ids, mut handle) in tasks {
        let fill = |reason: &str| -> Vec<Item> {
            ids.iter()
                .filter(|id| env.applies(id))
                .map(|id| Item::unknown(id, reason))
                .collect()
        };
        match tokio::time::timeout_at(deadline, &mut handle).await {
            Ok(Ok(list)) => items.extend(list),
            Ok(Err(_)) => items.extend(fill("点検の処理が異常終了した")),
            Err(_) => {
                timed_out = true;
                handle.abort();
                items.extend(fill(&format!(
                    "{} 秒以内に終わらなかった",
                    TOTAL_LIMIT.as_secs()
                )));
            }
        }
    }
    let result = Arc::new(report(
        &items,
        env.now,
        started.elapsed().as_millis() as u64,
        timed_out,
    ));
    *app.selfcheck.last.lock().unwrap() = Some(result.clone());
    Some(result)
}

/// 結果を、テキストにする（ダウンロード用）。
pub fn text_report(v: &Value) -> String {
    use std::fmt::Write as _;
    let label = |name: &str| match name {
        "ok" => Level::Ok.label(),
        "warn" => Level::Warn.label(),
        "err" => Level::Err.label(),
        _ => Level::Unknown.label(),
    };
    let at = v["ran_at_unix"].as_u64().unwrap_or(0);
    let (y, m, d) = tls::civil_from_days((at / DAY) as i64);
    let mut s = String::new();
    let _ = writeln!(s, "mapex システム診断の結果");
    let _ = writeln!(
        s,
        "実行：{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC（所要 {:.1} 秒、mapex {}）",
        at % DAY / 3600,
        at % 3600 / 60,
        at % 60,
        v["elapsed_ms"].as_u64().unwrap_or(0) as f64 / 1000.0,
        v["version"].as_str().unwrap_or("")
    );
    let c = &v["counts"];
    let _ = writeln!(
        s,
        "異常 {}・注意 {}・確認できない {}・正常 {}",
        c["err"], c["warn"], c["unknown"], c["ok"]
    );
    for g in v["groups"].as_array().into_iter().flatten() {
        let _ = writeln!(s, "\n■ {}", g["title"].as_str().unwrap_or(""));
        for i in g["items"].as_array().into_iter().flatten() {
            let _ = writeln!(
                s,
                "[{}] {}：{}",
                label(i["level"].as_str().unwrap_or("")),
                i["title"].as_str().unwrap_or(""),
                i["summary"].as_str().unwrap_or("")
            );
            for r in i["reasons"].as_array().into_iter().flatten() {
                let mark = match r["level"].as_str() {
                    Some("ok") | None => String::new(),
                    Some(l) => format!("（{}）", label(l)),
                };
                let _ = writeln!(s, "    - {mark}{}", r["text"].as_str().unwrap_or(""));
            }
            for a in i["actions"].as_array().into_iter().flatten() {
                let _ = writeln!(s, "    対処：{}", a.as_str().unwrap_or(""));
            }
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn levels(item: &Item) -> Vec<Level> {
        item.reasons.iter().map(|(l, _)| *l).collect()
    }

    fn has(item: &Item, part: &str) -> bool {
        item.summary.contains(part) || item.reasons.iter().any(|(_, t)| t.contains(part))
    }

    #[test]
    fn judge_orders_reasons_and_summarizes_the_worst() {
        let mut j = Judge::new("units");
        j.note("材料");
        j.warn("注意 1");
        j.err("異常 1");
        j.warn("注意 2");
        j.action("対処");
        j.action("対処");
        let item = j.finish("問題なし");
        assert_eq!(item.level, Level::Err);
        assert_eq!(item.summary, "異常 1（ほか 2 件）");
        assert_eq!(
            levels(&item),
            [Level::Err, Level::Warn, Level::Warn, Level::Ok]
        );
        assert_eq!(item.actions, ["対処"]);
        // 問題が無ければ、要約は ok_summary で、対処は出さない
        let mut j = Judge::new("units");
        j.note("材料");
        j.action("対処");
        let item = j.finish("問題なし");
        assert_eq!((item.level, item.summary.as_str()), (Level::Ok, "問題なし"));
        assert!(item.actions.is_empty());
    }

    #[test]
    fn items_table_has_unique_ids_and_known_groups() {
        let mut seen = BTreeSet::new();
        for (id, group, _) in ITEMS {
            assert!(seen.insert(*id), "{id} が 2 回ある");
            assert!(GROUPS.iter().any(|(g, _)| g == group));
        }
    }

    const UNITS: &str = "Id=mapex-net.service\nLoadState=loaded\nActiveState=active\nSubState=exited\nUnitFileState=enabled\nNRestarts=0\n\nId=mapex-run.service\nLoadState=loaded\nActiveState=failed\nSubState=failed\nUnitFileState=enabled\nNRestarts=2\n\nId=chrony.service\nLoadState=not-found\nActiveState=inactive\nSubState=dead\nUnitFileState=\nNRestarts=0\n";

    fn wants(list: &[(&str, Level)]) -> Vec<Want> {
        list.iter()
            .map(|(n, l)| Want {
                name: n.to_string(),
                level: *l,
            })
            .collect()
    }

    #[test]
    fn units_are_parsed_and_judged() {
        let units = parse_units(UNITS);
        assert_eq!(units.len(), 3);
        assert_eq!((units[1].active.as_str(), units[1].restarts), ("failed", 2));
        let w = wants(&[
            ("mapex-net.service", Level::Err),
            ("mapex-run.service", Level::Err),
            ("chrony.service", Level::Warn),
        ]);
        let item = judge_units(&w, Ok(units.clone()), Ok(vec!["mapex-run.service".into()]));
        assert_eq!(item.level, Level::Err);
        assert!(has(&item, "mapex-run が動いていない（failed・failed）"));
        assert!(has(&item, "chrony が導入されていない"));
        assert!(has(&item, "失敗した unit がある：mapex-run.service"));
        // すべて動いていれば正常
        let ok = judge_units(&w[..1], Ok(units.clone()), Ok(Vec::new()));
        assert_eq!(ok.level, Level::Ok);
        // mapex 以外の unit の失敗は注意
        let other = judge_units(&w[..1], Ok(units.clone()), Ok(vec!["foo.service".into()]));
        assert_eq!(other.level, Level::Warn);
        // systemctl を実行できなければ、確認できない
        let none = judge_units(&w, Err("実行できない".into()), Err("実行できない".into()));
        assert_eq!(none.level, Level::Unknown);
        // 出力に無い unit は、確認できない
        let missing = judge_units(
            &wants(&[("mapex-dnsmasq.service", Level::Err)]),
            Ok(units),
            Ok(Vec::new()),
        );
        assert_eq!(missing.level, Level::Unknown);
    }

    #[test]
    fn failed_units_list_is_parsed() {
        assert_eq!(
            parse_failed(
                "mapex-run.service loaded failed failed mapex run\n● foo.service loaded failed failed Foo\n"
            ),
            ["mapex-run.service", "foo.service"]
        );
        assert!(parse_failed("").is_empty());
    }

    fn iface(
        role: &str,
        name: &str,
        xdp: Option<&str>,
        carrier: bool,
        speed: Option<u64>,
    ) -> IfInfo {
        IfInfo {
            role: role.into(),
            name: name.into(),
            present: true,
            carrier: Some(carrier),
            speed,
            xdp: xdp.is_some(),
            xdp_mode: xdp.map(str::to_string),
            link_level: Level::Err,
        }
    }

    #[test]
    fn datapath_is_judged() {
        let good = [
            iface("WAN", "wan0", Some("native"), true, Some(10000)),
            iface("LAN", "lan0", Some("native"), true, Some(1000)),
        ];
        assert_eq!(
            judge_datapath(true, true, true, true, "xdp", &good).level,
            Level::Ok
        );
        // mapex run が止まっている
        let none = [
            iface("WAN", "wan0", None, true, None),
            iface("LAN", "lan0", None, true, None),
        ];
        let item = judge_datapath(true, true, false, false, "reserved_only", &none);
        assert_eq!(item.level, Level::Err);
        assert!(has(&item, "mapex run が動いていない"));
        // 片方だけ載っていない
        let half = [good[0].clone(), none[1].clone()];
        let item = judge_datapath(true, true, true, true, "xdp", &half);
        assert!(item.level == Level::Err && has(&item, "lan0（LAN）に XDP が載っていない"));
        // 汎用モード
        let skb = [
            iface("WAN", "wan0", Some("skb"), true, None),
            good[1].clone(),
        ];
        assert_eq!(
            judge_datapath(true, true, true, true, "xdp", &skb).level,
            Level::Warn
        );
        // 予備の回線に切り替わっているあいだは、転送を止めていても正常
        assert_eq!(
            judge_datapath(true, true, true, false, "backup", &good).level,
            Level::Ok
        );
        assert_eq!(
            judge_datapath(true, true, true, false, "xdp", &good).level,
            Level::Warn
        );
        // fallback：XDP が載っていなければ正常、載っていれば注意
        assert_eq!(
            judge_datapath(false, true, false, false, "fallback", &none).level,
            Level::Ok
        );
        assert_eq!(
            judge_datapath(false, true, true, true, "fallback", &good).level,
            Level::Warn
        );
    }

    #[test]
    fn link_is_judged() {
        let good = [
            iface("WAN", "wan0", None, true, Some(10000)),
            iface("LAN", "lan0", None, true, Some(1000)),
        ];
        let item = judge_link(&good);
        assert_eq!(item.level, Level::Ok);
        assert_eq!(item.summary, "WAN 10 Gbps・LAN 1 Gbps");
        let down = [good[0].clone(), iface("LAN", "lan0", None, false, None)];
        assert_eq!(judge_link(&down).level, Level::Err);
        let slow = [good[0].clone(), iface("LAN", "lan0", None, true, Some(100))];
        let item = judge_link(&slow);
        assert!(item.level == Level::Warn && has(&item, "100 Mbps"));
        assert_eq!(speed_text(2500), "2.5 Gbps");
    }

    #[test]
    fn prefix_is_judged() {
        assert_eq!(
            judge_prefix(false, true, Some(9000), false).level,
            Level::Ok
        );
        assert_eq!(
            judge_prefix(false, true, Some(3000), false).level,
            Level::Warn
        );
        assert_eq!(
            judge_prefix(false, true, Some(300), false).level,
            Level::Err
        );
        assert_eq!(judge_prefix(false, false, None, false).level, Level::Err);
        assert_eq!(judge_prefix(true, true, None, false).level, Level::Ok);
        assert_eq!(judge_prefix(false, true, None, false).level, Level::Ok);
        assert_eq!(
            judge_prefix(false, true, Some(9000), true).level,
            Level::Err
        );
        assert_eq!(dur_text(9000), "2 時間 30 分");
    }

    const PING_OK: &str = "PING 203.0.113.10 (203.0.113.10) from 192.0.2.66 map0: 56(84) bytes of data.\n64 bytes from 203.0.113.10: icmp_seq=1 ttl=63 time=0.126 ms\n\n--- 203.0.113.10 ping statistics ---\n2 packets transmitted, 2 received, 0% packet loss, time 1018ms\nrtt min/avg/max/mdev = 0.126/0.214/0.303/0.088 ms\n";

    #[test]
    fn ping_is_parsed_and_judged() {
        assert_eq!(
            parse_ping(PING_OK),
            Some(PingStat {
                sent: 2,
                received: 2,
                avg_ms: Some(0.214)
            })
        );
        let lost = "--- 203.0.113.10 ping statistics ---\n2 packets transmitted, 0 received, 100% packet loss, time 1001ms\n";
        assert_eq!(parse_ping(lost).map(|s| s.received), Some(0));
        let run = |output: &str| json!({ "ok": true, "output": output });
        let judge =
            |r: &Value, fail| judge_ping("ipv4", "203.0.113.10", "トンネル", r, fail, "対処");
        let item = judge(&run(PING_OK), Level::Err);
        assert_eq!(item.level, Level::Ok);
        assert!(item.summary.contains("2/2、平均 0.2 ms"));
        assert_eq!(judge(&run(lost), Level::Err).level, Level::Err);
        assert_eq!(judge(&run(lost), Level::Warn).level, Level::Warn);
        let half = lost.replace("0 received", "1 received");
        assert_eq!(judge(&run(&half), Level::Err).level, Level::Warn);
        // 統計が出ない失敗（経路が無いなど）
        let item = judge(&run("ping: connect: Network is unreachable\n"), Level::Err);
        assert!(item.level == Level::Err && has(&item, "Network is unreachable"));
        // ping が無い
        let missing = json!({ "ok": false, "error": "tool_missing" });
        assert_eq!(judge(&missing, Level::Err).level, Level::Unknown);
    }

    #[test]
    fn dns_is_judged() {
        let ok = json!({ "queries": [
            { "type": "A", "ok": true, "rcode": "NOERROR", "elapsed_ms": 3,
              "records": [{ "name": "example.com", "type": "A", "ttl": 60, "value": "203.0.113.10" }] },
            { "type": "AAAA", "ok": true, "rcode": "NOERROR", "elapsed_ms": 2, "records": [] },
        ]});
        let item = judge_dns("192.168.1.1", true, "example.com", &ok);
        assert_eq!(item.level, Level::Ok);
        assert!(has(&item, "ルーターの DNS の中継"));
        let refused =
            json!({ "queries": [{ "type": "A", "ok": true, "rcode": "REFUSED", "records": [] }] });
        assert_eq!(
            judge_dns("192.168.1.1", true, "example.com", &refused).level,
            Level::Err
        );
        let timeout = json!({ "queries": [{ "type": "A", "ok": false, "error": "3 秒以内に応答がありませんでした。" }] });
        assert_eq!(
            judge_dns("192.168.1.1", false, "example.com", &timeout).level,
            Level::Err
        );
        let empty =
            json!({ "queries": [{ "type": "A", "ok": true, "rcode": "NOERROR", "records": [] }] });
        assert_eq!(
            judge_dns("192.168.1.1", true, "example.com", &empty).level,
            Level::Warn
        );
    }

    #[test]
    fn time_is_judged() {
        let v = |synced: bool, offset: f64| json!({ "available": true, "synced": synced, "stratum": 3, "offset_secs": offset, "leap_status": "Normal" });
        assert_eq!(judge_time(&v(true, 0.0004)).level, Level::Ok);
        assert_eq!(judge_time(&v(true, -1.5)).level, Level::Warn);
        assert_eq!(judge_time(&v(false, 0.0)).level, Level::Err);
        let none = json!({ "available": false, "reason": "chronyc を実行できない" });
        assert_eq!(judge_time(&none).level, Level::Unknown);
    }

    #[test]
    fn routing_is_judged() {
        let rules = json!([
            { "priority": 0, "src": "all", "table": "local" },
            { "priority": 1000, "src": "all", "iif": "lan0", "table": "100" },
            { "priority": 32766, "src": "all", "table": "main" },
            { "priority": 32800, "src": "all", "table": "100" },
        ]);
        let tables = parse_nft_tables("table inet mapex_fw\ntable ip mapex_nat\n");
        assert_eq!(tables.len(), 2);
        let ok = judge_routing(true, "lan0", Ok(rules.clone()), Ok(tables.clone()));
        assert_eq!(ok.level, Level::Ok);
        // rule が消えている（systemd-networkd の再設定の後など）
        let lost = json!([{ "priority": 32766, "src": "all", "table": "main" }]);
        let item = judge_routing(true, "lan0", Ok(lost.clone()), Ok(tables.clone()));
        assert!(item.level == Level::Err && has(&item, "優先度 1000"));
        // 別の IF の rule では足りない
        let other = json!([
            { "priority": 1000, "src": "all", "iif": "seg0", "table": "100" },
            { "priority": 32800, "src": "all", "table": "100" },
        ]);
        assert_eq!(
            judge_routing(true, "lan0", Ok(other), Ok(tables.clone())).level,
            Level::Err
        );
        // プレフィックスが無いあいだは、rule と NAT のテーブルを判定しない
        let fw_only = parse_nft_tables("table inet mapex_fw\n");
        assert_eq!(
            judge_routing(false, "lan0", Ok(lost), Ok(fw_only.clone())).level,
            Level::Ok
        );
        assert_eq!(
            judge_routing(true, "lan0", Ok(rules.clone()), Ok(fw_only)).level,
            Level::Err
        );
        assert_eq!(
            judge_routing(true, "lan0", Ok(rules.clone()), Ok(Vec::new())).level,
            Level::Err
        );
        assert_eq!(
            judge_routing(true, "lan0", Ok(rules), Err("nft を実行できない".into())).level,
            Level::Unknown
        );
    }

    #[test]
    fn drop_history_counts_increase_and_handles_reset() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut h = DropHistory::default();
        assert_eq!(h.delta(at(0)), None);
        h.push(at(0), 10, 1);
        h.push(at(1), 10, 1);
        h.push(at(2), 13, 1);
        assert_eq!(
            h.delta(at(2)),
            Some(DropDelta {
                window_secs: 2,
                full: 3,
                race: 0
            })
        );
        // mapex run が起動し直して、カウンターが 0 に戻った後に 2 増えた
        h.push(at(3), 2, 0);
        assert_eq!(h.delta(at(3)).map(|d| (d.full, d.race)), Some((5, 0)));
        // 10 分より前の増加は数えない
        h.push(at(700), 2, 4);
        let d = h.delta(at(700)).unwrap();
        assert_eq!((d.full, d.race, d.window_secs), (0, 0, 0));
        // しばらく記録が無ければ、判定しない
        assert_eq!(h.delta(at(2000)), None);
    }

    #[test]
    fn nat_is_judged() {
        let uses = |shared: u64| {
            vec![
                NatUse {
                    proto: "TCP",
                    used: 120,
                    shared,
                },
                NatUse {
                    proto: "UDP",
                    used: 224,
                    shared: 0,
                },
                NatUse {
                    proto: "ICMP",
                    used: 1,
                    shared: 0,
                },
            ]
        };
        let d = |full, race| {
            Some(DropDelta {
                window_secs: 600,
                full,
                race,
            })
        };
        let ok = judge_nat(224, &uses(3), 4096, d(0, 0), 5, 0);
        assert_eq!(ok.level, Level::Ok);
        assert!(ok.summary.contains("TCP 120・UDP 224・ICMP 1（各 224 中）"));
        assert_eq!(
            judge_nat(224, &uses(3), 4096, d(7, 0), 7, 0).level,
            Level::Err
        );
        assert_eq!(
            judge_nat(224, &uses(3), 4096, d(0, 2), 0, 2).level,
            Level::Warn
        );
        assert_eq!(
            judge_nat(224, &uses(3500), 4096, d(0, 0), 0, 0).level,
            Level::Warn
        );
        // 履歴がまだ無ければ、増加は判定しない（過去の合計だけでは異常にしない）
        assert_eq!(
            judge_nat(224, &uses(3), 4096, None, 100, 100).level,
            Level::Ok
        );
    }

    #[test]
    fn backup_and_config_are_judged() {
        assert_eq!(judge_backup(false, true, true).level, Level::Ok);
        assert_eq!(judge_backup(true, true, true).level, Level::Warn);
        assert_eq!(judge_backup(false, false, true).level, Level::Warn);
        assert_eq!(judge_backup(false, true, false).level, Level::Warn);
        assert_eq!(judge_config("idle", false).level, Level::Ok);
        assert_eq!(judge_config("pending_confirm", false).level, Level::Warn);
        assert_eq!(judge_config("interrupted", false).level, Level::Err);
        assert_eq!(judge_config("unknown", false).level, Level::Unknown);
        assert_eq!(judge_config("idle", true).level, Level::Err);
    }

    #[test]
    fn disk_and_memory_are_judged() {
        const G: u64 = 1024 * 1024 * 1024;
        let fs = |avail: u64, files_free: u64| Fs {
            path: "/",
            total: 100 * G,
            avail: avail * G,
            files: 1000,
            files_free,
        };
        assert_eq!(judge_disk(&[fs(60, 900)]).level, Level::Ok);
        assert_eq!(judge_disk(&[fs(8, 900)]).level, Level::Warn);
        assert_eq!(judge_disk(&[fs(2, 900)]).level, Level::Err);
        assert_eq!(judge_disk(&[fs(60, 10)]).level, Level::Warn);
        assert_eq!(judge_disk(&[]).level, Level::Unknown);
        let mem = |avail: u64, l5: f64| {
            judge_memory(
                Some(8 * G),
                Some(avail),
                Some([0.1, l5, 0.1]),
                6,
                Some(90000),
            )
        };
        let item = mem(6 * G, 0.2);
        assert_eq!(item.level, Level::Ok);
        assert!(item.summary.contains("起動から 1 日 1 時間"));
        assert_eq!(mem(G / 2, 0.2).level, Level::Warn);
        assert_eq!(mem(G / 4, 0.2).level, Level::Err);
        assert_eq!(mem(6 * G, 7.0).level, Level::Warn);
        assert_eq!(mem(6 * G, 13.0).level, Level::Err);
        assert_eq!(
            judge_memory(None, None, None, 6, None).level,
            Level::Unknown
        );
    }

    #[test]
    fn updates_are_parsed_and_judged() {
        let sim = "Reading package lists...\nInst libfoo1 [1.0-1] (1.0-2 Ubuntu:24.04/noble-updates [amd64])\nInst openssl [3.0-1] (3.0-2 Ubuntu:24.04/noble-updates, Ubuntu:24.04/noble-security [amd64])\nConf libfoo1 (1.0-2 Ubuntu:24.04/noble-updates [amd64])\n";
        assert_eq!(
            parse_apt_sim(sim),
            Updates {
                total: 2,
                security: 1
            }
        );
        let up = |total, security| Ok(Updates { total, security });
        assert_eq!(judge_updates(up(2, 1), true, Some(3600)).level, Level::Warn);
        let item = judge_updates(up(2, 0), true, Some(3600));
        assert_eq!(item.level, Level::Ok);
        assert!(item.summary.contains("未適用の更新 2 件"));
        assert_eq!(
            judge_updates(up(0, 0), true, Some(3600)).summary,
            "未適用の更新は無い"
        );
        // 一覧が古い・無い
        assert_eq!(
            judge_updates(up(0, 0), true, Some(10 * DAY)).level,
            Level::Warn
        );
        assert_eq!(judge_updates(up(0, 0), false, None).level, Level::Unknown);
        assert_eq!(
            judge_updates(Err("apt-get を実行できない".into()), true, None).level,
            Level::Unknown
        );
    }

    #[test]
    fn auto_update_is_parsed_and_judged() {
        let conf = parse_apt_config(
            "APT \"\";\nAPT::Periodic \"\";\nAPT::Periodic::Update-Package-Lists \"1\";\nAPT::Periodic::Unattended-Upgrade \"1\";\n",
        );
        assert_eq!(conf["APT::Periodic::Unattended-Upgrade"], "1");
        assert_eq!(
            judge_auto_update(Ok(conf.clone()), true, Some(true)).level,
            Level::Ok
        );
        assert_eq!(
            judge_auto_update(Ok(conf.clone()), false, Some(true)).level,
            Level::Warn
        );
        assert_eq!(
            judge_auto_update(Ok(conf.clone()), true, Some(false)).level,
            Level::Warn
        );
        // timer の状態を読めなくても、設定が有効なら正常
        assert_eq!(
            judge_auto_update(Ok(conf.clone()), true, None).level,
            Level::Ok
        );
        let mut off = conf.clone();
        off.insert("APT::Periodic::Unattended-Upgrade".into(), "0".into());
        assert_eq!(
            judge_auto_update(Ok(off), true, Some(true)).level,
            Level::Warn
        );
        let mut reboot = conf;
        reboot.insert("Unattended-Upgrade::Automatic-Reboot".into(), "true".into());
        let item = judge_auto_update(Ok(reboot), true, Some(true));
        assert!(item.level == Level::Warn && has(&item, "自動で本体を再起動する"));
        assert_eq!(
            judge_auto_update(Ok(HashMap::new()), true, Some(true)).level,
            Level::Warn
        );
        assert_eq!(
            judge_auto_update(Err("x".into()), true, None).level,
            Level::Unknown
        );
    }

    #[test]
    fn reboot_boot_and_cert_are_judged() {
        assert_eq!(judge_reboot(false, &[]).level, Level::Ok);
        let item = judge_reboot(true, &["linux-image-generic".into()]);
        assert!(item.level == Level::Warn && has(&item, "linux-image-generic"));
        assert_eq!(
            judge_boot(Some("BOOT_IMAGE=/vmlinuz ro iommu.passthrough=1"), true).level,
            Level::Ok
        );
        assert_eq!(
            judge_boot(Some("BOOT_IMAGE=/vmlinuz ro"), true).level,
            Level::Warn
        );
        assert_eq!(
            judge_boot(Some("BOOT_IMAGE=/vmlinuz ro"), false).level,
            Level::Ok
        );
        assert_eq!(judge_boot(None, true).level, Level::Unknown);
        let now = 1_800_000_000;
        assert_eq!(
            judge_cert(Some(now + 400 * DAY), now).summary,
            "期限まで 400 日"
        );
        assert_eq!(judge_cert(Some(now + 10 * DAY), now).level, Level::Warn);
        assert_eq!(judge_cert(Some(now - 1), now).level, Level::Err);
        assert_eq!(judge_cert(None, now).level, Level::Unknown);
    }

    const SS: &str = "udp   UNCONN 0      0         127.0.0.53%lo:53         0.0.0.0:*    users:((\"systemd-resolve\",pid=600,fd=14))\nudp   UNCONN 0      0      192.168.1.1:53         0.0.0.0:*    users:((\"dnsmasq\",pid=700,fd=6))\nudp   UNCONN 0      0     0.0.0.0%lan0:67         0.0.0.0:*    users:((\"dnsmasq\",pid=700,fd=4))\nudp   UNCONN 0      0          0.0.0.0:123        0.0.0.0:*    users:((\"chronyd\",pid=800,fd=7))\nudp   UNCONN 0      0   [fe80::1]%wan0:546           [::]:*    users:((\"dhcpcd\",pid=900,fd=9))\ntcp   LISTEN 0      4096               *:22               *:*    users:((\"sshd\",pid=1000,fd=3),(\"systemd\",pid=1,fd=100))\ntcp   LISTEN 0      128     192.168.1.1:8443       0.0.0.0:*    users:((\"mapex\",pid=1100,fd=12))\n";

    fn sides() -> Sides {
        Sides {
            wan_ifaces: vec!["wan0".into(), "map0".into()],
            wan_addrs: vec![
                ("wan0".into(), "2001:db8:42:a700::1".parse().unwrap()),
                ("map0".into(), "192.0.2.66".parse().unwrap()),
            ],
        }
    }

    #[test]
    fn listening_sockets_are_parsed_and_classified() {
        let socks = parse_ss(SS);
        assert_eq!(socks.len(), 7);
        assert_eq!(
            socks[5],
            Sock {
                proto: "tcp".into(),
                addr: "*".into(),
                dev: None,
                port: 22,
                procs: vec!["sshd".into(), "systemd".into()],
            }
        );
        let scopes: Vec<Scope> = socks.iter().map(|s| scope(s, &sides())).collect();
        assert_eq!(
            scopes,
            [
                Scope::Loopback,
                Scope::Inside,
                Scope::Inside,
                Scope::Wildcard,
                Scope::WanSide("wan0".into()),
                Scope::Wildcard,
                Scope::Inside,
            ]
        );
        // WAN 側の IF に付いているアドレスでの待ち受け
        let on_wan = parse_ss(
            "tcp LISTEN 0 128 192.0.2.66:80 0.0.0.0:*\ntcp LISTEN 0 128 [2001:db8:42:a700::1]:80 [::]:*\ntcp LISTEN 0 128 [::]:80 [::]:*\ntcp LISTEN 0 128 [::1]:80 [::]:*\n",
        );
        let scopes: Vec<Scope> = on_wan.iter().map(|s| scope(s, &sides())).collect();
        assert_eq!(
            scopes,
            [
                Scope::WanSide("map0".into()),
                Scope::WanSide("wan0".into()),
                Scope::Wildcard,
                Scope::Loopback,
            ]
        );
        assert_eq!(sock_label(&socks[5]), "tcp 22（sshd・systemd）");
    }

    /// `mapex net up` が入れた規則を、`nft -j list table inet mapex_fw` で読んだもの（testbed。必要な部分だけ）。
    fn fw_json() -> Value {
        json!({ "nftables": [
            { "metainfo": { "version": "1.0.9", "json_schema_version": 1 } },
            { "table": { "family": "inet", "name": "mapex_fw", "handle": 1 } },
            { "chain": { "family": "inet", "table": "mapex_fw", "name": "input", "handle": 3, "type": "filter", "hook": "input", "prio": 0, "policy": "accept" } },
            { "chain": { "family": "inet", "table": "mapex_fw", "name": "in_wan", "handle": 4 } },
            { "rule": { "family": "inet", "table": "mapex_fw", "chain": "raw_prerouting", "handle": 11, "expr": [
                { "match": { "op": "==", "left": { "meta": { "key": "iifname" } }, "right": "wan0" } },
                { "match": { "op": "==", "left": { "payload": { "protocol": "ip6", "field": "saddr" } }, "right": "2001:db8:ffff::1" } },
                { "match": { "op": "==", "left": { "meta": { "key": "l4proto" } }, "right": "ipencap" } },
                { "notrack": null }] } },
            { "rule": { "family": "inet", "table": "mapex_fw", "chain": "input", "handle": 13, "expr": [
                { "match": { "op": "==", "left": { "meta": { "key": "iifname" } }, "right": "lo" } }, { "accept": null }] } },
            { "rule": { "family": "inet", "table": "mapex_fw", "chain": "input", "handle": 14, "expr": [
                { "match": { "op": "in", "left": { "ct": { "key": "state" } }, "right": ["established", "related"] } }, { "accept": null }] } },
            { "rule": { "family": "inet", "table": "mapex_fw", "chain": "input", "handle": 15, "expr": [
                { "match": { "op": "==", "left": { "meta": { "key": "iifname" } }, "right": "wan0" } }, { "jump": { "target": "in_wan" } }] } },
            { "rule": { "family": "inet", "table": "mapex_fw", "chain": "input", "handle": 16, "expr": [
                { "match": { "op": "==", "left": { "meta": { "key": "iifname" } }, "right": "map0" } }, { "counter": "tunnel_dropped" }, { "drop": null }] } },
            { "rule": { "family": "inet", "table": "mapex_fw", "chain": "input", "handle": 17, "expr": [
                { "match": { "op": "==", "left": { "meta": { "key": "iifname" } }, "right": "mgmt0" } }, { "jump": { "target": "in_mgmt" } }] } },
            { "rule": { "family": "inet", "table": "mapex_fw", "chain": "in_wan", "handle": 19, "expr": [
                { "match": { "op": "==", "left": { "payload": { "protocol": "icmpv6", "field": "type" } }, "right": { "set": ["destination-unreachable", "packet-too-big", "time-exceeded", "parameter-problem", "nd-router-advert", "nd-neighbor-solicit", "nd-neighbor-advert"] } } },
                { "accept": null }] } },
            { "rule": { "family": "inet", "table": "mapex_fw", "chain": "in_wan", "handle": 20, "expr": [
                { "match": { "op": "==", "left": { "payload": { "protocol": "udp", "field": "dport" } }, "right": 546 } }, { "accept": null }] } },
            { "rule": { "family": "inet", "table": "mapex_fw", "chain": "in_wan", "handle": 21, "expr": [
                { "match": { "op": "==", "left": { "payload": { "protocol": "ip6", "field": "saddr" } }, "right": "2001:db8:ffff::1" } },
                { "match": { "op": "==", "left": { "meta": { "key": "l4proto" } }, "right": "ipencap" } },
                { "accept": null }] } },
            { "rule": { "family": "inet", "table": "mapex_fw", "chain": "in_wan", "handle": 22, "expr": [
                { "counter": "wan_dropped" }, { "drop": null }] } },
            { "rule": { "family": "inet", "table": "mapex_fw", "chain": "in_mgmt", "handle": 23, "expr": [
                { "match": { "op": "==", "left": { "payload": { "protocol": "tcp", "field": "dport" } }, "right": 22 } }, { "accept": null }] } },
            { "counter": { "family": "inet", "name": "forward_tunnel_dropped", "table": "mapex_fw", "handle": 6, "packets": 7, "bytes": 420 } },
            { "chain": { "family": "inet", "table": "mapex_fw", "name": "forward", "handle": 5, "type": "filter", "hook": "forward", "prio": 0, "policy": "accept" } },
            { "rule": { "family": "inet", "table": "mapex_fw", "chain": "forward", "handle": 30, "expr": [
                { "match": { "op": "==", "left": { "meta": { "key": "iifname" } }, "right": { "set": ["mgmt0"] } } }, { "counter": "forward_dropped" }, { "drop": null }] } },
            { "rule": { "family": "inet", "table": "mapex_fw", "chain": "forward", "handle": 31, "expr": [
                { "match": { "op": "==", "left": { "meta": { "key": "nfproto" } }, "right": "ipv6" } },
                { "match": { "op": "==", "left": { "meta": { "key": "iifname" } }, "right": "wan0" } },
                { "match": { "op": "==", "left": { "meta": { "key": "oifname" } }, "right": "lan0" } },
                { "jump": { "target": "forward6_in" } }] } },
            { "rule": { "family": "inet", "table": "mapex_fw", "chain": "forward", "handle": 32, "expr": [
                { "match": { "op": "==", "left": { "meta": { "key": "iifname" } }, "right": "wan0" } }, { "counter": "forward_dropped" }, { "drop": null }] } },
            { "rule": { "family": "inet", "table": "mapex_fw", "chain": "forward", "handle": 33, "expr": [
                { "match": { "op": "==", "left": { "meta": { "key": "iifname" } }, "right": "map0" } },
                { "match": { "op": "in", "left": { "ct": { "key": "state" } }, "right": ["established", "related"] } },
                { "accept": null }] } },
            { "rule": { "family": "inet", "table": "mapex_fw", "chain": "forward", "handle": 34, "expr": [
                { "match": { "op": "==", "left": { "meta": { "key": "iifname" } }, "right": "map0" } }, { "counter": "forward_tunnel_dropped" }, { "drop": null }] } },
        ]})
    }

    /// `chain` の `index` 番目（そのチェーンの中での順番）の前に、規則を足す。
    fn insert_rule(json: &mut Value, chain: &str, index: usize, expr: Value) {
        let list = json["nftables"].as_array_mut().unwrap();
        let pos = list
            .iter()
            .enumerate()
            .filter(|(_, v)| v["rule"]["chain"] == chain)
            .map(|(i, _)| i)
            .nth(index)
            .unwrap();
        list.insert(pos, json!({ "rule": { "family": "inet", "table": "mapex_fw", "chain": chain, "expr": expr } }));
    }

    fn remove_rule(json: &mut Value, handle: u64) {
        json["nftables"]
            .as_array_mut()
            .unwrap()
            .retain(|v| v["rule"]["handle"] != handle);
    }

    #[test]
    fn forward_rules_are_checked() {
        let c = check_forward(&fw_json(), "map0");
        assert!(c.sound(), "{c:?}");
        assert_eq!(c.dropped, Some(7));
        let item = judge_forward(&Ok(Some(c)));
        assert_eq!(item.level, Level::Ok);
        assert!(item.actions.is_empty());
        // 破棄する規則が無い（この規則を入れない版の net up が入れたテーブル）
        let mut v = fw_json();
        remove_rule(&mut v, 33);
        remove_rule(&mut v, 34);
        let c = check_forward(&v, "map0");
        assert!(!c.tunnel_drop && !c.sound());
        let item = judge_forward(&Ok(Some(c)));
        assert_eq!(item.level, Level::Err);
        assert!(item.summary.contains("forward_tunnel_dropped"));
        assert_eq!(item.actions.len(), 1);
        // 別の IF 名の規則では足りない
        assert!(!check_forward(&fw_json(), "ip6tnl1").tunnel_drop);
        // 出力の IF などの条件が付いた破棄では足りない
        let mut v = fw_json();
        insert_rule(
            &mut v,
            "forward",
            4,
            json!([
            { "match": { "op": "==", "left": { "meta": { "key": "iifname" } }, "right": "map0" } },
            { "match": { "op": "==", "left": { "meta": { "key": "oifname" } }, "right": "seg0" } },
            { "drop": null }]),
        );
        remove_rule(&mut v, 34);
        assert!(!check_forward(&v, "map0").tunnel_drop);
        // 破棄より前に、トンネルから入る転送を通す規則（IF を限らないものを含む）
        let mut v = fw_json();
        insert_rule(
            &mut v,
            "forward",
            0,
            json!([
            { "match": { "op": "==", "left": { "payload": { "protocol": "tcp", "field": "dport" } }, "right": 8080 } },
            { "accept": null }]),
        );
        insert_rule(
            &mut v,
            "forward",
            4,
            json!([
            { "match": { "op": "==", "left": { "meta": { "key": "iifname" } }, "right": "map0" } },
            { "match": { "op": "==", "left": { "payload": { "protocol": "ip", "field": "daddr" } }, "right": "192.168.1.10" } },
            { "accept": null }]),
        );
        let c = check_forward(&v, "map0");
        assert!(c.tunnel_drop && !c.sound());
        assert_eq!(
            c.early_accept,
            [
                "tcp dport 8080 accept",
                "meta iifname map0 ip daddr <アドレス> accept"
            ]
        );
        assert_eq!(judge_forward(&Ok(Some(c))).level, Level::Err);
        // 破棄より後の規則と、ほかの IF に限った通す規則は、対象にしない
        let mut v = fw_json();
        insert_rule(
            &mut v,
            "forward",
            0,
            json!([
            { "match": { "op": "==", "left": { "meta": { "key": "iifname" } }, "right": "lan0" } },
            { "accept": null }]),
        );
        assert!(check_forward(&v, "map0").sound());
        // テーブルが無い・読めない
        assert_eq!(judge_forward(&Ok(None)).level, Level::Err);
        assert_eq!(
            judge_forward(&Err("nft を実行できない".into())).level,
            Level::Unknown
        );
    }

    #[test]
    fn firewall_rules_are_checked() {
        let c = check_fw(&fw_json(), "wan0", "map0", None);
        assert!(c.sound(), "{c:?}");
        // 予備の回線があるのに、振り分けが無い
        let c = check_fw(&fw_json(), "wan0", "map0", Some("bk0"));
        assert!(!c.sound() && c.backup_jump == Some(false));
        // WAN の振り分けが無い
        let mut v = fw_json();
        remove_rule(&mut v, 15);
        let c = check_fw(&v, "wan0", "map0", None);
        assert!(!c.wan_jump && !c.sound());
        // 別の IF 名の振り分けでは足りない
        assert!(!check_fw(&fw_json(), "enp1s0f0", "map0", None).wan_jump);
        // トンネルの破棄が無い
        let mut v = fw_json();
        remove_rule(&mut v, 16);
        assert!(!check_fw(&v, "wan0", "map0", None).tunnel_drop);
        // in_wan の末尾の破棄が無い
        let mut v = fw_json();
        remove_rule(&mut v, 22);
        assert!(!check_fw(&v, "wan0", "map0", None).final_drop);
        // in_wan に、設計に無い通す規則（TCP 22）
        let mut v = fw_json();
        insert_rule(
            &mut v,
            "in_wan",
            0,
            json!([
            { "match": { "op": "==", "left": { "payload": { "protocol": "tcp", "field": "dport" } }, "right": 22 } },
            { "accept": null }]),
        );
        let c = check_fw(&v, "wan0", "map0", None);
        assert_eq!(c.unexpected, ["tcp dport 22 accept"]);
        // in_wan で echo-request を通している
        let mut v = fw_json();
        insert_rule(
            &mut v,
            "in_wan",
            0,
            json!([
            { "match": { "op": "==", "left": { "payload": { "protocol": "icmpv6", "field": "type" } }, "right": "echo-request" } },
            { "accept": null }]),
        );
        assert_eq!(check_fw(&v, "wan0", "map0", None).unexpected.len(), 1);
        // UDP 546 以外のポートを足した集合
        let mut v = fw_json();
        insert_rule(
            &mut v,
            "in_wan",
            0,
            json!([
            { "match": { "op": "==", "left": { "payload": { "protocol": "udp", "field": "dport" } }, "right": { "set": [161, 546] } } },
            { "accept": null }]),
        );
        assert_eq!(
            check_fw(&v, "wan0", "map0", None).unexpected,
            ["udp dport 161,546 accept"]
        );
        // input の先頭に、IF を限らない通す規則
        let mut v = fw_json();
        insert_rule(
            &mut v,
            "input",
            0,
            json!([
            { "match": { "op": "==", "left": { "payload": { "protocol": "tcp", "field": "dport" } }, "right": 8443 } },
            { "accept": null }]),
        );
        let c = check_fw(&v, "wan0", "map0", None);
        assert_eq!(c.early_accept, ["tcp dport 8443 accept"]);
        // LAN の IF に限った通す規則は、WAN 側の通信に当たらない
        let mut v = fw_json();
        insert_rule(
            &mut v,
            "input",
            0,
            json!([
            { "match": { "op": "==", "left": { "meta": { "key": "iifname" } }, "right": "lan0" } },
            { "accept": null }]),
        );
        assert!(check_fw(&v, "wan0", "map0", None).sound());
        // アドレスは、表示に出さない
        let mut v = fw_json();
        insert_rule(
            &mut v,
            "in_wan",
            0,
            json!([
            { "match": { "op": "==", "left": { "payload": { "protocol": "ip6", "field": "saddr" } }, "right": "2001:db8::1" } },
            { "accept": null }]),
        );
        assert_eq!(
            check_fw(&v, "wan0", "map0", None).unexpected,
            ["ip6 saddr <アドレス> accept"]
        );
    }

    #[test]
    fn wan_listen_is_judged() {
        let socks = Ok(parse_ss(SS));
        let sound = Ok(Some(check_fw(&fw_json(), "wan0", "map0", None)));
        let item = judge_wan_listen(&socks, &sound, &sides(), "wan0", None);
        assert_eq!(item.level, Level::Ok, "{item:?}");
        assert!(has(&item, "tcp 22（sshd・systemd）"));
        assert!(has(&item, "udp 546（dhcpcd）"));
        assert!(item.summary.contains("サービス 2 件"));
        // テーブルが無い：全アドレスの待ち受けが WAN 側から届く
        let item = judge_wan_listen(&socks, &Ok(None), &sides(), "wan0", None);
        assert_eq!(item.level, Level::Err);
        assert!(has(&item, "WAN 側から届く可能性があるサービス"));
        assert!(!item.actions.is_empty());
        // 規則が設計と違う
        let mut v = fw_json();
        remove_rule(&mut v, 22);
        let broken = Ok(Some(check_fw(&v, "wan0", "map0", None)));
        assert_eq!(
            judge_wan_listen(&socks, &broken, &sides(), "wan0", None).level,
            Level::Err
        );
        // WAN 側のアドレスで待ち受けているサービス：規則が正しければ注意
        let stray = Ok(parse_ss(
            "tcp LISTEN 0 128 192.0.2.66:80 0.0.0.0:* users:((\"httpd\",pid=1,fd=3))\n",
        ));
        let item = judge_wan_listen(&stray, &sound, &sides(), "wan0", None);
        assert!(item.level == Level::Warn && has(&item, "tcp 80（httpd）"));
        assert_eq!(
            judge_wan_listen(&stray, &Ok(None), &sides(), "wan0", None).level,
            Level::Err
        );
        // 読めないものは、確認できない
        let item = judge_wan_listen(
            &socks,
            &Err("nft を実行できない".into()),
            &sides(),
            "wan0",
            None,
        );
        assert_eq!(item.level, Level::Unknown);
        let item = judge_wan_listen(&Err("ss が無い".into()), &sound, &sides(), "wan0", None);
        assert_eq!(item.level, Level::Unknown);
        // WAN 側のアドレスは、結果に出さない
        let item = judge_wan_listen(&stray, &sound, &sides(), "wan0", None);
        assert!(!format!("{item:?}").contains("192.0.2.66"));
    }

    const SSHD: &str = "port 22\naddressfamily any\nlistenaddress [::]:22\nlistenaddress 0.0.0.0:22\npermitrootlogin without-password\npubkeyauthentication yes\npasswordauthentication no\nkbdinteractiveauthentication no\npermitemptypasswords no\n";

    #[test]
    fn ssh_is_judged() {
        let socks = parse_ss(SS);
        let conf = parse_sshd(SSHD);
        assert_eq!(conf["listenaddress"].len(), 2);
        let item = judge_ssh(Ok(conf.clone()), Some(&socks), &sides());
        assert_eq!(item.level, Level::Ok, "{item:?}");
        assert!(item.summary.contains("without-password"));
        assert!(has(&item, "全アドレスの TCP 22"));
        let with = |key: &str, value: &str| {
            let mut c = conf.clone();
            c.insert(key.into(), vec![value.into()]);
            judge_ssh(Ok(c), Some(&socks), &sides())
        };
        assert_eq!(with("passwordauthentication", "yes").level, Level::Err);
        assert_eq!(with("permitemptypasswords", "yes").level, Level::Err);
        assert_eq!(
            with("kbdinteractiveauthentication", "yes").level,
            Level::Warn
        );
        assert_eq!(with("permitrootlogin", "yes").level, Level::Warn);
        assert_eq!(with("permitrootlogin", "no").level, Level::Ok);
        // WAN 側のアドレスでの待ち受け
        let on_wan = parse_ss("tcp LISTEN 0 128 192.0.2.66:22 0.0.0.0:*\n");
        assert_eq!(
            judge_ssh(Ok(conf.clone()), Some(&on_wan), &sides()).level,
            Level::Warn
        );
        // 設定のポートで待ち受けを探す
        let alt = parse_ss("tcp LISTEN 0 128 192.0.2.66:2222 0.0.0.0:*\n");
        assert_eq!(
            judge_ssh(Ok(conf.clone()), Some(&alt), &sides()).level,
            Level::Ok
        );
        let mut c = conf.clone();
        c.insert("port".into(), vec!["2222".into()]);
        assert_eq!(judge_ssh(Ok(c), Some(&alt), &sides()).level, Level::Warn);
        // sshd -T を実行できない
        assert_eq!(
            judge_ssh(Err("sshd を実行できない".into()), Some(&socks), &sides()).level,
            Level::Unknown
        );
        // 値が出力に無い
        assert_eq!(
            judge_ssh(Ok(HashMap::new()), Some(&socks), &sides()).level,
            Level::Unknown
        );
    }

    #[test]
    fn console_is_judged() {
        let socks = parse_ss(SS);
        let judge = |socks: &[Sock], age: Option<u64>, legacy: bool| {
            let mgmt: Vec<IpAddr> = vec!["198.51.100.2".parse().unwrap()];
            judge_console(8443, Some(socks), &sides(), &mgmt, age, legacy)
        };
        let item = judge(&socks, Some(30 * DAY), false);
        assert_eq!(item.level, Level::Ok, "{item:?}");
        assert!(has(&item, "192.168.1.1（TCP 8443。LAN 側）"));
        assert_eq!(judge(&socks, Some(400 * DAY), false).level, Level::Warn);
        assert_eq!(judge(&socks, Some(30 * DAY), true).level, Level::Warn);
        assert_eq!(judge(&socks, None, false).level, Level::Unknown);
        let any = parse_ss("tcp LISTEN 0 128 0.0.0.0:8443 0.0.0.0:*\n");
        assert_eq!(judge(&any, Some(0), false).level, Level::Err);
        let wan = parse_ss("tcp LISTEN 0 128 192.0.2.66:8443 0.0.0.0:*\n");
        assert_eq!(judge(&wan, Some(0), false).level, Level::Err);
        let mgmt = parse_ss("tcp LISTEN 0 128 198.51.100.2:8443 0.0.0.0:*\n");
        assert_eq!(judge(&mgmt, Some(0), false).level, Level::Warn);
        // 待ち受けが一覧に無い
        assert_eq!(judge(&[], Some(0), false).level, Level::Unknown);
    }

    #[test]
    fn files_and_sysctl_are_judged() {
        let f = |mode: u32, uid: u32, forbidden: u32, level: Level| FileCheck {
            path: "/etc/mapex/console/passwd".into(),
            meta: Some((0o100000 | mode, uid)),
            forbidden,
            level,
            why: "ほかのユーザーが読める",
        };
        assert_eq!(
            judge_files(&[f(0o600, 0, 0o077, Level::Err)]).level,
            Level::Ok
        );
        let item = judge_files(&[f(0o644, 0, 0o077, Level::Err)]);
        assert_eq!(item.level, Level::Err);
        assert!(has(&item, "権限が 644"));
        assert!(item.actions[0].contains("chmod 600"));
        assert_eq!(
            judge_files(&[f(0o600, 1000, 0o077, Level::Err)]).level,
            Level::Warn
        );
        // 無いファイルは数えない。1 つも無ければ、確認できない
        let missing = FileCheck {
            meta: None,
            ..f(0, 0, 0o077, Level::Err)
        };
        assert_eq!(judge_files(&[missing]).level, Level::Unknown);

        let c = |actual: Option<&str>, want: &'static str, level: Level| Sysctl {
            key: "net.ipv4.ip_forward".into(),
            actual: actual.map(str::to_string),
            want,
            level,
            why: "IPv4 を転送できない",
        };
        assert_eq!(
            judge_sysctl(&[c(Some("1"), "1", Level::Err)], Vec::new()).level,
            Level::Ok
        );
        let item = judge_sysctl(&[c(Some("0"), "1", Level::Err)], vec!["rp_filter".into()]);
        assert_eq!(item.level, Level::Err);
        assert!(has(
            &item,
            "net.ipv4.ip_forward = 0（設計は 1。IPv4 を転送できない）"
        ));
        assert_eq!(
            judge_sysctl(&[c(None, "1", Level::Err)], Vec::new()).level,
            Level::Unknown
        );
    }

    #[test]
    fn report_groups_items_in_order_and_renders_text() {
        let mut warn = Judge::new("disk");
        warn.warn("/ の空きが残り 8%（8.0 GiB）");
        warn.action("空きを作る。");
        let items = vec![
            warn.finish(""),
            Item::unknown("ssh", "sshd -T で、有効な設定を読めない"),
            Judge::new("units").finish("すべて active"),
        ];
        let v = report(&items, 1_800_000_000, 2100, false);
        assert_eq!(
            v["counts"],
            json!({ "ok": 1, "warn": 1, "err": 0, "unknown": 1 })
        );
        let ids: Vec<&str> = v["groups"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|g| g["items"].as_array().unwrap())
            .map(|i| i["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["units", "disk", "ssh"]);
        assert_eq!(v["groups"][1]["items"][0]["title"], "ディスクの空き");
        let text = text_report(&v);
        assert!(text.contains("実行：2027-01-15 08:00:00 UTC（所要 2.1 秒"));
        assert!(text.contains("異常 0・注意 1・確認できない 1・正常 1"));
        assert!(text.contains("■ ホスト\n[注意] ディスクの空き：/ の空きが残り 8%（8.0 GiB）\n    - （注意）/ の空きが残り 8%（8.0 GiB）\n    対処：空きを作る。"));
        assert!(text.contains("[確認できない] SSH の設定"));
    }
}
