//! 設定ファイル（mapex.toml）の、画面から編集できる範囲の読み書き。
//!
//! - 画面へ渡す形（`view`）：編集できる節とキーだけ。秘密の値は「設定済みかどうか」だけを返す
//! - 画面からの変更（`merge`）：編集できる節とキーだけを、設定ファイルの本文に反映する。
//!   コメントと、編集の対象でない節（`[map]`・`[roles]`・`[backup]`・`[console]` など）はそのまま残す。
//!   表の配列（`[[segments]]`・`[[routes]]`・`[[forward_rules]]`）は、一覧の全体を置き換える（並びも値のうち）
//! - 復元（`restore`）：アップロードした本文を保留にする前の処理（伏せた秘密の値を現在の値に戻す、
//!   `[console]` は現在の設定のままにする）
//!
//! 値の形の検査（名前に使える文字、アドレスとして読めること、決まった値）は、ここでも行う。
//! 値の意味の検査（範囲の整合、重なりなど）は `mapex config validate` が行う。

use serde::Serialize;
use serde_json::{Map, Value, json};
use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table};

use super::conf::{MASK, is_secret_key};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FieldError {
    /// 「節.キー」。本文の全体にかかるエラーは None
    pub path: Option<String>,
    pub message: String,
}

fn field_error(path: &str, message: impl Into<String>) -> FieldError {
    FieldError {
        path: Some(path.to_string()),
        message: message.into(),
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Bool,
    Int,
    Str,
    /// 決まった値のどれか
    Choice(&'static [&'static str]),
    StrList,
    /// 名前（ドメインなど）の一覧。英数字と - . _ だけ（`lansvc` の `check_token` と同じ）
    TokenList,
    /// `[[dhcp.hosts]]`（mac・address・name）
    Hosts,
    /// 書き込みだけ（値は画面へ返さない）
    Secret,
}

/// 画面から編集できる節とキー。
const EDITABLE: &[(&str, &[(&str, Kind)])] = &[
    ("lan", &[("address", Kind::Str)]),
    (
        "dhcp",
        &[
            ("enabled", Kind::Bool),
            ("range_start", Kind::Str),
            ("range_end", Kind::Str),
            ("lease_secs", Kind::Int),
            ("router", Kind::Str),
            ("dns_servers", Kind::StrList),
            ("domain", Kind::Str),
            ("hosts", Kind::Hosts),
        ],
    ),
    (
        "dns",
        &[
            ("enabled", Kind::Bool),
            ("upstream", Kind::StrList),
            ("use_for_router", Kind::Bool),
            ("rebind_ok", Kind::TokenList),
        ],
    ),
    (
        "lan_ipv6",
        &[
            ("enabled", Kind::Bool),
            ("subnet_id", Kind::Int),
            ("ra", Kind::Bool),
        ],
    ),
    (
        "ntp",
        &[
            ("enabled", Kind::Bool),
            ("servers", Kind::StrList),
            ("serve_lan", Kind::Bool),
            ("serve_unsynced", Kind::Bool),
        ],
    ),
    ("datapath", &[("mode", Kind::Choice(&["xdp", "fallback"]))]),
    (
        "timeouts",
        &[
            ("udp", Kind::Int),
            ("icmp", Kind::Int),
            ("tcp_established", Kind::Int),
            ("tcp_transitory", Kind::Int),
            ("tcp_closed", Kind::Int),
        ],
    ),
    (
        "syslog",
        &[
            ("enabled", Kind::Bool),
            ("server", Kind::Str),
            ("port", Kind::Int),
            (
                "min_level",
                Kind::Choice(&[
                    "emerg", "alert", "crit", "err", "warning", "notice", "info", "debug",
                ]),
            ),
        ],
    ),
    (
        "snmp",
        &[
            ("enabled", Kind::Bool),
            ("community", Kind::Secret),
            ("allow_from", Kind::StrList),
            ("listen", Kind::StrList),
        ],
    ),
];

/// 表の配列の、列の種類。
#[derive(Clone, Copy)]
enum Col {
    /// 名前（英数字と - _、32 文字まで）
    Name,
    /// IF（IF 名、または `[interfaces]` の論理名）
    Iface,
    /// IPv4 アドレス
    Ip,
    /// IPv4 アドレスとプレフィックス長（必須）
    IpPrefix,
    /// IPv4 アドレス、またはネットワーク
    IpOrNet,
    Bool,
    Choice(&'static [&'static str]),
    /// 表示用の名前（64 文字まで。制御文字は不可）
    Label,
    /// ポート番号（1 個）
    Port,
    /// 決まった値の一覧
    Choices(&'static [&'static str]),
    /// ポート番号の一覧
    Ports,
}

struct ListSpec {
    section: &'static str,
    max: usize,
    /// （キー、種類、必須か）
    cols: &'static [(&'static str, Col, bool)],
}

/// 画面から編集できる、表の配列。
const LISTS: &[ListSpec] = &[
    ListSpec {
        section: "segments",
        max: 16,
        cols: &[
            ("name", Col::Name, true),
            ("iface", Col::Iface, true),
            ("address", Col::IpPrefix, true),
            ("internet", Col::Bool, false),
            ("xdp", Col::Bool, false),
            ("input", Col::Choice(&["restricted", "open"]), false),
            ("services", Col::Choices(&["dns", "ntp"]), false),
        ],
    },
    ListSpec {
        section: "routes",
        max: 64,
        cols: &[("to", Col::IpOrNet, true), ("via", Col::Ip, true)],
    },
    ListSpec {
        section: "forward_rules",
        max: 128,
        cols: &[
            ("from", Col::Name, true),
            ("to", Col::Name, true),
            ("src", Col::IpOrNet, false),
            ("dst", Col::IpOrNet, false),
            ("proto", Col::Choice(&["tcp", "udp", "icmp"]), false),
            ("dport", Col::Ports, false),
            ("action", Col::Choice(&["accept", "drop"]), false),
        ],
    },
    ListSpec {
        section: PORT_FORWARDS,
        max: 32,
        cols: &[
            ("name", Col::Label, false),
            ("proto", Col::Choice(&["tcp", "udp"]), true),
            ("external_port", Col::Port, true),
            ("internal_ip", Col::Ip, true),
            ("internal_port", Col::Port, true),
            ("enabled", Col::Bool, false),
        ],
    },
];

/// ポート開放の節。本体が対応している版でだけ、編集できる範囲に入れる（`view` の `port_forwards`）。
pub const PORT_FORWARDS: &str = "port_forwards";

const MAX_STRING: usize = 255;
const MAX_LIST: usize = 64;
const MAX_HOSTS: usize = 512;

fn toml_to_json(value: &toml::Value) -> Value {
    match value {
        toml::Value::String(s) => json!(s),
        toml::Value::Integer(i) => json!(i),
        toml::Value::Float(f) => json!(f),
        toml::Value::Boolean(b) => json!(b),
        toml::Value::Datetime(d) => json!(d.to_string()),
        toml::Value::Array(a) => Value::Array(a.iter().map(toml_to_json).collect()),
        toml::Value::Table(t) => Value::Object(
            t.iter()
                .map(|(k, v)| (k.clone(), toml_to_json(v)))
                .collect(),
        ),
    }
}

/// 編集できる範囲を、画面へ渡す形にする。書かれていないキーは null。
pub fn view(doc: &toml::Table, port_forwards: bool) -> Value {
    let mut out = Map::new();
    for (section, keys) in EDITABLE {
        let table = doc.get(*section).and_then(|v| v.as_table());
        let mut s = Map::new();
        for (key, kind) in *keys {
            let value = table.and_then(|t| t.get(*key));
            match kind {
                Kind::Secret => {
                    s.insert(format!("{key}_set"), json!(value.is_some()));
                }
                _ => {
                    s.insert(
                        key.to_string(),
                        value.map(toml_to_json).unwrap_or(Value::Null),
                    );
                }
            }
        }
        out.insert(section.to_string(), Value::Object(s));
    }
    for spec in LISTS {
        if spec.section == PORT_FORWARDS && !port_forwards {
            continue;
        }
        let rows: Vec<Value> = doc
            .get(spec.section)
            .and_then(|v| v.as_array())
            .map(|rows| {
                rows.iter()
                    .map(|row| {
                        let mut r = Map::new();
                        for (key, _, _) in spec.cols {
                            r.insert(
                                key.to_string(),
                                row.get(*key).map(toml_to_json).unwrap_or(Value::Null),
                            );
                        }
                        Value::Object(r)
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.insert(spec.section.to_string(), Value::Array(rows));
    }
    Value::Object(out)
}

fn is_ipv4(s: &str) -> bool {
    s.parse::<std::net::Ipv4Addr>().is_ok()
}

fn is_ipv4_prefix(s: &str) -> bool {
    s.split_once('/').is_some_and(|(a, len)| {
        is_ipv4(a)
            && !len.is_empty()
            && len.len() <= 2
            && len.chars().all(|c| c.is_ascii_digit())
            && len.parse::<u8>().is_ok_and(|l| l <= 32)
    })
}

/// 表の配列の 1 つの値を、TOML の値にする。None は「キーを書かない」。
fn col_item(path: &str, col: Col, value: &Value) -> Result<Option<Item>, FieldError> {
    if value.is_null() || value.as_str() == Some("") {
        return Ok(None);
    }
    let text = |check: fn(&str) -> bool, message: &str| match value.as_str() {
        Some(s) if s.len() <= MAX_STRING && check(s) => Ok(Some(toml_edit::value(s))),
        _ => Err(field_error(path, message)),
    };
    match col {
        Col::Name => text(
            |s| {
                s.len() <= 32
                    && s.chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            },
            "英数字と - _ だけ、32 文字までで指定します",
        ),
        Col::Iface => text(
            |s| {
                s.len() <= 32
                    && s.chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
            },
            "IF の名前として使えない文字が含まれています",
        ),
        Col::Ip => text(is_ipv4, "IPv4 アドレスで指定します（例：198.51.100.2）"),
        Col::IpPrefix => text(
            is_ipv4_prefix,
            "IPv4 アドレスとプレフィックス長で指定します（例：198.51.100.1/30）",
        ),
        Col::IpOrNet => text(
            |s| is_ipv4(s) || is_ipv4_prefix(s),
            "IPv4 アドレスかネットワークで指定します（例：198.51.100.0/25）",
        ),
        Col::Bool => to_item(path, Kind::Bool, value),
        Col::Choice(choices) => to_item(path, Kind::Choice(choices), value),
        Col::Label => text(
            |s| s.chars().count() <= 64 && !s.chars().any(char::is_control),
            "64 文字までで指定します（改行などは使えません）",
        ),
        Col::Port => match value.as_i64() {
            Some(port) if (1..=65535).contains(&port) => Ok(Some(toml_edit::value(port))),
            _ => Err(field_error(
                path,
                "ポート番号は 1〜65535 の整数で指定します",
            )),
        },
        Col::Choices(choices) => {
            let Some(items) = value.as_array() else {
                return Err(field_error(path, "一覧で指定します"));
            };
            if items.is_empty() {
                return Ok(None);
            }
            let mut array = Array::new();
            for item in items {
                match item.as_str() {
                    Some(s)
                        if choices.contains(&s) && !array.iter().any(|v| v.as_str() == Some(s)) =>
                    {
                        array.push(s)
                    }
                    _ => {
                        return Err(field_error(
                            path,
                            format!("{} から選びます（重複なし）", choices.join("・")),
                        ));
                    }
                }
            }
            Ok(Some(toml_edit::value(array)))
        }
        Col::Ports => {
            let Some(items) = value.as_array() else {
                return Err(field_error(path, "ポート番号の一覧で指定します"));
            };
            if items.len() > MAX_LIST {
                return Err(field_error(path, "項目が多すぎます"));
            }
            if items.is_empty() {
                return Ok(None);
            }
            let mut array = Array::new();
            for item in items {
                match item.as_i64() {
                    Some(port) if (1..=65535).contains(&port) => array.push(port),
                    _ => {
                        return Err(field_error(
                            path,
                            "ポート番号は 1〜65535 の整数で指定します",
                        ));
                    }
                }
            }
            Ok(Some(toml_edit::value(array)))
        }
    }
}

/// 表の配列の全体を、TOML の形にする。エラーは `errors` に足す。
fn list_item(
    spec: &ListSpec,
    value: &Value,
    errors: &mut Vec<FieldError>,
) -> Option<ArrayOfTables> {
    let section = spec.section;
    let Some(rows) = value.as_array() else {
        errors.push(field_error(section, "一覧で指定します"));
        return None;
    };
    if rows.len() > spec.max {
        errors.push(field_error(section, "項目が多すぎます"));
        return None;
    }
    let before = errors.len();
    let mut out = ArrayOfTables::new();
    for (i, row) in rows.iter().enumerate() {
        let at = format!("{section}[{i}]");
        let Some(obj) = row.as_object() else {
            errors.push(field_error(&at, "形式が違います"));
            continue;
        };
        if let Some(extra) = obj
            .keys()
            .find(|k| !spec.cols.iter().any(|(c, _, _)| c == k))
        {
            errors.push(field_error(
                &format!("{at}.{extra}"),
                "編集できない項目です",
            ));
        }
        let mut t = Table::new();
        for (key, col, required) in spec.cols {
            let path = format!("{at}.{key}");
            match col_item(&path, *col, obj.get(*key).unwrap_or(&Value::Null)) {
                Ok(Some(item)) => {
                    t.insert(key, item);
                }
                Ok(None) if *required => errors.push(field_error(&path, "入力が必要です")),
                Ok(None) => {}
                Err(e) => errors.push(e),
            }
        }
        out.push(t);
    }
    (errors.len() == before).then_some(out)
}

/// dnsmasq の設定の 1 行に入れてよい値か（`lansvc` の `check_token` と同じ：英数字と - . _）。
fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.' || c == '_')
}

fn check_string(path: &str, s: &str) -> Result<(), FieldError> {
    if s.len() > MAX_STRING {
        return Err(field_error(path, "長すぎます"));
    }
    if s.chars().any(|c| c.is_control()) {
        return Err(field_error(path, "使えない文字が含まれています"));
    }
    Ok(())
}

/// JSON の値を、TOML の値にする。None は「キーを消す」。
fn to_item(path: &str, kind: Kind, value: &Value) -> Result<Option<Item>, FieldError> {
    if value.is_null() {
        return Ok(None);
    }
    match kind {
        Kind::Bool => match value.as_bool() {
            Some(b) => Ok(Some(toml_edit::value(b))),
            None => Err(field_error(path, "true か false で指定します")),
        },
        Kind::Int => match value.as_i64() {
            Some(i) if (0..=u32::MAX as i64).contains(&i) => Ok(Some(toml_edit::value(i))),
            _ => Err(field_error(path, "0 以上の整数で指定します")),
        },
        Kind::Str | Kind::Secret => match value.as_str() {
            Some("") => Ok(None),
            Some(s) => {
                check_string(path, s)?;
                Ok(Some(toml_edit::value(s)))
            }
            None => Err(field_error(path, "文字列で指定します")),
        },
        Kind::Choice(choices) => match value.as_str() {
            Some(s) if choices.contains(&s) => Ok(Some(toml_edit::value(s))),
            _ => Err(field_error(
                path,
                format!("{} のどれかを指定します", choices.join("・")),
            )),
        },
        Kind::StrList | Kind::TokenList => {
            let Some(items) = value.as_array() else {
                return Err(field_error(path, "一覧で指定します"));
            };
            if items.len() > MAX_LIST {
                return Err(field_error(path, "項目が多すぎます"));
            }
            if items.is_empty() {
                return Ok(None);
            }
            let mut array = Array::new();
            for item in items {
                let Some(s) = item.as_str().filter(|s| !s.is_empty()) else {
                    return Err(field_error(path, "空でない文字列の一覧で指定します"));
                };
                check_string(path, s)?;
                if matches!(kind, Kind::TokenList) && !is_token(s) {
                    return Err(field_error(
                        path,
                        "使えない文字が含まれています（英数字と - . _ だけ）",
                    ));
                }
                array.push(s);
            }
            Ok(Some(toml_edit::value(array)))
        }
        Kind::Hosts => {
            let Some(items) = value.as_array() else {
                return Err(field_error(path, "一覧で指定します"));
            };
            if items.len() > MAX_HOSTS {
                return Err(field_error(path, "項目が多すぎます"));
            }
            if items.is_empty() {
                return Ok(None);
            }
            let mut hosts = ArrayOfTables::new();
            for (i, item) in items.iter().enumerate() {
                let p = format!("{path}[{i}]");
                let Some(obj) = item.as_object() else {
                    return Err(field_error(&p, "mac・address・name で指定します"));
                };
                let mut t = Table::new();
                for key in ["mac", "address"] {
                    let Some(s) = obj
                        .get(key)
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                    else {
                        return Err(field_error(&format!("{p}.{key}"), "入力が必要です"));
                    };
                    check_string(&format!("{p}.{key}"), s)?;
                    t.insert(key, toml_edit::value(s));
                }
                match obj.get("name") {
                    None | Some(Value::Null) => {}
                    Some(Value::String(s)) if s.is_empty() => {}
                    Some(Value::String(s)) => {
                        check_string(&format!("{p}.name"), s)?;
                        t.insert("name", toml_edit::value(s.as_str()));
                    }
                    Some(_) => return Err(field_error(&format!("{p}.name"), "文字列で指定します")),
                }
                if let Some(extra) = obj
                    .keys()
                    .find(|k| !["mac", "address", "name"].contains(&k.as_str()))
                {
                    return Err(field_error(&format!("{p}.{extra}"), "編集できない項目です"));
                }
                hosts.push(t);
            }
            Ok(Some(Item::ArrayOfTables(hosts)))
        }
    }
}

/// 画面からの変更を、設定ファイルの本文に反映する。
/// `patch` は `{ "節": { "キー": 値 } }`。書かれていない節・キーは変更しない。null は、キーを消す。
pub fn merge(text: &str, patch: &Value) -> Result<String, Vec<FieldError>> {
    let mut doc: DocumentMut = text.parse().map_err(|e| {
        vec![FieldError {
            path: None,
            message: format!("設定ファイルを読めない: {e}"),
        }]
    })?;
    let Some(sections) = patch.as_object() else {
        return Err(vec![FieldError {
            path: None,
            message: "形式が違います".to_string(),
        }]);
    };
    let mut errors = Vec::new();
    for (section, values) in sections {
        if let Some(spec) = LISTS.iter().find(|l| l.section == section) {
            // 表の配列は、一覧の全体を置き換える（空なら、節を消す）
            if let Some(rows) = list_item(spec, values, &mut errors) {
                doc.remove(section);
                if !rows.is_empty() {
                    doc.insert(section, Item::ArrayOfTables(rows));
                }
            }
            continue;
        }
        let Some((_, keys)) = EDITABLE.iter().find(|(s, _)| s == section) else {
            errors.push(field_error(section, "編集できない節です"));
            continue;
        };
        let Some(values) = values.as_object() else {
            errors.push(field_error(section, "形式が違います"));
            continue;
        };
        for (key, value) in values {
            let path = format!("{section}.{key}");
            let Some((_, kind)) = keys.iter().find(|(k, _)| k == key) else {
                errors.push(field_error(&path, "編集できない項目です"));
                continue;
            };
            // 秘密の値は、値を渡したときだけ書き換える（null・空は「変更しない」）
            if matches!(kind, Kind::Secret) && (value.is_null() || value.as_str() == Some("")) {
                continue;
            }
            let item = match to_item(&path, *kind, value) {
                Ok(item) => item,
                Err(e) => {
                    errors.push(e);
                    continue;
                }
            };
            let exists = doc.get(section).is_some();
            match item {
                None => {
                    if let Some(t) = doc.get_mut(section).and_then(|i| i.as_table_like_mut()) {
                        t.remove(key);
                    }
                }
                Some(item) => {
                    if !exists {
                        doc.insert(section, Item::Table(Table::new()));
                    }
                    match doc.get_mut(section).and_then(|i| i.as_table_like_mut()) {
                        Some(t) => {
                            // 値だけを置き換える（キーの前後のコメントは残す）
                            match (t.get_mut(key), &item) {
                                (Some(Item::Value(old)), Item::Value(new)) => {
                                    let decor = old.decor().clone();
                                    let mut new = new.clone();
                                    *new.decor_mut() = decor;
                                    *old = new;
                                }
                                _ => {
                                    t.insert(key, item);
                                }
                            }
                        }
                        None => errors.push(field_error(section, "節の形が違います")),
                    }
                }
            }
        }
    }
    if errors.is_empty() {
        Ok(doc.to_string())
    } else {
        Err(errors)
    }
}

fn restore_secrets(
    item: &mut Item,
    current: Option<&toml::Value>,
    path: &str,
    errors: &mut Vec<FieldError>,
) {
    if let Some(table) = item.as_table_like_mut() {
        for (key, child) in table.iter_mut() {
            let key = key.get().to_string();
            let p = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };
            let cur = current.and_then(|c| c.get(&key));
            if is_secret_key(&key) && child.as_str() == Some(MASK) {
                match cur.and_then(|c| c.as_str()) {
                    Some(value) => *child = toml_edit::value(value),
                    None => errors.push(field_error(
                        &p,
                        "伏せた値（********）のままです。現在の設定に値が無いので、値を書いてください",
                    )),
                }
            } else {
                restore_secrets(child, cur, &p, errors);
            }
        }
    } else if let Some(tables) = item.as_array_of_tables_mut() {
        for (i, table) in tables.iter_mut().enumerate() {
            let cur = current.and_then(|c| c.as_array()).and_then(|a| a.get(i));
            let mut child = Item::Table(std::mem::take(table));
            restore_secrets(&mut child, cur, &format!("{path}[{i}]"), errors);
            if let Item::Table(t) = child {
                *table = t;
            }
        }
    }
}

/// 復元（アップロードした設定ファイル）で、現在の設定の値のままにする節。
/// `[services]`：`mapex net up` が root で実行するコマンド（chrony_restart・resolved_reload）と、書き込み先のパス。
const PINNED_SECTIONS: [&str; 2] = ["console", "services"];
/// 復元で、現在の設定の値のままにするキー（root が実行するコマンドと、読み書きするパス）。
/// 画面からの操作で、これらを変えられないようにする（変更は、ルーターの上で設定ファイルを直接編集する）。
const PINNED_KEYS: [(&str, &str); 5] = [
    ("syslog", "restart"),
    ("syslog", "fragment"),
    ("snmp", "dir"),
    ("map", "prefix_state"),
    ("backup", "state"),
];

fn item_value(item: Option<&Item>) -> Option<toml::Value> {
    let text = match item? {
        Item::None => return None,
        Item::Value(v) => format!("x = {v}"),
        Item::Table(t) => format!("[x]\n{t}"),
        Item::ArrayOfTables(_) => return Some(toml::Value::String("array".into())),
    };
    text.parse::<toml::Table>().ok()?.remove("x")
}

/// アップロードした設定ファイルを、保留に登録できる形にする。
/// - 伏せた値（"********"）は、現在の値に戻す
/// - `[console]`・`[services]` と、コマンド・パスのキー（`PINNED_KEYS`）は、現在の設定の値のままにする
///   （アップロードの値が違っていた場合は、捨てたことを警告に入れる）
pub fn restore(uploaded: &str, current: &str) -> Result<(String, Vec<String>), Vec<FieldError>> {
    let whole = |message: String| {
        vec![FieldError {
            path: None,
            message,
        }]
    };
    let mut doc: DocumentMut = uploaded
        .parse()
        .map_err(|e| whole(format!("TOML として読めません: {e}")))?;
    let current_doc: DocumentMut = current
        .parse()
        .map_err(|e| whole(format!("現在の設定ファイルを読めない: {e}")))?;
    let current_table: toml::Table = current
        .parse()
        .map_err(|e| whole(format!("現在の設定ファイルを読めない: {e}")))?;
    let mut errors = Vec::new();
    let mut root = Item::Table(std::mem::take(doc.as_table_mut()));
    restore_secrets(
        &mut root,
        Some(&toml::Value::Table(current_table)),
        "",
        &mut errors,
    );
    if let Item::Table(t) = root {
        *doc.as_table_mut() = t;
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    let mut warnings = Vec::new();
    for section in PINNED_SECTIONS {
        let (new, old) = (doc.get(section), current_doc.get(section));
        if item_value(new) != item_value(old) && section != "console" {
            warnings.push(format!(
                "[{section}] は、画面からは変更できません。現在の設定のままにしました"
            ));
        }
        doc.remove(section);
        if let Some(old) = old {
            doc.insert(section, old.clone());
        }
    }
    for (section, key) in PINNED_KEYS {
        let old = current_doc.get(section).and_then(|s| s.get(key));
        let new = doc.get(section).and_then(|s| s.get(key));
        if item_value(new) == item_value(old) {
            continue;
        }
        warnings.push(format!(
            "[{section}] {key} は、画面からは変更できません。現在の設定のままにしました"
        ));
        match old {
            Some(old) => {
                // 節が無ければ作る（現在の設定にあるキーを、そのまま残す）
                if doc.get(section).is_none() {
                    doc.insert(section, Item::Table(toml_edit::Table::new()));
                }
                if let Some(table) = doc.get_mut(section).and_then(Item::as_table_like_mut) {
                    table.insert(key, old.clone());
                }
            }
            None => {
                if let Some(table) = doc.get_mut(section).and_then(Item::as_table_like_mut) {
                    table.remove(key);
                }
            }
        }
    }
    Ok((doc.to_string(), warnings))
}

/// 2 つの本文が、TOML として同じ内容か（コメントと並びの違いは無視する）。
pub fn same_content(a: &str, b: &str) -> bool {
    match (a.parse::<toml::Table>(), b.parse::<toml::Table>()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"# 先頭のコメント
[map]
rule_ipv6 = "2001:db8::/40"

[lan]
address = "192.168.1.1/24"   # LAN のアドレス

[dhcp]
enabled = true
range_start = "192.168.1.100"
lease_secs = 43200

[[dhcp.hosts]]
mac = "00:00:5e:00:53:11"
address = "192.168.1.10"
name = "host-1"

[snmp]
enabled = true
community = "real-value"
allow_from = ["192.0.2.1"]

[console]
enabled = true
"#;

    fn table(text: &str) -> toml::Table {
        text.parse().unwrap()
    }

    #[test]
    fn view_hides_secrets_and_uneditable_sections() {
        let v = view(&table(BASE), false);
        assert_eq!(v["lan"]["address"], "192.168.1.1/24");
        assert_eq!(v["dhcp"]["hosts"][0]["name"], "host-1");
        assert_eq!(v["dhcp"]["range_end"], Value::Null);
        assert_eq!(v["snmp"]["community_set"], true);
        assert!(v["snmp"].get("community").is_none());
        assert!(v.get("map").is_none() && v.get("console").is_none());
        assert!(!v.to_string().contains("real-value"));
    }

    #[test]
    fn merge_changes_only_given_keys_and_keeps_comments() {
        let patch = json!({
            "lan": { "address": "192.168.2.1/24" },
            "dhcp": { "lease_secs": 3600, "range_start": null, "domain": "home.example",
                      "hosts": [{ "mac": "00:00:5e:00:53:12", "address": "192.168.2.11", "name": "" }] },
            "dns": { "enabled": true, "upstream": ["2001:db8::53"] },
            "snmp": { "community": "", "allow_from": [] },
        });
        let text = merge(BASE, &patch).unwrap();
        assert!(text.contains("# 先頭のコメント") && text.contains("# LAN のアドレス"));
        let t = table(&text);
        assert_eq!(t["lan"]["address"].as_str(), Some("192.168.2.1/24"));
        assert_eq!(t["dhcp"]["lease_secs"].as_integer(), Some(3600));
        assert!(t["dhcp"].get("range_start").is_none());
        assert_eq!(t["dhcp"]["enabled"].as_bool(), Some(true));
        assert_eq!(t["dhcp"]["hosts"].as_array().unwrap().len(), 1);
        assert!(t["dhcp"]["hosts"][0].get("name").is_none());
        assert_eq!(t["dns"]["upstream"][0].as_str(), Some("2001:db8::53"));
        // 秘密の値は、空なら変更しない。空の一覧はキーを消す
        assert_eq!(t["snmp"]["community"].as_str(), Some("real-value"));
        assert!(t["snmp"].get("allow_from").is_none());
        // 編集の対象でない節は、そのまま
        assert_eq!(t["map"], table(BASE)["map"]);
        assert_eq!(t["console"], table(BASE)["console"]);

        let text = merge(
            BASE,
            &json!({ "snmp": { "community": "new-value" }, "dhcp": { "hosts": [] } }),
        )
        .unwrap();
        let t = table(&text);
        assert_eq!(t["snmp"]["community"].as_str(), Some("new-value"));
        assert!(t["dhcp"].get("hosts").is_none());
    }

    #[test]
    fn lists_are_replaced_whole_and_checked() {
        let patch = json!({
            "segments": [
                { "name": "srv", "iface": "enp4s0f0", "address": "198.51.100.1/30", "internet": true,
                  "xdp": null, "input": "restricted", "services": ["dns"] },
            ],
            "routes": [{ "to": "198.51.100.128/25", "via": "198.51.100.2" }],
            "forward_rules": [
                { "from": "lan", "to": "srv", "proto": "tcp", "dport": [22, 443], "action": "accept" },
                { "from": "srv", "to": "lan", "src": "198.51.100.2", "dst": null, "proto": null, "dport": [], "action": "drop" },
            ],
        });
        let text = merge(BASE, &patch).unwrap();
        assert!(text.contains("# 先頭のコメント"));
        let t = table(&text);
        assert_eq!(t["segments"][0]["name"].as_str(), Some("srv"));
        assert!(t["segments"][0].get("xdp").is_none());
        assert_eq!(t["segments"][0]["services"][0].as_str(), Some("dns"));
        assert_eq!(t["routes"][0]["via"].as_str(), Some("198.51.100.2"));
        // 並びは、渡した順
        assert_eq!(t["forward_rules"][0]["dport"][1].as_integer(), Some(443));
        assert_eq!(t["forward_rules"][1]["action"].as_str(), Some("drop"));
        assert!(t["forward_rules"][1].get("dport").is_none());
        // 画面へ渡す形：書かれていない列は null
        let v = view(&t, true);
        assert_eq!(v["segments"][0]["iface"], json!("enp4s0f0"));
        assert_eq!(v["segments"][0]["xdp"], Value::Null);
        assert_eq!(v["forward_rules"].as_array().map(Vec::len), Some(2));
        // 並べ替えと、空の一覧（節を消す）
        let text = merge(
            &text,
            &json!({ "routes": [], "forward_rules": [
                { "from": "srv", "to": "lan", "action": "drop" },
                { "from": "lan", "to": "srv" },
            ] }),
        )
        .unwrap();
        let t = table(&text);
        assert!(t.get("routes").is_none());
        assert_eq!(t["forward_rules"][0]["from"].as_str(), Some("srv"));
        assert_eq!(view(&t, true)["routes"], json!([]));

        let errors = merge(
            BASE,
            &json!({
                "segments": [{ "name": "a b", "iface": "x;y", "address": "198.51.100.1", "input": "any", "services": ["dhcp"], "mtu": 1 }],
                "routes": [{ "to": "example", "via": "" }],
                "forward_rules": [{ "from": "lan", "to": "srv", "dport": [0], "src": "2001:db8::1" }],
            }),
        )
        .unwrap_err();
        let paths: Vec<_> = errors.iter().filter_map(|e| e.path.as_deref()).collect();
        for p in [
            "segments[0].name",
            "segments[0].iface",
            "segments[0].address",
            "segments[0].input",
            "segments[0].services",
            "segments[0].mtu",
            "routes[0].to",
            "routes[0].via",
            "forward_rules[0].dport",
            "forward_rules[0].src",
        ] {
            assert!(paths.contains(&p), "{p}: {paths:?}");
        }
    }

    #[test]
    fn merge_rejects_uneditable_and_wrong_types() {
        let errors = merge(
            BASE,
            &json!({
                "map": { "rule_ipv6": "2001:db8::/32" },
                "console": { "enabled": false },
                "lan": { "address": 1, "extra": "x" },
                "datapath": { "mode": "fast" },
                "timeouts": { "udp": -1 },
                "dhcp": { "hosts": [{ "mac": "00:00:5e:00:53:12" }] },
                "dns": { "upstream": ["a\nb"], "rebind_ok": ["nas.example", "a b.example"] },
            }),
        )
        .unwrap_err();
        let paths: Vec<_> = errors.iter().filter_map(|e| e.path.as_deref()).collect();
        for p in [
            "map",
            "console",
            "lan.address",
            "lan.extra",
            "datapath.mode",
            "timeouts.udp",
            "dhcp.hosts[0].address",
            "dns.upstream",
            "dns.rebind_ok",
        ] {
            assert!(paths.contains(&p), "{p}: {paths:?}");
        }
    }

    #[test]
    fn rebind_ok_takes_domain_names_only() {
        let text = merge(
            BASE,
            &json!({ "dns": { "rebind_ok": ["nas.example", "corp_1.example-net"] } }),
        )
        .unwrap();
        let t: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(t["dns"]["rebind_ok"][0].as_str(), Some("nas.example"));
        assert_eq!(
            t["dns"]["rebind_ok"][1].as_str(),
            Some("corp_1.example-net")
        );
        assert_eq!(
            view(&t, false)["dns"]["rebind_ok"],
            json!(["nas.example", "corp_1.example-net"])
        );
        // 空の一覧は、キーを消す
        let cleared = merge(&text, &json!({ "dns": { "rebind_ok": [] } })).unwrap();
        let t: toml::Table = toml::from_str(&cleared).unwrap();
        assert!(t["dns"].get("rebind_ok").is_none());
        // dnsmasq の設定の 1 行に別の指定を足せる文字は、受け付けない
        for bad in ["a/b", "a b", "a,b", "a#b", "例.example", "/x/"] {
            let errors = merge(BASE, &json!({ "dns": { "rebind_ok": [bad] } })).unwrap_err();
            assert_eq!(errors[0].path.as_deref(), Some("dns.rebind_ok"), "{bad}");
        }
    }

    #[test]
    fn restore_fills_masked_secrets_and_keeps_console() {
        let uploaded = "[lan]\naddress = \"192.168.9.1/24\"\n[snmp]\nenabled = true\ncommunity = \"********\"\n[console]\nenabled = false\nport = 1\n";
        let t = table(&restore(uploaded, BASE).unwrap().0);
        assert_eq!(t["snmp"]["community"].as_str(), Some("real-value"));
        assert_eq!(t["lan"]["address"].as_str(), Some("192.168.9.1/24"));
        assert_eq!(t["console"], table(BASE)["console"]);
        // 現在の設定に値が無い場合は、エラー
        let errors = restore("[x]\napi_token = \"********\"\n", BASE).unwrap_err();
        assert_eq!(errors[0].path.as_deref(), Some("x.api_token"));
        assert!(restore("[broken", BASE).is_err());
        // [console] が現在の設定に無ければ、復元の本文からも消す
        let t = table(&restore("[console]\nenabled = true\n", "[lan]\n").unwrap().0);
        assert!(t.get("console").is_none());
    }

    #[test]
    fn restore_keeps_commands_and_paths() {
        let current = "[lan]\naddress = \"192.168.1.1/24\"\n[syslog]\nenabled = true\nserver = \"192.0.2.1\"\nrestart = [\"systemctl\", \"restart\", \"rsyslog\"]\n[services]\nlease_file = \"/run/a\"\n";
        let uploaded = "[lan]\naddress = \"192.168.2.1/24\"\n[map]\nprefix_state = \"/tmp/x\"\n[syslog]\nenabled = false\nserver = \"192.0.2.9\"\nrestart = [\"/bin/sh\", \"-c\", \"id\"]\nfragment = \"/etc/cron.d/x\"\n[snmp]\ndir = \"/tmp/y\"\n[backup]\nstate = \"/tmp/z\"\n[services]\nchrony_restart = [\"/bin/sh\"]\n";
        let (text, warnings) = restore(uploaded, current).unwrap();
        let t = table(&text);
        // 画面から変えられる値は、アップロードの値になる
        assert_eq!(t["lan"]["address"].as_str(), Some("192.168.2.1/24"));
        assert_eq!(t["syslog"]["enabled"].as_bool(), Some(false));
        assert_eq!(t["syslog"]["server"].as_str(), Some("192.0.2.9"));
        // コマンドとパスは、現在の値のまま（現在の設定に無いキーは、消える）
        assert_eq!(t["syslog"]["restart"], table(current)["syslog"]["restart"]);
        assert!(t["syslog"].get("fragment").is_none());
        assert!(t["map"].get("prefix_state").is_none());
        assert!(t["snmp"].get("dir").is_none());
        assert!(t["backup"].get("state").is_none());
        assert_eq!(t["services"], table(current)["services"]);
        assert_eq!(warnings.len(), 6, "{warnings:?}");
        // 現在の設定にあるキーは、アップロードに節が無くても残す
        let (text, warnings) = restore("[lan]\n", current).unwrap();
        let t = table(&text);
        assert_eq!(t["syslog"]["restart"], table(current)["syslog"]["restart"]);
        assert_eq!(t["services"], table(current)["services"]);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        // 同じ値なら、警告は出ない
        assert!(restore(current, current).unwrap().1.is_empty());
    }

    #[test]
    fn same_content_ignores_comments() {
        assert!(!same_content("a = 1\n", "a = 2\n"));
        assert!(same_content("a = 1 # x\n", "a=1\n"));
    }

    #[test]
    fn port_forwards_only_when_supported() {
        let patch = json!({ "port_forwards": [
            { "name": "web サーバー", "proto": "tcp", "external_port": 6768, "internal_ip": "192.168.1.10", "internal_port": 443, "enabled": null },
            { "name": null, "proto": "udp", "external_port": 6769, "internal_ip": "192.168.1.11", "internal_port": 5000, "enabled": false },
        ] });
        let text = merge(BASE, &patch).unwrap();
        let t: toml::Table = text.parse().unwrap();
        assert!(view(&t, false).get("port_forwards").is_none());
        let rows = view(&t, true)["port_forwards"].clone();
        assert_eq!(rows[0]["external_port"], json!(6768));
        assert_eq!(rows[0]["enabled"], Value::Null);
        assert_eq!(rows[1]["name"], Value::Null);
        assert_eq!(rows[1]["enabled"], json!(false));

        let bad = json!({ "port_forwards": [
            { "proto": "icmp", "external_port": 0, "internal_ip": "example", "internal_port": 70000 },
        ] });
        let mut paths: Vec<_> = merge(BASE, &bad)
            .unwrap_err()
            .into_iter()
            .filter_map(|e| e.path)
            .collect();
        paths.sort();
        assert_eq!(
            paths,
            [
                "port_forwards[0].external_port",
                "port_forwards[0].internal_ip",
                "port_forwards[0].internal_port",
                "port_forwards[0].proto",
            ]
        );
    }
}
