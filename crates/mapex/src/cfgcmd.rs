//! 設定の適用の CLI（`mapex config`）。
//!
//! 管理画面と SSH から、同じ手順で設定ファイルを検査・比較・適用するためのコマンド。
//! - `validate`：新しい設定ファイルの検査（`mapex run`・`net up` と同じ読み込みと、`net plan` 相当の検査）
//! - `diff`：現在の設定ファイルとの差分（節・キーの単位）と、適用の影響（起動し直す unit など）

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context as _;

use serde::Serialize;
use serde_json::{Value as Json, json};
use toml::Value;

use crate::config::{Datapath, FileConfig, Settings, SettingsArgs};
use crate::net;

/// 標準出力へ 1 行書く。書けなくても（呼び出し元が先に終わってパイプが切れた場合など）処理を続ける。
/// `println!` は、書けないと panic する（適用の途中で止まることになる）ので使わない。
macro_rules! say {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($t)*);
    }};
}

/// 現在の設定ファイルの既定の場所。
pub const DEFAULT_CONFIG: &str = "/etc/mapex/mapex.toml";

/// 検査で見つかった誤り。`section`・`key` は、分かる範囲で入れる（分からなければ空）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Issue {
    pub section: String,
    pub key: String,
    pub message: String,
}

/// 検査の結果。
pub struct Checked {
    pub errors: Vec<Issue>,
    pub warnings: Vec<String>,
    /// 誤りが無いときの、検査済みの設定
    pub settings: Option<Settings>,
}

/// エラーの文から、節とキーを取り出す（「[lan] address が…」「[[segments]] の…」の形）。
fn issue_from_message(message: &str) -> Issue {
    let mut section = String::new();
    let mut key = String::new();
    if let Some(start) = message.find('[') {
        let rest = message[start..].trim_start_matches('[');
        if let Some(end) = rest.find(']') {
            let name = &rest[..end];
            let ident = |s: &str| {
                !s.is_empty()
                    && s.chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
            };
            if ident(name) {
                section = name.to_string();
                let after = rest[end..].trim_start_matches(']').trim_start();
                // 表の配列の「の N 番目 」を読み飛ばす（「[[port_forwards]] の 2 番目 external_port = …」）
                let after = after
                    .strip_prefix("の ")
                    .and_then(|a| a.split_once(" 番目"))
                    .filter(|(n, _)| n.parse::<usize>().is_ok())
                    .map_or(after, |(_, a)| a.trim_start());
                let word: String = after
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                // 節の名前の後ろに、キーの名前が続く場合だけ
                if ident(&word) && after[word.len()..].starts_with([' ', '（', 'が', 'は', 'の'])
                {
                    key = word;
                }
            }
        }
    }
    // 節の名前が無い文：キーの名前（または「MAP ルール」）から決める
    if section.is_empty() {
        const KEYS: [(&str, &[&str]); 2] = [
            (
                "datapath",
                &[
                    "wan_spread_cpus",
                    "wan_spread_queue",
                    "max_shared_conns",
                    "reserved_ports",
                    "tunnel_mtu",
                    "mss",
                ],
            ),
            (
                "map",
                &[
                    "rule_ipv6",
                    "rule_ipv4",
                    "ea_bits",
                    "psid_offset",
                    "br_address",
                ],
            ),
        ];
        let found = KEYS.iter().find_map(|(sec, keys)| {
            keys.iter()
                .find(|k| message.starts_with(**k))
                .map(|k| (*sec, *k))
        });
        if let Some((sec, k)) = found {
            section = sec.into();
            key = k.into();
        } else if message.contains("MAP ルール") {
            section = "map".into();
        }
    }
    Issue {
        section,
        key,
        message: message.to_string(),
    }
}

/// TOML の読み込みのエラーの位置から、節とキーを取り出す。
fn issue_from_toml(text: &str, e: &toml::de::Error) -> Issue {
    let mut section = String::new();
    let mut key = String::new();
    if let Some(span) = e.span() {
        let before = &text[..span.start.min(text.len())];
        let line_start = before.rfind('\n').map_or(0, |i| i + 1);
        let line = text[line_start..].lines().next().unwrap_or_default();
        if let Some((k, _)) = line.split_once('=') {
            key = k.trim().trim_matches('"').to_string();
        }
        // その行より前（その行を含む）で、最後に現れた節の見出し
        for l in text[..line_start + line.len()].lines().rev() {
            let l = l.trim();
            if l.starts_with('[') {
                section = l
                    .trim_start_matches('[')
                    .split(']')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                break;
            }
        }
    }
    Issue {
        section,
        key,
        message: format!("設定ファイルを読めない: {}", e.message()),
    }
}

/// 新しい設定ファイルの内容を検査する。
/// `host` が true のときは、この機械の状態を使う検査（管理用の IF のサブネットとの重なり）も行う。
pub fn validate(text: &str, host: bool) -> Checked {
    let fail = |issue: Issue| Checked {
        errors: vec![issue],
        warnings: Vec::new(),
        settings: None,
    };
    let file: FileConfig = match toml::from_str(text) {
        Ok(f) => f,
        Err(e) => return fail(issue_from_toml(text, &e)),
    };
    let settings = match Settings::resolve(Some(file), &SettingsArgs::default()) {
        Ok(s) => s,
        Err(e) => return fail(issue_from_message(&format!("{e:#}"))),
    };
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    // net plan と同じ検査：ポートの分担、プレフィックスで決まる手順
    if let Err(e) = settings.xdp_slots() {
        errors.push(issue_from_message(&format!("{e:#}")));
    }
    let forwards = settings.port_forwards.iter().filter(|f| f.enabled).count();
    let mut psid_known = false;
    match settings.effective_prefix() {
        Ok(Some(prefix)) => match settings.params_for(&prefix) {
            Ok(params) => {
                psid_known = true;
                if let Err(e) = net::plan_map(&settings, &params) {
                    errors.push(issue_from_message(&format!("{e:#}")));
                }
                // ポート開放：外側ポートが、自分のポートセット（XDP が使う分）にあるか
                for message in settings.port_forward_errors(&params.ports) {
                    errors.push(issue_from_message(&message));
                }
            }
            Err(e) => errors.push(issue_from_message(&format!("{e:#}"))),
        },
        Ok(None) => {}
        Err(e) => warnings.push(format!("プレフィックスの状態を読めない: {e:#}")),
    }
    if forwards > 0 && settings.datapath == Datapath::Fallback {
        warnings.push(
            "[[port_forwards]]：[datapath] mode が fallback（通常経路だけで転送する設定）なので、ポート開放は効かない"
                .into(),
        );
    } else if forwards > 0 && !psid_known {
        warnings.push(
            "[[port_forwards]]：プレフィックスをまだ受け取っていないので、external_port が自分のポートセットにあるかを判定できない（外れている行は、mapex run が入れずに警告を記録する）"
                .into(),
        );
    }
    if host {
        let check = net::mgmt_check(&settings);
        warnings.extend(check.warnings);
        errors.extend(check.conflicts.iter().map(|c| {
            let mut issue = issue_from_message(c);
            // 重なりの相手は、[lan]・[[segments]]・[[routes]] のどれか。文からは決められないので、分かる範囲で入れる
            if issue.section.is_empty() && c.contains("家の LAN") {
                issue.section = "lan".into();
                issue.key = "address".into();
            }
            issue
        }));
    }
    Checked {
        settings: errors.is_empty().then_some(settings),
        errors,
        warnings,
    }
}

/// 差分の 1 項目（節・キーの単位）。秘密の値は `old`・`new` を出さない。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Change {
    pub section: String,
    pub key: String,
    /// added・removed・changed
    pub change: &'static str,
    pub old: Option<Json>,
    pub new: Option<Json>,
    pub secret: bool,
}

/// 値を差分に出さないキー（SNMP の community、パスワードなど）。
fn is_secret(key: &str) -> bool {
    ["community", "password", "secret", "token"]
        .iter()
        .any(|w| key.contains(w))
}

fn is_table_array(v: &Value) -> bool {
    matches!(v, Value::Array(a) if !a.is_empty() && a.iter().all(Value::is_table))
}

/// 設定を（節, キー）→ 値の表にする。入れ子の表は `a.b`、表の配列は `a[0]` の形の節にする。
fn flatten(root: &toml::Table) -> BTreeMap<(String, String), Value> {
    fn table(section: &str, t: &toml::Table, out: &mut BTreeMap<(String, String), Value>) {
        for (k, v) in t {
            let child = if section.is_empty() {
                k.clone()
            } else {
                format!("{section}.{k}")
            };
            match v {
                Value::Table(inner) => table(&child, inner, out),
                v if is_table_array(v) => {
                    for (i, item) in v.as_array().into_iter().flatten().enumerate() {
                        if let Value::Table(inner) = item {
                            table(&format!("{child}[{i}]"), inner, out);
                        }
                    }
                }
                v => {
                    out.insert((section.to_string(), k.clone()), v.clone());
                }
            }
        }
    }
    let mut out = BTreeMap::new();
    table("", root, &mut out);
    out
}

/// 2 つの設定ファイルの内容の差分。
pub fn diff(old: &str, new: &str) -> anyhow::Result<Vec<Change>> {
    let parse = |what: &str, text: &str| -> anyhow::Result<toml::Table> {
        toml::from_str(text).map_err(|e| anyhow::anyhow!("{what}を読めない: {}", e.message()))
    };
    let old = flatten(&parse("現在の設定ファイル", old)?);
    let new = flatten(&parse("新しい設定ファイル", new)?);
    let to_json = |v: &Value| serde_json::to_value(v).unwrap_or(Json::Null);
    let mut changes = Vec::new();
    let keys: std::collections::BTreeSet<_> = old.keys().chain(new.keys()).collect();
    for id in keys {
        let (a, b) = (old.get(id), new.get(id));
        if a == b {
            continue;
        }
        let secret = is_secret(&id.1);
        changes.push(Change {
            section: id.0.clone(),
            key: id.1.clone(),
            change: match (a, b) {
                (None, _) => "added",
                (_, None) => "removed",
                _ => "changed",
            },
            old: a.filter(|_| !secret).map(to_json),
            new: b.filter(|_| !secret).map(to_json),
            secret,
        });
    }
    Ok(changes)
}

/// 変更を適用するために起動し直す範囲。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
    /// `mapex-console` だけ
    Console,
    /// `mapex-snmpd` だけ
    Snmpd,
    /// `net up` が置く設定の断片（chrony・rsyslog・systemd-resolved）の置き直しと、そのサービスの読み直し
    Files,
    /// `mapex-dnsmasq` だけ
    Dnsmasq,
    /// `mapex-run` に読み直させる（`systemctl reload`。XDP は載せたまま。ポート開放）
    Reload,
    /// `mapex-run`（XDP の載せ直し）
    Run,
    /// `mapex-net` と、その下のすべて
    Net,
}

/// 1 つの変更が要する範囲。どれにも当たらなければ空（起動し直すものは無い）。
/// 判断がつかないものは、`mapex-net` 以下すべて（安全な側）にする。表は `crates/mapex/systemd/README.md`。
fn scope_of(change: &Change) -> Vec<Scope> {
    let top = change.section.split(['.', '[']).next().unwrap_or_default();
    let key = change.key.as_str();
    // 表の配列（[[dhcp.hosts]] など）の中のキーは、節の先頭の名前だけで決める
    let nested = change.section != top;
    vec![match top {
        "notify" => return Vec::new(),
        "console" => Scope::Console,
        "dhcp" => Scope::Dnsmasq,
        "dns" if nested || !matches!(key, "enabled" | "use_for_router") => Scope::Dnsmasq,
        // systemd-resolved の断片と、dnsmasq の両方（断片のほかの手順が変わる場合は、impact が Net にする）
        "dns" => return vec![Scope::Files, Scope::Dnsmasq],
        // chrony・rsyslog の断片
        "ntp" | "syslog" => Scope::Files,
        "lan_ipv6" if key == "ra" => Scope::Dnsmasq,
        "snmp" if matches!(key, "community" | "allow_from") => Scope::Snmpd,
        "timeouts" => Scope::Run,
        // ポート開放：mapex run が、起動し直さずに読み直す
        "port_forwards" => Scope::Reload,
        "datapath"
            if matches!(
                key,
                "xdp_mode"
                    | "max_shared_conns"
                    | "wan_spread_cpus"
                    | "wan_spread_queue"
                    | "gc_interval_ms"
            ) =>
        {
            Scope::Run
        }
        _ => Scope::Net,
    }]
}

/// 置き直す断片に対応するサービスの名前（`impact.restart` に出す）。
fn fragment_services(old: &Settings, new: &Settings) -> Vec<String> {
    let changed = net::changed_files(old, new);
    let mut names = Vec::new();
    for s in [old, new] {
        let sv = &s.lan_services;
        let mut add = |path: &Path, name: &str| {
            if changed.iter().any(|c| c == path) && !names.iter().any(|n| n == name) {
                names.push(name.to_string());
            }
        };
        add(&sv.chrony_fragment, "chrony");
        add(&sv.resolved_fragment, "systemd-resolved");
        if let Some(sl) = &s.syslog {
            add(&sl.fragment, "rsyslog");
        }
    }
    names
}

/// 適用の影響。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Impact {
    /// 起動し直す unit（順序は、起動の順）。動いていない unit・設定で使わない unit は、適用のときに飛ばす
    pub restart: Vec<String>,
    /// 起動し直さずに、設定を読み直させる unit（`systemctl reload`）。ポート開放だけの変更では `mapex-run`。
    /// リンクは落ちず、NAT 表も消えない（開放する外側ポートを、そのとき使っていた通信だけが切れる）
    pub reload: Vec<String>,
    /// XDP を載せ直す（NIC のリンクが数秒落ちる）
    pub link_down: bool,
    /// LAN 側のアドレス（管理画面・SSH の到達先）が変わる
    pub lan_address_change: bool,
    /// NAT 表が消える（通信中の接続が切れる）
    pub nat_reset: bool,
    #[serde(skip)]
    pub scopes: Vec<Scope>,
}

/// `mapex run` に読み直させた後、NAT 表のポート開放が設定と合うまで待つ。
fn wait_port_forwards(settings: &Settings) -> anyhow::Result<()> {
    const TRIES: u32 = 25;
    for i in 0..TRIES {
        std::thread::sleep(std::time::Duration::from_millis(200));
        match crate::port_forwards_applied(settings) {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            // 表を読めないときは、最後の 1 回だけエラーにする
            Err(e) if i + 1 == TRIES => {
                return Err(
                    e.context("mapex run の NAT 表を読めない（ポート開放の反映を確認できない）")
                );
            }
            Err(_) => {}
        }
    }
    anyhow::bail!(
        "mapex run が、[[port_forwards]] の変更を {} 秒のうちに反映しなかった（mapex-run の記録を確認する）",
        TRIES / 5
    )
}

/// 差分と、変更の前後の設定から、適用の影響を決める。
/// `old` が None（現在の設定ファイルが読めない・誤りがある）のときは、`mapex-net` 以下すべてにする。
pub fn impact(changes: &[Change], old: Option<&Settings>, new: &Settings) -> Impact {
    let mut scopes: Vec<Scope> = changes.iter().flat_map(scope_of).collect();
    if old.is_none() && !changes.is_empty() {
        scopes.push(Scope::Net);
    }
    // 断片の置き直しだけで済むのは、断片のほかの net up の手順が変わらない場合だけ
    if scopes.contains(&Scope::Files) && !old.is_some_and(|o| net::same_except_files(o, new)) {
        scopes.push(Scope::Net);
    }
    scopes.sort_unstable();
    scopes.dedup();
    if scopes.contains(&Scope::Net) {
        scopes = vec![Scope::Net];
    }
    // mapex-run を起動し直す場合は、起動のときに読む
    if scopes.contains(&Scope::Run) {
        scopes.retain(|s| *s != Scope::Reload);
    }
    let xdp = |s: &Settings| s.datapath != Datapath::Fallback;
    let restart = if scopes == [Scope::Net] {
        let mut units = vec!["mapex-net".to_string()];
        if xdp(new) {
            units.push("mapex-run".into());
        }
        if new.prefix.is_none() {
            units.push(format!("mapex-dhcpcd@{}", new.wan_iface));
        }
        if new.lan_services.needs_dnsmasq() {
            units.push("mapex-dnsmasq".into());
        }
        if let Some(b) = &new.backup {
            units.push(format!("mapex-dhcpcd-backup@{}", b.iface));
        }
        if new.snmp.is_some() {
            units.push("mapex-snmpd".into());
        }
        // mapex-net を止めると、管理画面も止まる（PartOf）
        units.push("mapex-console".into());
        units
    } else {
        scopes
            .iter()
            .flat_map(|s| match s {
                Scope::Run => vec!["mapex-run".to_string()],
                Scope::Reload => Vec::new(),
                Scope::Dnsmasq => vec!["mapex-dnsmasq".into()],
                Scope::Snmpd => vec!["mapex-snmpd".into()],
                Scope::Console => vec!["mapex-console".into()],
                // 断片を置き直して、読み直させるサービス
                Scope::Files => old.map_or_else(Vec::new, |o| fragment_services(o, new)),
                Scope::Net => unreachable!("Net は単独で扱う"),
            })
            .collect()
    };
    let datapath = scopes.iter().any(|s| matches!(s, Scope::Net | Scope::Run));
    let reload = if scopes.contains(&Scope::Reload) && xdp(new) {
        vec!["mapex-run".to_string()]
    } else {
        Vec::new()
    };
    Impact {
        restart,
        reload,
        link_down: datapath && (xdp(new) || old.is_none_or(xdp)),
        lan_address_change: old
            .is_some_and(|o| o.lan_address != new.lan_address || o.lan_iface != new.lan_iface),
        nat_reset: datapath,
        scopes,
    }
}

/// 管理画面からの適用で、現在の設定から変えさせないキー（`--lock-paths`）。
/// `net up`・unit が root でそのまま実行するコマンド（argv）と、書き込み・読み取りを行うファイルの場所。
/// `*` は、その節のすべてのキー。
pub const LOCKED_KEYS: &[(&str, &str)] = &[
    ("services", "*"),
    ("syslog", "fragment"),
    ("syslog", "restart"),
    ("snmp", "dir"),
    ("map", "prefix_state"),
    ("backup", "state"),
];

/// 差分のうち、`LOCKED_KEYS` に当たるもの（追加・削除・変更のどれも）を、誤りの形で返す。
pub fn locked_changes(changes: &[Change]) -> Vec<Issue> {
    changes
        .iter()
        .filter(|c| {
            LOCKED_KEYS
                .iter()
                .any(|(s, k)| *s == c.section && (*k == "*" || *k == c.key))
        })
        .map(|c| Issue {
            section: c.section.clone(),
            key: c.key.clone(),
            message: "このキーは、この方法では変更できない（--lock-paths。実行するコマンドとファイルの場所は、現在の設定のままにする）".into(),
        })
        .collect()
}

/// 設定ファイルを読む（検査はしない）。
fn read(path: &Path) -> anyhow::Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("{} を開けない", path.display()))
}

fn print_issues(checked: &Checked) {
    for w in &checked.warnings {
        say!("警告：{w}");
    }
    for e in &checked.errors {
        let place = match (e.section.is_empty(), e.key.is_empty()) {
            (true, _) => String::new(),
            (false, true) => format!("[{}] ", e.section),
            (false, false) => format!("[{}] {}: ", e.section, e.key),
        };
        say!("エラー：{place}{}", e.message);
    }
}

/// `mapex config validate`。戻り値は終了コード。
pub fn cmd_validate(file: &Path, json_out: bool) -> anyhow::Result<i32> {
    let checked = validate(&read(file)?, true);
    let ok = checked.errors.is_empty();
    if json_out {
        say!(
            "{}",
            json!({ "ok": ok, "errors": checked.errors, "warnings": checked.warnings })
        );
    } else {
        print_issues(&checked);
        if ok {
            say!("誤りは無い: {}", file.display());
        }
    }
    Ok(i32::from(!ok))
}

/// 差分と影響。`diff`・`apply`・`status` が同じ形で使う。
pub struct Planned {
    pub changes: Vec<Change>,
    pub impact: Impact,
}

/// 新しい設定（検査済み）と現在の設定ファイルから、差分と影響を決める。
pub fn plan(current: &str, new_text: &str, new: &Settings) -> anyhow::Result<Planned> {
    let changes = diff(current, new_text)?;
    // 現在の設定は、この機械の状態を使う検査をしない（すでに適用されているため）
    let old = validate(current, false).settings;
    let impact = impact(&changes, old.as_ref(), new);
    Ok(Planned { changes, impact })
}

/// `mapex config diff`。戻り値は終了コード。
pub fn cmd_diff(
    current: &Path,
    file: &Path,
    json_out: bool,
    lock_paths: bool,
) -> anyhow::Result<i32> {
    let new_text = read(file)?;
    let checked = validate(&new_text, true);
    let Some(new) = &checked.settings else {
        if json_out {
            say!(
                "{}",
                json!({ "ok": false, "errors": checked.errors, "warnings": checked.warnings })
            );
        } else {
            print_issues(&checked);
        }
        return Ok(1);
    };
    let planned = plan(&read(current)?, &new_text, new)?;
    let locked = if lock_paths {
        locked_changes(&planned.changes)
    } else {
        Vec::new()
    };
    if !locked.is_empty() {
        let checked = Checked {
            errors: locked,
            warnings: checked.warnings.clone(),
            settings: None,
        };
        if json_out {
            say!(
                "{}",
                json!({ "ok": false, "errors": checked.errors, "warnings": checked.warnings })
            );
        } else {
            print_issues(&checked);
        }
        return Ok(1);
    }
    if json_out {
        say!(
            "{}",
            json!({
                "ok": true,
                "warnings": checked.warnings,
                "changes": planned.changes,
                "impact": planned.impact,
            })
        );
    } else {
        print_issues(&checked);
        print_plan(&planned);
    }
    Ok(0)
}

pub fn print_plan(planned: &Planned) {
    if planned.changes.is_empty() {
        say!("差分は無い");
    }
    let show = |v: &Option<Json>| v.as_ref().map_or("（無し）".to_string(), Json::to_string);
    for c in &planned.changes {
        let place = if c.section.is_empty() {
            c.key.clone()
        } else {
            format!("[{}] {}", c.section, c.key)
        };
        if c.secret {
            say!("{place}: {}（値は表示しない）", c.change);
        } else {
            say!("{place}: {} → {}", show(&c.old), show(&c.new));
        }
    }
    let i = &planned.impact;
    say!(
        "起動し直す unit: {}",
        if i.restart.is_empty() {
            "無し".to_string()
        } else {
            i.restart.join(" ")
        }
    );
    if !i.reload.is_empty() {
        say!(
            "読み直させる unit（起動し直さない）: {}",
            i.reload.join(" ")
        );
    }
    let yes = |b: bool| if b { "あり" } else { "無し" };
    say!(
        "リンク断（XDP の載せ直し）: {} ／ NAT 表の消去: {} ／ LAN 側のアドレスの変更: {}",
        yes(i.link_down),
        yes(i.nat_reset),
        yes(i.lan_address_change)
    );
}

// ---------------------------------------------------------------------------
// 適用（apply・confirm・rollback・status・recover・history）
// ---------------------------------------------------------------------------

/// 確認待ちの印・控えた設定・直近の結果・履歴の置き場所の既定（権限 700。中のファイルは 600）。
pub const DEFAULT_STATE_DIR: &str = "/etc/mapex/config-state";
/// 残す履歴の世代の数。
const HISTORY_GENERATIONS: usize = 5;
/// 適用の途中のためのタイマーの余裕の既定（秒）。unit の起動し直し（XDP の載せ直しとリンクの復帰を含む）に
/// かかる時間より長くする。
const APPLY_MARGIN_SECS: u64 = 180;
/// 確認待ちのタイマーの unit 名（`systemd-run` の一時的な unit）。
const TIMER_UNIT: &str = "mapex-config-rollback";

/// testbed 用の差し替え（`mapex config` の隠し引数。どのサブコマンドの後にも書ける）。
/// 環境変数では差し替えない（root で動く適用が、呼び出し元の環境から実行するコマンドを受け取らないようにする）。
#[derive(Debug, Clone, Default, clap::Args)]
pub struct TestArgs {
    /// `systemctl` の代わりに実行するコマンド
    #[arg(long = "test-systemctl", hide = true, global = true)]
    pub systemctl: Option<PathBuf>,
    /// `systemd-run` の代わりに実行するコマンド
    #[arg(long = "test-systemd-run", hide = true, global = true)]
    pub systemd_run: Option<PathBuf>,
    /// 起動の ID（再起動に当たる状態を作る）
    #[arg(long = "test-boot-id", hide = true, global = true)]
    pub boot_id: Option<String>,
}

impl TestArgs {
    /// タイマーから実行する `mapex config rollback --auto` に、同じ差し替えを渡すための引数。
    fn passthrough(&self) -> Vec<std::ffi::OsString> {
        let mut out = Vec::new();
        let mut push = |name: &str, value: Option<std::ffi::OsString>| {
            if let Some(v) = value {
                out.push(name.into());
                out.push(v);
            }
        };
        push("--test-systemctl", self.systemctl.clone().map(Into::into));
        push(
            "--test-systemd-run",
            self.systemd_run.clone().map(Into::into),
        );
        push("--test-boot-id", self.boot_id.clone().map(Into::into));
        out
    }
}

/// `mapex config` の共通の引数。
#[derive(Debug, clap::Args)]
pub struct CfgArgs {
    /// 現在の設定ファイル
    #[arg(long, default_value = DEFAULT_CONFIG)]
    pub config: PathBuf,
    /// 確認待ちの印・控えた設定・直近の結果・履歴の置き場所
    #[arg(long, default_value = DEFAULT_STATE_DIR)]
    pub state_dir: PathBuf,
    /// `mapex net up` の状態ファイル（設定の断片だけを置き直すときに使う）
    #[arg(long, default_value = net::DEFAULT_STATE)]
    pub net_state: PathBuf,
    /// 結果を JSON で出力する
    #[arg(long)]
    pub json: bool,
    /// 適用の途中のためのタイマーの余裕（秒）。適用を始める前に、確認時間＋この値でタイマーを仕掛ける
    #[arg(long, hide = true, default_value_t = APPLY_MARGIN_SECS)]
    pub apply_margin: u64,
    /// testbed 用の差し替え（`mapex config` の隠し引数から入れる）
    #[arg(skip)]
    pub test: TestArgs,
}

impl CfgArgs {
    fn pending(&self) -> PathBuf {
        self.state_dir.join("pending.json")
    }
    fn rollback(&self) -> PathBuf {
        self.state_dir.join("rollback.toml")
    }
    fn last(&self) -> PathBuf {
        self.state_dir.join("last.json")
    }
    fn history(&self, n: usize) -> PathBuf {
        self.state_dir.join(format!("history/mapex.toml.{n}"))
    }
}

/// 確認待ちの印（`pending.json`）。
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
struct Pending {
    /// applying（適用の途中）・pending（確認待ち）
    phase: String,
    /// 適用したときの起動の ID。違っていれば、確認待ちのまま再起動されたことになる
    boot_id: String,
    started: u64,
    deadline: u64,
    timeout: u64,
    changes: Json,
    impact: Json,
    /// 適用の前に、`mapex-net` が動いていたか（戻すときに、この状態へ戻す）
    #[serde(default)]
    net_active: Option<bool>,
    /// 適用の前に、管理画面の unit が動いていたか
    #[serde(default)]
    console_active: Option<bool>,
}

/// 適用の前の unit の状態。
#[derive(Debug, Clone, Copy)]
struct Before {
    net: bool,
    console: bool,
}

impl Before {
    fn now(sd: &Systemd) -> Self {
        Self {
            net: sd.is_active("mapex-net"),
            console: sd.is_active("mapex-console"),
        }
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn boot_id(args: &CfgArgs) -> String {
    // testbed では、再起動に当たる状態を隠し引数で作る
    if let Some(id) = &args.test.boot_id {
        return id.clone();
    }
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// 権限 600 で、一時ファイルに書いてから置き換える（途中の内容が読まれないようにする）。
fn write_private(path: &Path, content: &str) -> anyhow::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = path.parent().context("置き場所が無い")?;
    if !dir.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("{} を作れない", dir.display()))?;
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(".{name}.new"));
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("{} を作れない", tmp.display()))?;
    f.write_all(content.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, path).with_context(|| format!("{} を置き換えられない", path.display()))
}

fn read_pending(args: &CfgArgs) -> anyhow::Result<Option<Pending>> {
    match std::fs::read_to_string(args.pending()) {
        Ok(text) => Ok(Some(
            serde_json::from_str(&text).context("確認待ちの印（pending.json）を読めない")?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).context("確認待ちの印（pending.json）を開けない"),
    }
}

fn write_last(args: &CfgArgs, result: &str, reason: &str) -> anyhow::Result<()> {
    write_private(
        &args.last(),
        &json!({ "result": result, "reason": reason, "time": now() }).to_string(),
    )
}

/// 同時に 2 つの操作（apply・confirm・rollback）が動かないようにする。
/// `wait` が偽のとき、ほかの操作がロックを持っていれば None。`wait` が真のときは、取れるまで待つ
/// （None は返さない。ロックの操作そのものが失敗した場合はエラーにし、ロックなしでは進まない）。
fn lock(args: &CfgArgs, wait: bool) -> anyhow::Result<Option<std::fs::File>> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if !args.state_dir.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&args.state_dir)
            .with_context(|| format!("{} を作れない", args.state_dir.display()))?;
    }
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(args.state_dir.join("lock"))
        .context("ロックのファイルを開けない")?;
    let op = if wait {
        libc::LOCK_EX
    } else {
        libc::LOCK_EX | libc::LOCK_NB
    };
    loop {
        // SAFETY: 開いているファイルの fd を渡すだけ
        if unsafe { libc::flock(file.as_raw_fd(), op) } == 0 {
            return Ok(Some(file));
        }
        let e = std::io::Error::last_os_error();
        match e.kind() {
            std::io::ErrorKind::Interrupted => continue,
            std::io::ErrorKind::WouldBlock if !wait => return Ok(None),
            _ => return Err(e).context("ロックを取れない"),
        }
    }
}

/// 適用の途中（phase が applying）の印が残っていて、適用のプロセスがもう動いていないか。
/// 適用のプロセスは、動いているあいだロックを持つ。ロックが取れれば、プロセスは動いていない（強制終了された）。
fn interrupted(args: &CfgArgs, pending: Option<&Pending>) -> bool {
    use std::os::fd::AsRawFd;
    if !pending.is_some_and(|p| p.phase == "applying") {
        return false;
    }
    // 読み取りで開く（管理画面のように、置き場所に書けない呼び出し元でも確認できるようにする）
    let Ok(file) = std::fs::File::open(args.state_dir.join("lock")) else {
        return true;
    };
    // SAFETY: 開いているファイルの fd を渡すだけ。ロックは、file を破棄したときに外れる
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

/// systemd の操作。testbed では、隠し引数（`--test-systemctl`・`--test-systemd-run`）でコマンドを差し替える。
struct Systemd {
    systemctl: PathBuf,
    systemd_run: PathBuf,
}

impl Systemd {
    fn new(args: &CfgArgs) -> Self {
        let or = |given: &Option<PathBuf>, default: &str| {
            given.clone().unwrap_or_else(|| PathBuf::from(default))
        };
        Self {
            systemctl: or(&args.test.systemctl, "systemctl"),
            systemd_run: or(&args.test.systemd_run, "systemd-run"),
        }
    }

    fn ctl(&self, args: &[&str]) -> anyhow::Result<()> {
        let out = std::process::Command::new(&self.systemctl)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .with_context(|| format!("{} を実行できない", self.systemctl.display()))?;
        if !out.status.success() {
            anyhow::bail!(
                "systemctl {} が失敗した（{}）: {}",
                args.join(" "),
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    fn is_active(&self, unit: &str) -> bool {
        self.ctl(&["is-active", "--quiet", unit]).is_ok()
    }

    /// 確認待ちのタイマーを仕掛ける。呼び出し元が終わっても動き続ける（systemd の一時的な timer unit）。
    fn arm(&self, args: &CfgArgs, timeout: u64) -> anyhow::Result<()> {
        // 前回の unit が残っていると、同じ名前では作れない
        // 前のタイマーから始まった取り消しが、ロックを待ったまま残っている場合も止める
        // （取り消しが実際に動いているあいだは、適用がロックを取れないので、ここには来ない）
        let _ = self.ctl(&["stop", &format!("{TIMER_UNIT}.timer")]);
        let _ = self.ctl(&["stop", &format!("{TIMER_UNIT}.service")]);
        let _ = self.ctl(&["reset-failed", &format!("{TIMER_UNIT}.service")]);
        let exe = std::env::current_exe().context("実行ファイルの場所が分からない")?;
        let out = std::process::Command::new(&self.systemd_run)
            .arg(format!("--unit={TIMER_UNIT}"))
            .arg(format!("--on-active={timeout}s"))
            .args(["--timer-property=AccuracySec=1s", "--collect", "--quiet"])
            .arg(exe)
            .args(["config", "rollback", "--auto", "--config"])
            .arg(&args.config)
            .arg("--state-dir")
            .arg(&args.state_dir)
            .arg("--net-state")
            .arg(&args.net_state)
            .args(args.test.passthrough())
            .stdin(std::process::Stdio::null())
            .output()
            .with_context(|| format!("{} を実行できない", self.systemd_run.display()))?;
        if !out.status.success() {
            anyhow::bail!(
                "確認待ちのタイマーを仕掛けられない: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    fn disarm(&self) {
        let _ = self.ctl(&["stop", &format!("{TIMER_UNIT}.timer")]);
    }
}

/// 設定で使う unit の名前（`mapex-net` の下のもの）。
fn dhcpcd_unit(s: &Settings) -> Option<String> {
    s.prefix
        .is_none()
        .then(|| format!("mapex-dhcpcd@{}", s.wan_iface))
}

/// 設定ファイルを `text` に置き換え、影響の範囲に応じて unit を起動し直す。
/// `text` は新しい設定ファイルの内容、`from` は置き換える前の設定、`to` は `text` の設定。`before` は、適用の前の unit の状態。
/// 適用の前に `mapex-net` が動いていなければ、ファイルだけを置き換える。
/// `restoring` は、元の設定に戻す場合。`mapex-net` がいま止まっていても（新しい設定で起動に失敗した後など）、
/// 「止める→書く→起動する」を行い、途中の unit の起動に失敗しても、残りの unit の起動を続ける。
/// 戻り値は、unit を操作したか。
fn switch(
    sd: &Systemd,
    args: &CfgArgs,
    scopes: &[Scope],
    (text, from, to): (&str, Option<&Settings>, &Settings),
    before: Before,
    restoring: bool,
) -> anyhow::Result<bool> {
    let xdp = to.datapath != Datapath::Fallback;
    if !before.net {
        write_private(&args.config, text)?;
        return Ok(false);
    }
    if scopes.contains(&Scope::Net) || (restoring && !sd.is_active("mapex-net")) {
        // mapex-net を止めると、その下の unit もすべて止まる（PartOf）。WAN の IF 名が変わる場合に備えて、
        // 前の名前の dhcpcd の unit は名前を指定して止める
        if let Some(unit) = from.and_then(dhcpcd_unit) {
            let _ = sd.ctl(&["stop", &unit]);
        }
        let stopped = sd.ctl(&["stop", "mapex-net"]);
        if !restoring {
            stopped?;
        }
        write_private(&args.config, text)?;
        // 戻す場合は、失敗しても残りの unit の起動を続け、最初の失敗を返す
        let mut first: Option<anyhow::Error> = None;
        let mut start = |unit: &str| -> anyhow::Result<()> {
            match sd.ctl(&["start", unit]) {
                Err(e) if restoring => {
                    first.get_or_insert(e);
                    Ok(())
                }
                r => r,
            }
        };
        start("mapex-net")?;
        if xdp {
            start("mapex-run")?;
        }
        if let Some(unit) = dhcpcd_unit(to) {
            start(&unit)?;
        }
        if to.lan_services.needs_dnsmasq() {
            start("mapex-dnsmasq")?;
        }
        if let Some(b) = &to.backup {
            start(&format!("mapex-dhcpcd-backup@{}", b.iface))?;
        }
        if to.snmp.is_some() {
            start("mapex-snmpd")?;
        }
        if before.console {
            start("mapex-console")?;
        }
        return first.map_or(Ok(true), Err);
    }
    write_private(&args.config, text)?;
    for scope in scopes {
        match scope {
            Scope::Files => {
                if let Some(from) = from {
                    net::refresh_files(from, to, &args.net_state)?;
                }
            }
            Scope::Run if xdp => sd.ctl(&["restart", "mapex-run"])?,
            Scope::Run => {}
            // 動いていなければ、次の起動のときに読む
            Scope::Reload if xdp && sd.is_active("mapex-run") => {
                sd.ctl(&["reload", "mapex-run"])?;
                // systemctl reload は、シグナルを送った時点で成功を返す。mapex run が読み直して、
                // NAT 表が新しい設定と合うまで待つ（合わなければ、適用の失敗として元の設定に戻す）
                if !net::backup_active(&args.net_state) {
                    wait_port_forwards(to)?;
                }
            }
            Scope::Reload => {}
            // 設定で使わなくなった場合は、止める
            Scope::Dnsmasq if to.lan_services.needs_dnsmasq() => {
                sd.ctl(&["restart", "mapex-dnsmasq"])?
            }
            Scope::Dnsmasq => sd.ctl(&["stop", "mapex-dnsmasq"])?,
            Scope::Snmpd if to.snmp.is_some() => sd.ctl(&["restart", "mapex-snmpd"])?,
            Scope::Snmpd => sd.ctl(&["stop", "mapex-snmpd"])?,
            // 管理画面の設定の内容は、管理画面の側が検査する（動かさない設定なら、unit の条件で起動しない）
            Scope::Console => {
                let r = sd.ctl(&["restart", "mapex-console"]);
                if before.console {
                    r?;
                }
            }
            Scope::Net => unreachable!("Net は上で扱う"),
        }
    }
    Ok(true)
}

/// 控えた設定（`rollback.toml`）に戻し、同じ方法で unit を起動し直す。
/// 設定ファイルを戻せた場合は、確認待ちの印と控えを消す（unit の起動に失敗していても消す）。
/// unit の状態は、適用の前の状態（確認待ちの印に控えたもの）へ戻す：`mapex-net` が動いていたなら、いま止まっていても
/// 起動し、管理画面が動いていたなら、いま止まっていても起動する。
fn restore(sd: &Systemd, args: &CfgArgs) -> anyhow::Result<()> {
    let old_text = read(&args.rollback())?;
    let cur_text = read(&args.config).unwrap_or_default();
    let old = validate(&old_text, false).settings;
    let cur = validate(&cur_text, false).settings;
    let pending = read_pending(args).ok().flatten();
    let before = Before {
        net: pending
            .as_ref()
            .and_then(|p| p.net_active)
            .unwrap_or_else(|| sd.is_active("mapex-net")),
        console: pending
            .as_ref()
            .and_then(|p| p.console_active)
            .unwrap_or_else(|| sd.is_active("mapex-console")),
    };
    let mut result = match &old {
        Some(old) => {
            // 現在の設定（新しい設定）が読めない場合は、mapex-net 以下すべてを起動し直す
            let scopes = match diff(&cur_text, &old_text) {
                Ok(changes) => impact(&changes, cur.as_ref(), old).scopes,
                Err(_) => vec![Scope::Net],
            };
            switch(
                sd,
                args,
                &scopes,
                (&old_text, cur.as_ref(), old),
                before,
                true,
            )
            .map(|_| ())
        }
        // 控えた設定に誤りがある（適用の前から誤っていた）場合は、ファイルだけを戻す
        None => write_private(&args.config, &old_text),
    };
    // 新しい設定で管理画面が起動に失敗していた場合も、元の設定で起動する（動いていれば、何も起きない）
    if before.net && before.console {
        let started = sd.ctl(&["start", "mapex-console"]);
        if result.is_ok() {
            result = started;
        }
    }
    // 控えと印を消すのは、設定ファイルが元の内容になった場合だけ。書けなかった場合は残し、
    // 適用の途中で止まった状態（interrupted）として扱う（次の rollback・apply・起動時の recover が、もう一度戻す）
    if std::fs::read_to_string(&args.config).is_ok_and(|now| now == old_text) {
        let _ = std::fs::remove_file(args.pending());
        let _ = std::fs::remove_file(args.rollback());
    } else if let Some(mut p) = pending {
        p.phase = "applying".into();
        if let Ok(text) = serde_json::to_string(&p) {
            let _ = write_private(&args.pending(), &text);
        }
    }
    result
}

fn emit(json_out: bool, value: Json, text: impl FnOnce()) {
    if json_out {
        say!("{value}");
    } else {
        text();
    }
}

/// `mapex config apply`。戻り値は終了コード。
/// `lock_paths` は、`LOCKED_KEYS` のキーが現在の設定と違えば、何も変更せずにエラーにする（管理画面からの適用）。
pub fn cmd_apply(
    args: &CfgArgs,
    file: &Path,
    timeout: u64,
    lock_paths: bool,
) -> anyhow::Result<i32> {
    let fail = |message: String| {
        emit(args.json, json!({ "ok": false, "error": message }), || {
            say!("エラー：{message}")
        });
        Ok(1)
    };
    let new_text = read(file)?;
    let checked = validate(&new_text, true);
    let Some(new) = &checked.settings else {
        emit(
            args.json,
            json!({ "ok": false, "errors": checked.errors, "warnings": checked.warnings }),
            || print_issues(&checked),
        );
        return Ok(1);
    };
    let Some(_lock) = lock(args, false)? else {
        return fail("ほかの適用・確定・取り消しが実行中".into());
    };
    match read_pending(args)? {
        Some(p) if p.phase == "pending" => {
            return fail(
                "前の適用が確認待ち（mapex config confirm か rollback を先に実行する）".into(),
            );
        }
        // 前の適用が途中で止まっている（ロックを取れたので、そのプロセスはもう動いていない）。
        // 控えた設定に戻してから、今回の適用を始める
        Some(_) => {
            net::guard_signals();
            let sd = Systemd::new(args);
            let restored = restore(&sd, args);
            sd.disarm();
            if let Err(e) = restored {
                let reason = format!("前の適用が途中で止まっていて、元の設定に戻せない: {e:#}");
                write_last(args, "failed", &reason)?;
                return fail(reason);
            }
            write_last(
                args,
                "failed",
                "適用が途中で止まっていた（次の適用の前に、元の設定に戻した）",
            )?;
        }
        None => {}
    }
    let cur_text = read(&args.config)?;
    let planned = plan(&cur_text, &new_text, new)?;
    if lock_paths {
        let locked = locked_changes(&planned.changes);
        if !locked.is_empty() {
            let checked = Checked {
                errors: locked,
                warnings: checked.warnings.clone(),
                settings: None,
            };
            emit(
                args.json,
                json!({ "ok": false, "errors": checked.errors, "warnings": checked.warnings }),
                || print_issues(&checked),
            );
            return Ok(1);
        }
    }
    if planned.changes.is_empty() {
        emit(
            args.json,
            json!({ "ok": true, "state": "idle", "changes": [], "impact": planned.impact }),
            || say!("差分は無い（何も変更していない）"),
        );
        return Ok(0);
    }
    let old = validate(&cur_text, false).settings;
    let sd = Systemd::new(args);
    // 途中で SSH が切れても（SIGHUP）、最後まで実行する
    net::guard_signals();
    let before = Before::now(&sd);
    let mut pending = Pending {
        phase: "applying".into(),
        boot_id: boot_id(args),
        started: now(),
        deadline: 0,
        timeout,
        changes: serde_json::to_value(&planned.changes)?,
        impact: serde_json::to_value(&planned.impact)?,
        net_active: Some(before.net),
        console_active: Some(before.console),
    };
    write_private(&args.rollback(), &cur_text)?;
    write_private(&args.pending(), &serde_json::to_string(&pending)?)?;
    // 適用を始める前に、タイマーを仕掛ける（適用のプロセスが途中で終わっても、自動で元の設定に戻る）。
    // 適用が終わったら、確認時間で仕掛け直す
    if let Err(e) = sd.arm(args, timeout + args.apply_margin) {
        let _ = std::fs::remove_file(args.pending());
        let _ = std::fs::remove_file(args.rollback());
        return fail(format!("{e:#}（何も変更していない）"));
    }
    let applied = switch(
        &sd,
        args,
        &planned.impact.scopes,
        (&new_text, old.as_ref(), new),
        before,
        false,
    )
    .and_then(|units| {
        pending.phase = "pending".into();
        pending.deadline = now() + timeout;
        write_private(&args.pending(), &serde_json::to_string(&pending)?)?;
        sd.arm(args, timeout)?;
        Ok(units)
    });
    match applied {
        Ok(units) => {
            emit(
                args.json,
                json!({
                    "ok": true,
                    "state": "pending",
                    "timeout": timeout,
                    "deadline": pending.deadline,
                    "units_restarted": units,
                    "warnings": checked.warnings,
                    "changes": planned.changes,
                    "impact": planned.impact,
                }),
                || {
                    print_plan(&planned);
                    if !units {
                        say!("mapex-net が動いていないので、設定ファイルだけを置き換えた");
                    }
                    say!(
                        "適用した。{timeout} 秒のうちに mapex config confirm を実行しなければ、元の設定に戻す"
                    );
                },
            );
            Ok(0)
        }
        Err(e) => {
            let reason = format!("{e:#}");
            let restored = restore(&sd, args);
            // 戻せなかった場合は、タイマーを残す（タイマーが、もう一度戻す）
            if restored.is_ok() {
                sd.disarm();
            }
            let detail = match &restored {
                Ok(()) => "元の設定に戻した".to_string(),
                Err(e) => format!("元の設定に戻す処理も失敗した: {e:#}"),
            };
            write_last(args, "failed", &format!("{reason}（{detail}）"))?;
            emit(
                args.json,
                json!({ "ok": false, "error": reason, "rolled_back": restored.is_ok(), "detail": detail }),
                || say!("エラー：適用に失敗した: {reason}\n{detail}"),
            );
            Ok(1)
        }
    }
}

/// 履歴に、確定した適用の前の設定を足す（新しいものが 1 番）。
fn push_history(args: &CfgArgs, text: &str) -> anyhow::Result<()> {
    for n in (1..HISTORY_GENERATIONS).rev() {
        let from = args.history(n);
        if from.exists() {
            std::fs::rename(&from, args.history(n + 1))?;
        }
    }
    write_private(&args.history(1), text)
}

/// `mapex config confirm`。
pub fn cmd_confirm(args: &CfgArgs) -> anyhow::Result<i32> {
    let _lock = lock(args, true)?;
    let fail = |message: &str| {
        emit(args.json, json!({ "ok": false, "error": message }), || {
            say!("エラー：{message}")
        });
        Ok(1)
    };
    match read_pending(args)? {
        None => return fail("確認待ちの適用は無い"),
        Some(p) if p.phase != "pending" => {
            return fail("適用の途中で止まっている（mapex config rollback で元に戻す）");
        }
        Some(_) => {}
    }
    // 先に印を消す（ここで確定になる）。タイマーを止めるのは、その後にする：タイマーを先に止めてから
    // 印を消す前に終わると、確認待ちの印だけが残り、自動で戻らない状態になる。
    // 印を消した後にタイマーが動いても、取り消しの側は印が無いので何もしない
    let old = read(&args.rollback());
    std::fs::remove_file(args.pending()).context("確認待ちの印を消せない")?;
    Systemd::new(args).disarm();
    if let Ok(old) = old {
        push_history(args, &old)?;
    }
    let _ = std::fs::remove_file(args.rollback());
    write_last(args, "confirmed", "")?;
    emit(
        args.json,
        json!({ "ok": true, "result": "confirmed" }),
        || say!("確定した"),
    );
    Ok(0)
}

/// `mapex config rollback`。`auto` は、確認待ちのタイマーから呼ばれた場合。
pub fn cmd_rollback(args: &CfgArgs, auto: bool) -> anyhow::Result<i32> {
    let _lock = lock(args, true)?;
    let Some(pending) = read_pending(args)? else {
        // タイマーと confirm が重なった場合。タイマーの側は何もしない
        if auto {
            return Ok(0);
        }
        emit(
            args.json,
            json!({ "ok": false, "error": "確認待ちの適用は無い" }),
            || say!("エラー：確認待ちの適用は無い"),
        );
        return Ok(1);
    };
    let applying = pending.phase != "pending";
    let sd = Systemd::new(args);
    net::guard_signals();
    if !auto {
        sd.disarm();
    }
    let (result, reason) = if auto && applying {
        (
            "rolled_back_auto",
            "適用が途中で止まっていた（タイマーが元の設定に戻した）",
        )
    } else if auto {
        ("rolled_back_auto", "確認待ちの時間のうちに確定されなかった")
    } else {
        ("rolled_back", "取り消しの指示")
    };
    match restore(&sd, args) {
        Ok(()) => {
            write_last(args, result, reason)?;
            emit(args.json, json!({ "ok": true, "result": result }), || {
                say!("元の設定に戻した")
            });
            Ok(0)
        }
        Err(e) => {
            let reason = format!("元の設定に戻す処理に失敗した: {e:#}");
            write_last(args, "failed", &reason)?;
            emit(args.json, json!({ "ok": false, "error": reason }), || {
                say!("エラー：{reason}")
            });
            Ok(1)
        }
    }
}

/// `mapex config recover`：確認待ちのまま再起動された場合に、元の設定へ戻す（`mapex-net` の起動の前に呼ぶ）。
/// unit は操作しない（起動の前なので、戻した設定で起動する）。
pub fn cmd_recover(args: &CfgArgs) -> anyhow::Result<i32> {
    // 確認待ちの印が無ければ、何も作らずに終わる（起動のたびに呼ばれる）
    if !args.pending().exists() {
        return Ok(0);
    }
    // 適用が実行中（適用が mapex-net を起動し直している途中に、ここが呼ばれる）なら、何もしない。
    // ロックを待つと、適用が mapex-net の起動を待ち、ここが適用の終了を待つ形で止まる
    let Some(_lock) = lock(args, false)? else {
        return Ok(0);
    };
    let Some(p) = read_pending(args)? else {
        return Ok(0);
    };
    let rebooted = p.boot_id != boot_id(args);
    if !rebooted && p.phase == "pending" {
        // 同じ起動のあいだの確認待ちは、タイマーが扱う
        return Ok(0);
    }
    // 再起動された、または、適用が途中で止まったまま残っている：設定ファイルだけを戻す
    write_private(&args.config, &read(&args.rollback())?)?;
    let _ = std::fs::remove_file(args.rollback());
    std::fs::remove_file(args.pending()).context("確認待ちの印を消せない")?;
    if rebooted {
        write_last(
            args,
            "rolled_back_boot",
            "確認待ちのまま再起動されたので、起動時に元の設定へ戻した",
        )?;
        say!("確認待ちのまま再起動されたので、元の設定へ戻した");
    } else {
        write_last(
            args,
            "failed",
            "適用が途中で止まっていた（mapex-net の起動の前に、元の設定へ戻した）",
        )?;
        say!("適用が途中で止まっていたので、元の設定へ戻した");
    }
    Ok(0)
}

/// `mapex config status`。
pub fn cmd_status(args: &CfgArgs) -> anyhow::Result<i32> {
    let pending = read_pending(args)?;
    let last: Option<Json> = std::fs::read_to_string(args.last())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok());
    let state = match &pending {
        None => "idle",
        Some(p) if p.phase == "pending" => "pending",
        // 適用のプロセスが動いていない（強制終了された）
        Some(_) if interrupted(args, pending.as_ref()) => "interrupted",
        Some(_) => "applying",
    };
    let remaining = pending
        .as_ref()
        .filter(|p| p.phase == "pending")
        .map(|p| p.deadline.saturating_sub(now()));
    let value = json!({
        "ok": true,
        "state": state,
        "pending": pending.as_ref().map(|p| json!({
            "remaining_secs": remaining,
            "started": p.started,
            "deadline": p.deadline,
            "timeout": p.timeout,
            "changes": p.changes,
            "impact": p.impact,
        })),
        "last": last,
    });
    emit(args.json, value, || {
        match state {
            "pending" => say!(
                "確認待ち：残り {} 秒（mapex config confirm で確定、rollback で元に戻す）",
                remaining.unwrap_or(0)
            ),
            "applying" => say!("適用の途中（実行中）"),
            "interrupted" => say!(
                "適用が途中で止まっている（プロセスは動いていない）。mapex config rollback で元に戻す。次の apply も、元に戻してから始める"
            ),
            _ => say!("確認待ちの適用は無い"),
        }
        if let Some(p) = &pending {
            let n = p.changes.as_array().map_or(0, Vec::len);
            let units: Vec<&str> = p.impact["restart"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Json::as_str)
                .collect();
            say!("変更 {n} 件、起動し直す unit: {}", units.join(" "));
        }
        if let Some(l) = &last {
            say!(
                "直近の結果: {}（時刻 {}）{}",
                l["result"].as_str().unwrap_or_default(),
                l["time"],
                l["reason"].as_str().unwrap_or_default()
            );
        }
    });
    Ok(0)
}

/// `mapex config history`。
pub fn cmd_history(args: &CfgArgs) -> anyhow::Result<i32> {
    let entries: Vec<Json> = (1..=HISTORY_GENERATIONS)
        .filter_map(|n| {
            let meta = std::fs::metadata(args.history(n)).ok()?;
            let time = meta
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_secs();
            Some(json!({ "n": n, "time": time, "bytes": meta.len() }))
        })
        .collect();
    emit(args.json, json!({ "ok": true, "history": entries }), || {
        if entries.is_empty() {
            say!("履歴は無い");
        }
        for e in &entries {
            say!("{}: 時刻 {}、{} バイト", e["n"], e["time"], e["bytes"]);
        }
    });
    Ok(0)
}

/// 履歴の `n` 番のファイル（`restore-from-history` が `apply` に渡す）。
pub fn history_file(args: &CfgArgs, n: usize) -> anyhow::Result<PathBuf> {
    let path = args.history(n);
    if !(1..=HISTORY_GENERATIONS).contains(&n) || !path.exists() {
        anyhow::bail!("履歴の {n} 番は無い");
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"
[interfaces]
wan0 = "wan0"
lan0 = "lan0"
mgmt0 = "mgmt0"
[roles]
wan = "wan0"
lan = ["lan0"]
management = ["mgmt0", "lan"]
[map]
rule_ipv6 = "2001:db8::/40"
rule_ipv4 = "192.0.2.0/24"
ea_bits = 16
psid_offset = 4
br_address = "2001:db8:ffff::1"
prefix = "2001:db8:42:a700::/56"
[lan]
address = "192.168.1.1/24"
[datapath]
mode = "xdp"
[dhcp]
enabled = true
range_start = "192.168.1.100"
range_end = "192.168.1.199"
[dns]
enabled = true
upstream = ["2001:db8::53"]
"#;

    fn planned(new: &str) -> Planned {
        let checked = validate(new, false);
        assert!(checked.errors.is_empty(), "{:?}", checked.errors);
        plan(BASE, new, checked.settings.as_ref().unwrap()).unwrap()
    }

    #[test]
    fn validate_reports_section_and_key() {
        assert!(validate(BASE, false).errors.is_empty());
        // 未知のキー（TOML の読み込みの段階）
        let e = validate(&BASE.replace("[lan]\n", "[lan]\naddres = 1\n"), false).errors;
        assert_eq!(
            (e[0].section.as_str(), e[0].key.as_str()),
            ("lan", "addres")
        );
        // 値の検査（設定の検査の段階）
        let e = validate(&BASE.replace("ea_bits = 16", "ea_bits = 99"), false).errors;
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].section, "map");
        // 文法の誤り
        let e = validate("[lan\n", false).errors;
        assert!(e[0].message.contains("読めない"));
        // 依存の検査（[dns] use_for_router は [dns] enabled が要る、など）は、既存の検査のエラーがそのまま出る
        let e = validate(
            &BASE.replace(
                "[dns]\nenabled = true",
                "[dns]\nenabled = false\nuse_for_router = true",
            ),
            false,
        )
        .errors;
        assert_eq!(e.len(), 1, "{e:?}");
    }

    #[test]
    fn issue_from_message_forms() {
        let i = issue_from_message("[lan] address が正しくない: x");
        assert_eq!((i.section.as_str(), i.key.as_str()), ("lan", "address"));
        let i = issue_from_message("[[segments]] の名前が重なっている");
        assert_eq!((i.section.as_str(), i.key.as_str()), ("segments", ""));
        let i = issue_from_message("[[port_forwards]] の 2 番目 external_port = 80 は使えない：x");
        assert_eq!(
            (i.section.as_str(), i.key.as_str()),
            ("port_forwards", "external_port")
        );
        let i =
            issue_from_message("[[forward_rules]] の 1 番目：from と to が同じセグメント（lan）");
        assert_eq!((i.section.as_str(), i.key.as_str()), ("forward_rules", ""));
        let i = issue_from_message("tunnel_mtu（--tunnel-mtu）は 576 以上");
        assert_eq!(
            (i.section.as_str(), i.key.as_str()),
            ("datapath", "tunnel_mtu")
        );
        let i = issue_from_message("何かの誤り");
        assert_eq!((i.section.as_str(), i.key.as_str()), ("", ""));
    }

    #[test]
    fn diff_by_section_and_key_hides_secrets() {
        let old = format!(
            "{BASE}[snmp]\nenabled = true\ncommunity = \"aaa\"\nallow_from = [\"192.168.1.5\"]\n[[dhcp.hosts]]\nmac = \"02:00:00:00:00:01\"\naddress = \"192.168.1.20\"\n"
        );
        let new = old
            .replace("\"aaa\"", "\"bbb\"")
            .replace("192.168.1.199", "192.168.1.150")
            .replace("192.168.1.20\"", "192.168.1.21\"")
            + "[timeouts]\nudp = 120\n";
        let changes = diff(&old, &new).unwrap();
        let ids: Vec<String> = changes
            .iter()
            .map(|c| format!("{}/{}/{}", c.section, c.key, c.change))
            .collect();
        assert_eq!(
            ids,
            [
                "dhcp/range_end/changed",
                "dhcp.hosts[0]/address/changed",
                "snmp/community/changed",
                "timeouts/udp/added",
            ]
        );
        let community = &changes[2];
        assert!(community.secret && community.old.is_none() && community.new.is_none());
        let text = serde_json::to_string(&changes).unwrap();
        assert!(!text.contains("aaa") && !text.contains("bbb"), "{text}");
        assert_eq!(changes[0].new, Some(json!("192.168.1.150")));
        assert!(diff(&old, &old).unwrap().is_empty());
    }

    #[test]
    fn impact_picks_smallest_scope() {
        // [dhcp]・[dns] の上流だけ：dnsmasq だけ
        let p = planned(
            &BASE
                .replace("192.168.1.199", "192.168.1.150")
                .replace("::53", "::54"),
        );
        assert_eq!(p.impact.restart, ["mapex-dnsmasq"]);
        assert!(!p.impact.link_down && !p.impact.nat_reset && !p.impact.lan_address_change);
        // [timeouts]：mapex-run（リンクが落ち、NAT 表が消える）
        let p = planned(&format!("{BASE}[timeouts]\nudp = 120\n"));
        assert_eq!(p.impact.restart, ["mapex-run"]);
        assert!(p.impact.link_down && p.impact.nat_reset && !p.impact.lan_address_change);
        // run と dnsmasq の両方
        let p = planned(&format!(
            "{}[timeouts]\nudp = 120\n",
            BASE.replace("::53", "::54")
        ));
        assert_eq!(p.impact.restart, ["mapex-dnsmasq", "mapex-run"]);
        // [lan] address：mapex-net 以下すべて。固定のプレフィックスなので dhcpcd は入らない
        let p = planned(
            &BASE
                .replace("192.168.1.1/24", "192.168.1.2/24")
                .replace("[dhcp]", "[dhcp]\nrouter = \"192.168.1.2\""),
        );
        assert_eq!(
            p.impact.restart,
            ["mapex-net", "mapex-run", "mapex-dnsmasq", "mapex-console"]
        );
        assert!(p.impact.link_down && p.impact.nat_reset && p.impact.lan_address_change);
        // データパスの切り替え：net 以下。fallback では mapex-run を起動しない。XDP を外すのでリンクは落ちる
        let p = planned(&BASE.replace("mode = \"xdp\"", "mode = \"fallback\""));
        assert_eq!(
            p.impact.restart,
            ["mapex-net", "mapex-dnsmasq", "mapex-console"]
        );
        assert!(p.impact.link_down && p.impact.nat_reset);
        // [console]・[notify]
        let p = planned(&format!("{BASE}[console]\nenabled = true\n"));
        assert_eq!(p.impact.restart, ["mapex-console"]);
        assert!(!p.impact.link_down && !p.impact.nat_reset);
        let p = planned(&format!("{BASE}[notify.syslog]\nenabled = true\n"));
        assert!(p.impact.restart.is_empty() && p.changes.len() == 1);
        // [ntp]・[syslog]：断片の置き直しだけ（mapex-net は止めない）
        let p = planned(&format!("{BASE}[ntp]\nenabled = true\n"));
        assert_eq!(p.impact.restart, ["chrony"]);
        assert!(!p.impact.link_down && !p.impact.nat_reset);
        let p = planned(&format!(
            "{BASE}[syslog]\nenabled = true\nserver = \"192.168.1.5\"\n"
        ));
        assert_eq!(p.impact.restart, ["rsyslog"]);
        // [dns] use_for_router：systemd-resolved の断片と dnsmasq
        let p = planned(&BASE.replace("[dns]\n", "[dns]\nuse_for_router = true\n"));
        assert_eq!(p.impact.restart, ["systemd-resolved", "mapex-dnsmasq"]);
        assert!(!p.impact.link_down && !p.impact.nat_reset);
        // [[port_forwards]] だけ：mapex-run に読み直させる（起動し直さない。リンク断も NAT 表の消去も無い）
        const PF: &str = "[[port_forwards]]\nproto = \"tcp\"\nexternal_port = 6770\ninternal_ip = \"192.168.1.10\"\ninternal_port = 8080\n";
        let p = planned(&format!("{BASE}{PF}"));
        assert!(p.impact.restart.is_empty());
        assert_eq!(p.impact.reload, ["mapex-run"]);
        assert_eq!(p.impact.scopes, [Scope::Reload]);
        assert!(!p.impact.link_down && !p.impact.nat_reset && !p.impact.lan_address_change);
        let text = serde_json::to_string(&p.impact).unwrap();
        assert!(text.contains("\"reload\":[\"mapex-run\"]"), "{text}");
        // dnsmasq の変更と一緒：両方
        let p = planned(&format!("{}{PF}", BASE.replace("::53", "::54")));
        assert_eq!(p.impact.restart, ["mapex-dnsmasq"]);
        assert_eq!(p.impact.reload, ["mapex-run"]);
        // mapex-run を起動し直す変更と一緒：読み直しは要らない
        let p = planned(&format!("{BASE}{PF}[timeouts]\nudp = 120\n"));
        assert_eq!(p.impact.restart, ["mapex-run"]);
        assert!(p.impact.reload.is_empty());
        // 通常経路だけで転送する設定では、読み直す相手がいない
        let fb = BASE.replace("mode = \"xdp\"", "mode = \"fallback\"");
        let new = validate(&format!("{fb}{PF}"), false).settings.unwrap();
        let old = validate(&fb, false).settings.unwrap();
        let changes = diff(&fb, &format!("{fb}{PF}")).unwrap();
        let i = impact(&changes, Some(&old), &new);
        assert!(i.restart.is_empty() && i.reload.is_empty());
        // 差分が無い
        let p = planned(BASE);
        assert!(p.changes.is_empty() && p.impact.restart.is_empty() && p.impact.reload.is_empty());
    }

    #[test]
    fn locked_keys_are_reported() {
        let with = |extra: &str| format!("{BASE}\n{extra}");
        let changes = diff(
            &with("[services]\nchrony_restart = [\"true\"]\n[syslog]\nenabled = true\nserver = \"192.0.2.1\"\n"),
            &with("[services]\nlease_file = \"/tmp/x\"\n[syslog]\nenabled = true\nserver = \"192.0.2.2\"\nrestart = [\"/bin/sh\"]\n[map2]\nprefix_state = \"/x\"\n"),
        )
        .unwrap();
        let locked: Vec<String> = locked_changes(&changes)
            .iter()
            .map(|i| format!("{}.{}", i.section, i.key))
            .collect();
        // [services] は節の全体（追加・削除とも）、[syslog] は restart だけ（server は対象外）
        assert_eq!(
            locked,
            [
                "services.chrony_restart",
                "services.lease_file",
                "syslog.restart"
            ]
        );
        assert!(locked_changes(&diff(&with(""), &with("[notify]\nx = 1\n")).unwrap()).is_empty());
    }
}
