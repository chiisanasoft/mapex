//! 設定の変更の API：保留 → 差分の確認 → 適用 → 確定（または、時間切れ・手動で元に戻す）、復元、保守。
//!
//! - 設定の正本（mapex.toml）は、管理画面からは書かない。検査・差分・適用・確定・戻しは `mapex config`（`cfgcli`）が行う
//! - 保留中の設定は、管理画面のディレクトリの `pending.toml`（権限 600。設定ファイルの全文）。保留は 1 つだけ
//! - 版（`version`）：正本と保留の内容から計算した値。変更系のリクエストは、画面が読んだときの版を付ける。
//!   違っていたら（ほかのセッションが保留を変えた、正本が変わった）、409 を返して上書きしない
//! - 適用した設定は `applied.toml` に残す。確定されずに元に戻った場合は、保留に戻す（編集の内容を失わないため）

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, DefaultBodyLimit, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use super::api::{AppState, error, login_error};
use super::auth::write_private;
use super::cfgcli::{
    Maint, TIMEOUT_DEFAULT_NET_SECS, TIMEOUT_DEFAULT_SECS, TIMEOUT_MAX_SECS, TIMEOUT_MIN_SECS,
};
use super::cfgdoc::{self, FieldError};
use super::{App, conf};

/// 復元でアップロードできる設定ファイルの大きさ。
const MAX_RESTORE_BYTES: usize = 256 * 1024;
/// 画面からの状態の取得で、直近に読んだ状態をそのまま返す時間。
const STATUS_MAX_AGE: Duration = Duration::from_millis(900);
/// ログインの前の session の取得で、状態を読み直す間隔。
const HINT_MAX_AGE: Duration = Duration::from_secs(5);

fn pending_path(app: &App) -> PathBuf {
    app.state_dir.join("pending.toml")
}

/// 保留の出どころ（edit・restore・rolled_back）。
fn source_path(app: &App) -> PathBuf {
    app.state_dir.join("pending.source")
}

fn applied_path(app: &App) -> PathBuf {
    app.state_dir.join("applied.toml")
}

/// 保留が、復元・履歴からの復元を出どころにしている印（あれば、適用に現在のパスワードが要る）。
/// 保留を編集しても、元に戻した後も、保留を破棄するまで残る。
fn reauth_path(app: &App) -> PathBuf {
    app.state_dir.join("pending.reauth")
}

fn applied_reauth_path(app: &App) -> PathBuf {
    app.state_dir.join("applied.reauth")
}

fn candidate_path(app: &App) -> PathBuf {
    app.state_dir.join("candidate.toml")
}

fn read_current(app: &App) -> Result<String, String> {
    std::fs::read_to_string(&app.config_path)
        .map_err(|e| format!("{} を読めない: {e}", app.config_path.display()))
}

fn read_pending(app: &App) -> Option<String> {
    std::fs::read_to_string(pending_path(app)).ok()
}

fn version_of(current: &str, pending: Option<&str>) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(current.as_bytes());
    ctx.update(&[0]);
    ctx.update(pending.unwrap_or("").as_bytes());
    ctx.finish().as_ref()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn drop_pending(app: &App) {
    let _ = std::fs::remove_file(pending_path(app));
    let _ = std::fs::remove_file(source_path(app));
    let _ = std::fs::remove_file(reauth_path(app));
}

fn save_pending(app: &App, text: &str, source: &str) -> Result<(), String> {
    write_private(&pending_path(app), text.as_bytes()).map_err(|e| format!("{e:#}"))?;
    write_private(&source_path(app), source.as_bytes()).map_err(|e| format!("{e:#}"))
}

/// CLI の状態（`mapex config status`）を、画面へ渡す形にそろえる。
/// state：idle・pending_confirm（確認待ち）・applying（適用の途中）・interrupted（適用が中断された）・unknown（読めない）。
/// last：result は confirmed・rolled_back・failed、reason は manual・timeout・boot・failed。
fn normalize_status(raw: Result<Value, String>) -> Value {
    let v = match raw {
        Ok(v) => v,
        Err(e) => {
            return json!({ "state": "unknown", "remaining_secs": null, "timeout_secs": null, "last": null, "error": e });
        }
    };
    let state = match v.get("state").and_then(|s| s.as_str()) {
        Some("idle") => "idle",
        Some("pending") => "pending_confirm",
        Some("applying") => "applying",
        // 適用のプロセスが強制終了された状態。確定はできない。「元に戻す」で片付ける
        Some("interrupted") => "interrupted",
        _ => "unknown",
    };
    let pending = v.get("pending").filter(|p| p.is_object());
    let number = |k: &str| pending.and_then(|p| p.get(k)).and_then(|n| n.as_u64());
    let last = v.get("last").filter(|l| l.is_object()).map(|l| {
        let (result, reason) = match l.get("result").and_then(|r| r.as_str()) {
            Some("confirmed") => ("confirmed", None),
            Some("rolled_back") => ("rolled_back", Some("manual")),
            Some("rolled_back_auto") => ("rolled_back", Some("timeout")),
            Some("rolled_back_boot") => ("rolled_back", Some("boot")),
            _ => ("failed", Some("failed")),
        };
        json!({
            "result": result,
            "reason": reason,
            "at_unix": l.get("time").and_then(|t| t.as_u64()),
            "message": l.get("reason").and_then(|r| r.as_str()).filter(|r| !r.is_empty()),
        })
    });
    json!({
        "state": state,
        "remaining_secs": if state == "pending_confirm" { number("remaining_secs") } else { None },
        "timeout_secs": number("timeout"),
        // 適用した変更がリンク断を伴うか（「元に戻す」の確認に出す。分からなければ null）
        "link_down": pending.and_then(|p| p.get("impact")).and_then(|i| i.get("link_down")).and_then(|l| l.as_bool()),
        "last": last,
        "error": null,
    })
}

/// ログインの前にも返す情報：確認待ちかどうかと、残りの秒数だけ。
pub fn confirm_hint(app: &App) -> Value {
    let status = status_cached(app);
    let pending = status["state"] == "pending_confirm";
    json!({
        "pending": pending,
        "remaining_secs": if pending { status["remaining_secs"].clone() } else { Value::Null },
    })
}

/// 適用の影響から、確認待ちの時間の既定を決める。
fn default_timeout(impact: &Value) -> u32 {
    let net = impact
        .get("restart")
        .and_then(|r| r.as_array())
        .is_some_and(|units| units.iter().any(|u| u == "mapex-net"));
    if net {
        TIMEOUT_DEFAULT_NET_SECS
    } else {
        TIMEOUT_DEFAULT_SECS
    }
}

/// 変更するコマンド（apply・confirm・rollback）の結果。標準出力の JSON が読めればそれで、読めなければ状態で判断する。
/// `done`：状態（画面へ渡す形）から、成功かどうかを決める。
fn outcome(
    app: &App,
    result: Result<Option<Value>, String>,
    done: impl Fn(&Value) -> bool,
) -> Result<Value, Response> {
    let output = result.map_err(failed)?;
    let status = status_blocking(app, Duration::ZERO, true);
    match output {
        Some(v) if v.get("ok").and_then(|o| o.as_bool()) == Some(true) => Ok(status),
        Some(v) => {
            // 適用の前の検査で断られた場合は、項目ごとのエラーを返す
            if v.get("errors")
                .and_then(|e| e.as_array())
                .is_some_and(|e| !e.is_empty())
            {
                return Err(invalid(validation_errors(&v)));
            }
            let text = |k: &str| v.get(k).and_then(|m| m.as_str()).unwrap_or("").to_string();
            let (message, detail) = (text("error"), text("detail"));
            Err(failed(match (message.is_empty(), detail.is_empty()) {
                (true, _) => "実行できませんでした".to_string(),
                (false, true) => message,
                (false, false) => format!("{message}: {detail}"),
            }))
        }
        None if done(&status) => Ok(status),
        None => Err(failed(
            status["last"]["message"]
                .as_str()
                .or(status["error"].as_str())
                .unwrap_or("結果を確認できませんでした")
                .to_string(),
        )),
    }
}

/// 保留・適用済みのファイルを、正本と CLI の状態に合わせる。
/// - 保留が正本と同じ内容になっていたら、適用された（確認待ちなら「適用済み」へ移す。そうでなければ消す）
/// - 適用済みのファイルがあり、確認待ちでない：正本と同じなら確定された（消す）。違えば元に戻された（保留に戻す）
fn reconcile(app: &App, state: &str) {
    let Ok(current) = read_current(app) else {
        return;
    };
    if let Some(pending) = read_pending(app)
        && cfgdoc::same_content(&pending, &current)
    {
        if state == "pending_confirm" || state == "applying" {
            let _ = std::fs::rename(pending_path(app), applied_path(app));
            let _ = std::fs::remove_file(source_path(app));
            let _ = std::fs::remove_file(applied_reauth_path(app));
            let _ = std::fs::rename(reauth_path(app), applied_reauth_path(app));
        } else {
            drop_pending(app);
        }
    }
    if state == "idle"
        && let Ok(applied) = std::fs::read_to_string(applied_path(app))
    {
        if cfgdoc::same_content(&applied, &current) || pending_path(app).exists() {
            let _ = std::fs::remove_file(applied_path(app));
            let _ = std::fs::remove_file(applied_reauth_path(app));
        } else {
            let _ = std::fs::rename(applied_path(app), pending_path(app));
            let _ = std::fs::rename(applied_reauth_path(app), reauth_path(app));
            let _ = write_private(&source_path(app), b"rolled_back");
        }
    }
}

/// 直近に読んだ状態。確認待ちの残りの秒数は、読んでからの経過の分を引く。
pub fn status_cached(app: &App) -> Value {
    let mut status = app.cfg_status.lock().unwrap().clone();
    let age = app
        .cfg_at
        .lock()
        .unwrap()
        .map(|t| t.elapsed().as_secs())
        .unwrap_or(0);
    if let Some(remaining) = status["remaining_secs"].as_u64() {
        status["remaining_secs"] = json!(remaining.saturating_sub(age));
    }
    // 保留があるかどうかは、ファイルを見る（保留の登録・破棄の直後にも、正しい値を返す）
    status["pending"] = json!(pending_path(app).exists());
    status
}

/// CLI の状態を読み、ファイルを合わせて、画面へ渡す形で返す（ブロックする処理）。
/// - `max_age`：直近に読んだ状態がこれより新しければ、CLI を起動せずにそれを返す
/// - `holds_lock`：呼び出し側が `config_lock` を持っている。
///   持っていない場合、保留のファイルの整理（`reconcile`）は、`config_lock` を取れたときだけ行う
///   （設定の変更の操作の途中で、保留のファイルを動かさないため）
///
/// CLI の起動は、同時に 1 つ（待っていた呼び出しは、先の呼び出しが読んだ状態を使う）。
pub fn status_blocking(app: &App, max_age: Duration, holds_lock: bool) -> Value {
    let _gate = app.status_gate.lock().unwrap();
    let fresh = app
        .cfg_at
        .lock()
        .unwrap()
        .is_some_and(|t| t.elapsed() < max_age);
    if fresh {
        return status_cached(app);
    }
    let mut status = normalize_status(app.cli.status());
    let guard = (!holds_lock)
        .then(|| app.config_lock.try_lock().ok())
        .flatten();
    if holds_lock || guard.is_some() {
        reconcile(app, status["state"].as_str().unwrap_or(""));
    }
    drop(guard);
    status["pending"] = json!(pending_path(app).exists());
    record_last(app, &status["last"]);
    *app.cfg_status.lock().unwrap() = status.clone();
    *app.cfg_at.lock().unwrap() = Some(Instant::now());
    status
}

/// 直近の適用の結果のうち、記録した最後のもの（時刻）を置くファイル。
fn last_event_path(app: &App) -> PathBuf {
    app.state_dir.join("last-event")
}

/// 適用の結果のうち、画面の操作の外で決まるもの（時間切れ・再起動での自動の戻し、適用の失敗）を、優先度つきで記録する。
/// 確定と「元に戻す」は、操作のときに記録する（`audit`）。
/// 同じ結果を 2 回記録しないように、記録した結果の時刻をファイルに置く（管理画面が起動し直された後に結果を知った場合も、1 回だけ記録する）。
/// 最初の起動（ファイルが無い）では、記録せずに時刻だけを置く。
fn record_last(app: &App, last: &Value) {
    let path = last_event_path(app);
    let seen = std::fs::read_to_string(&path).ok();
    // 印：「時刻 結果」。時刻は秒なので、同じ秒に続いた別の結果も区別する
    let mark = match last.get("at_unix").and_then(|t| t.as_u64()) {
        Some(at) => format!("{at} {}", last["result"].as_str().unwrap_or("")),
        // 結果がまだ無い：最初の起動の印だけを置く
        None if seen.is_none() => "0".to_string(),
        None => return,
    };
    if seen.as_deref().map(str::trim) == Some(mark.as_str()) {
        return;
    }
    if write_private(&path, mark.as_bytes()).is_err() || seen.is_none() {
        return;
    }
    match (last["result"].as_str(), last["reason"].as_str()) {
        (Some("rolled_back"), Some("timeout")) => crate::warning!(
            "警告：管理画面：期限内に確定されなかったため、自動で元の設定に戻しました"
        ),
        (Some("rolled_back"), Some("boot")) => {
            crate::warning!("警告：管理画面：適用した設定が、確定の前の再起動で、元の設定に戻った")
        }
        (Some("failed"), _) => {
            crate::warning!("警告：管理画面：設定の適用に失敗した（元の設定に戻した）")
        }
        _ => {}
    }
}

/// ログインの前の session の取得から呼ぶ：状態が古ければ読み直す（5 秒に 1 回まで）。
pub async fn refresh_for_hint(app: &Arc<App>) {
    let stale = app
        .cfg_at
        .lock()
        .unwrap()
        .is_none_or(|t| t.elapsed() >= HINT_MAX_AGE);
    if stale {
        let _ = blocking(app, |app| status_blocking(app, HINT_MAX_AGE, false)).await;
    }
}

async fn blocking<T: Send + 'static>(
    app: &Arc<App>,
    f: impl FnOnce(&App) -> T + Send + 'static,
) -> Result<T, Response> {
    let app = app.clone();
    tokio::task::spawn_blocking(move || f(&app))
        .await
        .map_err(|_| {
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "内部エラーが発生しました。",
            )
        })
}

fn failed(message: String) -> Response {
    (
        StatusCode::BAD_GATEWAY,
        Json(json!({ "error": "config_failed", "message": message })),
    )
        .into_response()
}

fn invalid(errors: Vec<FieldError>) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({
            "error": "invalid",
            "message": "設定内容を確認してください。",
            "errors": errors,
        })),
    )
        .into_response()
}

fn conflict() -> Response {
    error(
        StatusCode::CONFLICT,
        "conflict",
        "別の操作で設定が変更されました。画面を再読み込みしてから、もう一度操作してください。",
    )
}

/// 確認待ちのあいだは、保留の登録と適用を受け付けない（確定するか、元に戻してから）。
fn not_confirming(app: &App) -> Result<(), Response> {
    let state = status_blocking(app, Duration::ZERO, true)["state"].clone();
    if state == "pending_confirm" || state == "applying" || state == "interrupted" {
        return Err(error(
            StatusCode::CONFLICT,
            "confirm_pending",
            if state == "interrupted" {
                "設定の適用が中断されています。元に戻してから操作してください"
            } else {
                "適用した設定の確認待ちです。確定するか、元に戻してから操作してください"
            },
        ));
    }
    Ok(())
}

/// 監査の記録。notice の行には送信元を書かない（ログの転送に、LAN の中のアドレスを出さない）。値は書かない。
fn audit(ip: IpAddr, operation: &str, ok: bool) {
    crate::notice!(
        "管理画面：操作「{operation}」{}（送信元は次の行）",
        if ok {
            "を実行した"
        } else {
            "に失敗した"
        }
    );
    println!("  送信元 {ip}");
}

/// CLI のエラーの 1 件から、画面の項目の名前（「節.キー」）を作る。分からなければ None（全体のエラー）。
fn error_path(e: &Value) -> Option<String> {
    let text = |k: &str| e.get(k).and_then(|v| v.as_str()).unwrap_or("");
    if let Some(path) = list_error_path(text("message")) {
        return Some(path);
    }
    match (text("section"), text("key")) {
        // 固定の割り当ての表は、画面では 1 つの項目（行ごとのキー名は付けない）
        ("dhcp.hosts", _) => Some("dhcp.hosts".to_string()),
        ("", "") => None,
        (section, "") => Some(section.to_string()),
        ("", key) => Some(key.to_string()),
        (section, key) => Some(format!("{section}.{key}")),
    }
}

/// 表の配列のエラーの文（「[[segments]] の 2 番目 name = …」）から、項目の場所（`segments[1].name`）を取り出す。
/// CLI の JSON は、表の配列のエラーでは節の名前だけを返すため。
fn list_error_path(message: &str) -> Option<String> {
    let ident = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_lowercase() || c == '_');
    let rest = message.strip_prefix("[[")?;
    let Some((section, rest)) = rest.split_once("]] の ") else {
        // もう 1 つの形（ポート開放）：「[[port_forwards]] external_port = 80（2 番目）は使えない」
        let (section, rest) = rest.split_once("]] ")?;
        let key: String = rest
            .chars()
            .take_while(|c| c.is_ascii_lowercase() || *c == '_')
            .collect();
        let (before, _) = rest.split_once(" 番目）")?;
        let (_, number) = before.rsplit_once('（')?;
        let index = number.parse::<usize>().ok()?.checked_sub(1)?;
        return (ident(section) && ident(&key)).then(|| format!("{section}[{index}].{key}"));
    };
    let (number, rest) = rest.split_once(" 番目")?;
    let index = number.parse::<usize>().ok()?.checked_sub(1)?;
    if !ident(section) {
        return None;
    }
    let key: String = rest
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_lowercase() || *c == '_')
        .collect();
    Some(if ident(&key) {
        format!("{section}[{index}].{key}")
    } else {
        format!("{section}[{index}]")
    })
}

/// CLI の差分の 1 件を、画面へ渡す形にする（値は文字列。秘密の値は伏せる）。
fn change_view(c: &Value) -> Value {
    let secret = c.get("secret").and_then(|v| v.as_bool()) == Some(true);
    let kind = c
        .get("change")
        .and_then(|v| v.as_str())
        .unwrap_or("changed");
    let show = |k: &str, present: bool| match c.get(k) {
        _ if secret => {
            if present {
                json!(conf::MASK)
            } else {
                Value::Null
            }
        }
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(s)) => json!(s),
        Some(v) => json!(v.to_string()),
    };
    json!({
        "section": c.get("section").cloned().unwrap_or(json!("")),
        "key": c.get("key").cloned().unwrap_or(json!("")),
        "kind": kind,
        "old": show("old", kind != "added"),
        "new": show("new", kind != "removed"),
    })
}

/// 検査（`mapex config validate`）の結果から、エラーの一覧を取り出す。
fn validation_errors(result: &Value) -> Vec<FieldError> {
    if result.get("ok").and_then(|v| v.as_bool()) == Some(true) {
        return Vec::new();
    }
    let mut errors: Vec<FieldError> = result
        .get("errors")
        .and_then(|e| e.as_array())
        .map(|list| {
            list.iter()
                .map(|e| FieldError {
                    path: error_path(e),
                    message: e
                        .get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("設定内容を確認してください。")
                        .to_string(),
                })
                .collect()
        })
        .unwrap_or_default();
    if errors.is_empty() {
        errors.push(FieldError {
            path: None,
            message: "設定の検査に失敗しました".to_string(),
        });
    }
    errors
}

/// 候補の本文を検査して、保留として登録する。正本と同じ内容なら、保留を消す。
/// `kept`：復元で、現在の設定のままにしたキーの警告（保留と一緒に残して、差分の画面に出す）。
fn register(
    app: &App,
    text: &str,
    source: &str,
    current: &str,
    kept: &[String],
) -> Result<Value, Response> {
    if cfgdoc::same_content(text, current) {
        drop_pending(app);
        return Ok(json!({ "pending": false, "version": version_of(current, None) }));
    }
    let candidate = candidate_path(app);
    write_private(&candidate, text.as_bytes()).map_err(|e| failed(format!("{e:#}")))?;
    let result = app.cli.validate(&candidate);
    let _ = std::fs::remove_file(&candidate);
    let errors = validation_errors(&result.map_err(failed)?);
    if !errors.is_empty() {
        return Err(invalid(errors));
    }
    // 管理画面そのものの設定（待ち受けるアドレス）が誤りにならないことも確認する
    if let Err(e) = conf::parse(text, &app.config_path, &app.console_path) {
        return Err(invalid(vec![FieldError {
            path: None,
            message: format!("{e:#}"),
        }]));
    }
    save_pending(app, text, source).map_err(failed)?;
    if source == "restore" || source == "history" {
        write_private(&reauth_path(app), kept.join("\n").as_bytes())
            .map_err(|e| failed(format!("{e:#}")))?;
    }
    Ok(json!({ "pending": true, "version": version_of(current, Some(text)), "warnings": kept }))
}

/// 保留中の設定を適用した後の、管理画面の URL（待ち受けるアドレスが変わる場合だけ）。
fn new_urls(app: &App, pending: &str) -> Vec<String> {
    let Ok((settings, console, _)) = conf::parse(pending, &app.config_path, &app.console_path)
    else {
        return Vec::new();
    };
    // IF に付いているアドレスは見ない（まだ付いていないため）。既定の待ち受け（LAN 側のアドレス）だけを対象にする
    let addrs: Vec<IpAddr> = if console.listen.is_empty() {
        settings
            .lan_address
            .map(|(a, _)| IpAddr::V4(a))
            .into_iter()
            .collect()
    } else {
        console.listen.clone()
    };
    let listen: Vec<String> = addrs.iter().map(|a| a.to_string()).collect();
    if listen == app.listen && console.port == app.port {
        return Vec::new();
    }
    addrs
        .iter()
        .map(|a| match a {
            IpAddr::V4(a) => format!("https://{a}:{}/", console.port),
            IpAddr::V6(a) => format!("https://[{a}]:{}/", console.port),
        })
        .collect()
}

/// 本体がポート開放に対応しているか（`mapex port-forwards --help` が成功するか）。対応していると分かった後は、調べ直さない。
fn port_forwards_supported(app: &App) -> bool {
    static KNOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if KNOWN.load(std::sync::atomic::Ordering::Relaxed) {
        return true;
    }
    let ok = app.cli.port_forwards_supported();
    if ok {
        KNOWN.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    ok
}

/// ポート開放の状態（開放に使える外側ポートの一覧、1 件ごとの状態とカウンター）。
/// 外側ポートの一覧は契約者固有の値なので、ログには書かない。
async fn port_forwards_get(State(app): AppState) -> Response {
    let Ok(_permit) = app.cfg_read_gate.acquire().await else {
        return failed("内部エラーが発生しました。".to_string());
    };
    let result = blocking(&app, |app| {
        if !port_forwards_supported(app) {
            return json!({ "supported": false });
        }
        match app.cli.port_forwards() {
            Ok(mut v) => {
                v["supported"] = json!(true);
                v
            }
            // 対応している版で失敗した：設定ファイルの誤りなどで、状態を読めない（編集はできる）
            Err(_) => json!({ "supported": true, "readable": false }),
        }
    })
    .await;
    match result {
        Ok(v) => Json(v).into_response(),
        Err(r) => r,
    }
}

async fn config_get(State(app): AppState) -> Response {
    let result = blocking(&app, |app| {
        let current = read_current(app)?;
        let pending = read_pending(app);
        let base = pending.as_deref().unwrap_or(&current);
        let table: toml::Table = base
            .parse()
            .map_err(|e| format!("設定ファイルを読めない: {e}"))?;
        Ok::<_, String>(json!({
            "version": version_of(&current, pending.as_deref()),
            "pending": pending.is_some(),
            "config": cfgdoc::view(&table, port_forwards_supported(app)),
        }))
    })
    .await;
    match result {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => failed(e),
        Err(r) => r,
    }
}

#[derive(Deserialize)]
struct PutBody {
    version: String,
    config: Value,
}

async fn config_put(State(app): AppState, Json(body): Json<PutBody>) -> Response {
    let _guard = app.config_lock.lock().await;
    let result = blocking(&app, move |app| {
        not_confirming(app)?;
        let current = read_current(app).map_err(failed)?;
        let pending = read_pending(app);
        if body.version != version_of(&current, pending.as_deref()) {
            return Err(conflict());
        }
        let base = pending.as_deref().unwrap_or(&current);
        if body.config.get(cfgdoc::PORT_FORWARDS).is_some() && !port_forwards_supported(app) {
            return Err(invalid(vec![FieldError {
                path: Some(cfgdoc::PORT_FORWARDS.to_string()),
                message: "この版の mapex 本体は、ポート開放に対応していません".to_string(),
            }]));
        }
        let text = cfgdoc::merge(base, &body.config).map_err(invalid)?;
        let source = std::fs::read_to_string(source_path(app)).unwrap_or("edit".to_string());
        register(app, &text, &source, &current, &[])
    })
    .await;
    match result {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(r)) | Err(r) => r,
    }
}

async fn pending_get(State(app): AppState) -> Response {
    let Ok(_permit) = app.cfg_read_gate.acquire().await else {
        return failed("実行できませんでした".to_string());
    };
    let result = blocking(&app, |app| {
        let current = read_current(app)?;
        let Some(pending) = read_pending(app) else {
            return Ok(json!({ "pending": false, "version": version_of(&current, None) }));
        };
        let diff = app.cli.diff(&pending_path(app))?;
        if diff.get("ok").and_then(|v| v.as_bool()) == Some(false) {
            // 登録の後で、検査に通らなくなった（正本がほかの手段で変わった、など）
            let first = validation_errors(&diff).remove(0);
            return Err(format!("保留中の設定に誤りがあります: {}", first.message));
        }
        let changes: Vec<Value> = diff
            .get("changes")
            .and_then(|c| c.as_array())
            .map(|list| list.iter().map(change_view).collect())
            .unwrap_or_default();
        // CLI の警告と、復元で現在の設定のままにしたキーの警告
        let mut warnings: Vec<Value> = diff
            .get("warnings")
            .and_then(|w| w.as_array())
            .cloned()
            .unwrap_or_default();
        if let Ok(kept) = std::fs::read_to_string(reauth_path(app)) {
            warnings.extend(kept.lines().filter(|l| !l.is_empty()).map(|l| json!(l)));
        }
        Ok::<_, String>(json!({
            "pending": true,
            "version": version_of(&current, Some(&pending)),
            "source": std::fs::read_to_string(source_path(app)).unwrap_or("edit".to_string()),
            "password_required": reauth_path(app).exists(),
            "changes": changes,
            "warnings": warnings,
            "impact": diff.get("impact").cloned().unwrap_or(json!({})),
            "new_urls": new_urls(app, &pending),
            "default_timeout_secs": default_timeout(diff.get("impact").unwrap_or(&Value::Null)),
            "timeout_min_secs": TIMEOUT_MIN_SECS,
            "timeout_max_secs": TIMEOUT_MAX_SECS,
        }))
    })
    .await;
    match result {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => failed(e),
        Err(r) => r,
    }
}

async fn pending_delete(State(app): AppState) -> Response {
    let _guard = app.config_lock.lock().await;
    match blocking(&app, |app| {
        drop_pending(app);
        read_current(app).map(|c| version_of(&c, None))
    })
    .await
    {
        Ok(Ok(version)) => Json(json!({ "pending": false, "version": version })).into_response(),
        Ok(Err(e)) => failed(e),
        Err(r) => r,
    }
}

#[derive(Deserialize)]
struct ApplyBody {
    version: String,
    /// 確認待ちの時間（秒）。無ければ、影響から決める
    timeout_secs: Option<u32>,
    /// 現在のパスワード（保留の出どころが復元・履歴からの復元のときは必須）
    password: Option<String>,
}

/// 適用で、管理画面そのものが起動し直されるか（`mapex-net` 以下すべて、または管理画面だけ）。
fn restarts_console(impact: &Value) -> bool {
    impact
        .get("restart")
        .and_then(|r| r.as_array())
        .is_some_and(|units| {
            units
                .iter()
                .any(|u| u == "mapex-net" || u == "mapex-console")
        })
}

fn password_required() -> Response {
    error(
        StatusCode::FORBIDDEN,
        "password_required",
        "復元した設定の適用には、現在のパスワードが必要です",
    )
}

async fn apply(
    State(app): AppState,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<ApplyBody>,
) -> Response {
    let ip = peer.ip();
    // 復元・履歴からの復元が出どころの保留は、現在のパスワードを確認してから適用する
    let authed = match body.password.clone() {
        Some(password) if reauth_path(&app).exists() => {
            if let Err(r) = reauth(&app, ip, password).await {
                return r;
            }
            true
        }
        _ => false,
    };
    let _guard = app.config_lock.lock().await;
    let result = blocking(&app, move |app| {
        not_confirming(app)?;
        if reauth_path(app).exists() && !authed {
            return Err(password_required());
        }
        let current = read_current(app).map_err(failed)?;
        let Some(pending) = read_pending(app) else {
            return Err(error(
                StatusCode::CONFLICT,
                "no_pending",
                "保留中の変更はありません。",
            ));
        };
        if body.version != version_of(&current, Some(&pending)) {
            return Err(conflict());
        }
        let urls = new_urls(app, &pending);
        let diff = app.cli.diff(&pending_path(app)).map_err(failed)?;
        let impact = diff.get("impact").unwrap_or(&Value::Null);
        let timeout = match body.timeout_secs {
            Some(t) => t.clamp(TIMEOUT_MIN_SECS, TIMEOUT_MAX_SECS),
            None => default_timeout(impact),
        };
        // 管理画面が起動し直される適用は、CLI の出力を受け取らずに実行して、結果を状態で読む
        // （管理画面が先に終わると、CLI の出力の書き込み先が無くなるため）
        let detached = restarts_console(impact);
        let result = outcome(
            app,
            app.cli.apply(&pending_path(app), timeout, detached),
            |s| s["state"] == "pending_confirm" || s["state"] == "applying",
        );
        audit(ip, "設定の適用", result.is_ok());
        let mut status = result?;
        status["new_urls"] = json!(urls);
        Ok(status)
    })
    .await;
    match result {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(r)) | Err(r) => r,
    }
}

async fn finish(app: Arc<App>, ip: IpAddr, confirm: bool) -> Response {
    let _guard = app.config_lock.lock().await;
    let result = blocking(&app, move |app| {
        let result = if confirm {
            app.cli.confirm()
        } else {
            app.cli.rollback()
        };
        let result = outcome(app, result, |s| s["state"] == "idle");
        audit(
            ip,
            if confirm {
                "設定の確定"
            } else {
                "設定を元に戻す"
            },
            result.is_ok(),
        );
        result
    })
    .await;
    match result {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(r)) | Err(r) => r,
    }
}

async fn confirm(State(app): AppState, ConnectInfo(peer): ConnectInfo<SocketAddr>) -> Response {
    finish(app, peer.ip(), true).await
}

async fn rollback(State(app): AppState, ConnectInfo(peer): ConnectInfo<SocketAddr>) -> Response {
    finish(app, peer.ip(), false).await
}

async fn status(State(app): AppState) -> Response {
    match blocking(&app, |app| status_blocking(app, STATUS_MAX_AGE, false)).await {
        Ok(v) => Json(v).into_response(),
        Err(r) => r,
    }
}

#[derive(Deserialize)]
struct RestoreBody {
    /// 現在のパスワード
    password: String,
    /// 設定ファイルの本文
    toml: String,
}

/// 復元：アップロードした設定ファイルを、保留として登録する（適用はしない）。
/// 設定の全体の置き換えなので、現在のパスワードを確認する。コマンドとパスのキーは、現在の設定のままにする（`cfgdoc::restore`）。
async fn restore(
    State(app): AppState,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<RestoreBody>,
) -> Response {
    let ip = peer.ip();
    if let Err(r) = reauth(&app, ip, body.password).await {
        return r;
    }
    let _guard = app.config_lock.lock().await;
    let result = blocking(&app, move |app| {
        not_confirming(app)?;
        let current = read_current(app).map_err(failed)?;
        let (text, warnings) = cfgdoc::restore(&body.toml, &current).map_err(invalid)?;
        let result = register(app, &text, "restore", &current, &warnings);
        audit(ip, "設定ファイルからの復元（保留への登録）", result.is_ok());
        result
    })
    .await;
    match result {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(r)) | Err(r) => r,
    }
}

async fn history_get(State(app): AppState) -> Response {
    let Ok(_permit) = app.cfg_read_gate.acquire().await else {
        return failed("実行できませんでした".to_string());
    };
    match blocking(&app, |app| app.cli.history()).await {
        Ok(Ok(v)) => Json(json!({
            "history": v.get("history").cloned().unwrap_or(json!([])),
        }))
        .into_response(),
        Ok(Err(e)) => failed(e),
        Err(r) => r,
    }
}

#[derive(Deserialize)]
struct HistoryBody {
    /// 履歴の番号（1 が最も新しい）
    n: u32,
    /// 現在のパスワード
    password: String,
}

/// 履歴の設定を、保留として登録する（適用は、ほかの変更と同じ経路：差分の確認→適用→確定）。
async fn history_restore(
    State(app): AppState,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<HistoryBody>,
) -> Response {
    let ip = peer.ip();
    if let Err(r) = reauth(&app, ip, body.password).await {
        return r;
    }
    let _guard = app.config_lock.lock().await;
    let result = blocking(&app, move |app| {
        not_confirming(app)?;
        // 番号は、CLI の一覧にあるものだけ受け付ける
        let list = app.cli.history().map_err(failed)?;
        let known = list
            .get("history")
            .and_then(|h| h.as_array())
            .is_some_and(|h| {
                h.iter()
                    .any(|e| e.get("n").and_then(|n| n.as_u64()) == Some(body.n.into()))
            });
        if !known {
            return Err(error(
                StatusCode::NOT_FOUND,
                "not_found",
                "指定した設定履歴はありません。",
            ));
        }
        let path = app
            .cli
            .state_dir()
            .join("history")
            .join(format!("mapex.toml.{}", body.n));
        let text = std::fs::read_to_string(&path)
            .map_err(|e| failed(format!("履歴を読めない（{}）: {e}", path.display())))?;
        let current = read_current(app).map_err(failed)?;
        // 履歴も、コマンドとパスのキーと [console] は、現在の設定のままにする
        let (text, warnings) = cfgdoc::restore(&text, &current).map_err(invalid)?;
        let result = register(app, &text, "history", &current, &warnings);
        audit(ip, "履歴からの復元（保留への登録）", result.is_ok());
        result
    })
    .await;
    match result {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(r)) | Err(r) => r,
    }
}

/// 現在のパスワードを確認する（危険な操作の前）。ログインと同じ制限をかける。
async fn reauth(app: &Arc<App>, ip: IpAddr, password: String) -> Result<(), Response> {
    let delay = app.auth.precheck(ip).map_err(login_error)?;
    tokio::time::sleep(delay).await;
    let Ok(_permit) = app.login_gate.acquire().await else {
        return Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "しばらくしてから、もう一度試してください",
        ));
    };
    match blocking(app, move |app| app.auth.reauth(ip, &password)).await? {
        Ok(()) => Ok(()),
        Err(e) => {
            crate::warning!("警告：管理画面で、現在のパスワードの確認に失敗した（詳細は次の行）");
            eprintln!("  送信元 {ip}");
            Err(login_error(e))
        }
    }
}

#[derive(Deserialize)]
struct PasswordBody {
    current: String,
    new: String,
}

async fn password(
    State(app): AppState,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<PasswordBody>,
) -> Response {
    let ip = peer.ip();
    if let Err(r) = reauth(&app, ip, body.current).await {
        return r;
    }
    let result = blocking(&app, move |app| app.auth.change_password(&body.new)).await;
    match result {
        Ok(Ok(())) => {
            audit(ip, "管理者パスワードの変更", true);
            // セッションはすべて切れる。この画面の Cookie も消す
            let mut r = Json(json!({ "ok": true })).into_response();
            r.headers_mut().insert(
                header::SET_COOKIE,
                HeaderValue::from_str(&format!(
                    "{}=; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age=0",
                    super::auth::COOKIE
                ))
                .unwrap_or(HeaderValue::from_static("")),
            );
            r
        }
        Ok(Err(e)) => {
            audit(ip, "管理者パスワードの変更", false);
            invalid(vec![FieldError {
                path: Some("new".to_string()),
                message: format!("{e:#}"),
            }])
        }
        Err(r) => r,
    }
}

#[derive(Deserialize)]
struct RestartBody {
    /// run：`mapex run` の起動し直し。host：本体の再起動
    target: String,
    password: String,
}

async fn restart(
    State(app): AppState,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<RestartBody>,
) -> Response {
    let ip = peer.ip();
    let (what, name) = match body.target.as_str() {
        "run" => (Maint::RestartRun, "mapex run の起動し直し"),
        "host" => (Maint::Reboot, "本体の再起動"),
        _ => {
            return error(
                StatusCode::BAD_REQUEST,
                "bad_target",
                "target は run か host です",
            );
        }
    };
    if let Err(r) = reauth(&app, ip, body.password).await {
        return r;
    }
    match blocking(&app, move |app| app.cli.maint(what)).await {
        Ok(Ok(())) => {
            audit(ip, name, true);
            Json(json!({ "ok": true })).into_response()
        }
        Ok(Err(e)) => {
            audit(ip, name, false);
            failed(e)
        }
        Err(r) => r,
    }
}

pub(super) fn routes() -> Router<Arc<App>> {
    Router::new()
        .route(
            "/api/v1/config",
            get(config_get)
                .put(config_put)
                .layer(DefaultBodyLimit::max(MAX_RESTORE_BYTES)),
        )
        .route(
            "/api/v1/config/pending",
            get(pending_get).delete(pending_delete),
        )
        .route("/api/v1/config/apply", post(apply))
        .route("/api/v1/config/confirm", post(confirm))
        .route("/api/v1/config/rollback", post(rollback))
        .route("/api/v1/config/status", get(status))
        .route("/api/v1/config/history", get(history_get))
        .route("/api/v1/port-forwards", get(port_forwards_get))
        .route("/api/v1/config/history/restore", post(history_restore))
        .route("/api/v1/system/password", post(password))
        .route("/api/v1/system/restart", post(restart))
        .route(
            "/api/v1/system/restore",
            // JSON の本文（文字列のエスケープの分だけ大きくなる）
            post(restore).layer(DefaultBodyLimit::max(MAX_RESTORE_BYTES * 2 + 4096)),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_error_paths() {
        let path = |m: &str| list_error_path(m);
        assert_eq!(
            path("[[segments]] の 2 番目 name = \"a\" が重複している").as_deref(),
            Some("segments[1].name")
        );
        assert_eq!(
            path("[[forward_rules]] の 1 番目：from と to が同じセグメント（lan）").as_deref(),
            Some("forward_rules[0]")
        );
        assert_eq!(
            path("[[forward_rules]] は、[[segments]] があるときだけ使える"),
            None
        );
        assert_eq!(path("[lan] address を読めない"), None);
        assert_eq!(
            path(
                "[[port_forwards]] external_port = 80（2 番目）は使えない：自分のポートセットに無い"
            )
            .as_deref(),
            Some("port_forwards[1].external_port")
        );
        assert_eq!(
            path("[[port_forwards]] internal_ip = \"192.0.2.1\"（1 番目）が、家の LAN の外にある")
                .as_deref(),
            Some("port_forwards[0].internal_ip")
        );
        assert_eq!(path("[[port_forwards]] は 32 件まで（33 件ある）"), None);
        assert_eq!(
            path("[[port_forwards]] の 2 番目 external_port = 80 は使えない：x").as_deref(),
            Some("port_forwards[1].external_port")
        );
        // CLI が key を返すようになっても、表の配列は文から行を取り出し、固定の割り当ては 1 つの項目にする
        let e = |section: &str, key: &str, message: &str| {
            error_path(&json!({ "section": section, "key": key, "message": message }))
        };
        assert_eq!(
            e(
                "segments",
                "name",
                "[[segments]] の 2 番目 name = \"a\" が重複している"
            )
            .as_deref(),
            Some("segments[1].name")
        );
        assert_eq!(
            e(
                "dhcp.hosts",
                "mac",
                "[[dhcp.hosts]] の 1 番目 mac が正しくない"
            )
            .as_deref(),
            Some("dhcp.hosts")
        );
        assert_eq!(
            e("lan", "address", "[lan] address が正しくない").as_deref(),
            Some("lan.address")
        );
    }
}
