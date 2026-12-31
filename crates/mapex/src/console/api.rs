//! ルーティング、認証の検査、API のハンドラー、画面の静的ファイル。

use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Extension, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use super::auth::{self, Auth, LoginError};
use super::{App, collect, conf, diag, selfcheck};

/// 画面のファイル（`web/dist`）。ビルド時に実行ファイルへ埋め込む。
#[derive(rust_embed::RustEmbed)]
#[folder = "../../web/dist/"]
struct Assets;

/// 認証を通ったリクエストのセッションの値。
#[derive(Clone)]
struct SessionToken(String);

const SESSION_PATH: &str = "/api/v1/session";
const EVENTS_PATH: &str = "/api/v1/events";
/// 画面が自動で送るリクエスト（定期的な再読み込み）に付けるヘッダー。付いているリクエストでは、
/// セッションの「操作が無い時間」を延ばさない
const BACKGROUND_HEADER: &str = "x-mapex-background";

pub(super) type AppState = State<Arc<App>>;

pub(super) fn error(status: StatusCode, code: &str, message: &str) -> Response {
    (status, Json(json!({ "error": code, "message": message }))).into_response()
}

fn session_cookie(value: &str, max_age: Option<u32>) -> HeaderValue {
    let mut c = format!(
        "{}={value}; Path=/; HttpOnly; Secure; SameSite=Strict",
        auth::COOKIE
    );
    if let Some(age) = max_age {
        c.push_str(&format!("; Max-Age={age}"));
    }
    HeaderValue::from_str(&c).unwrap_or(HeaderValue::from_static(""))
}

fn token_of(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(auth::cookie_value)
        .map(str::to_string)
}

/// リクエストの宛先のホスト（小文字）。HTTP/1.1 は Host ヘッダー、HTTP/2 は :authority（URI に入る）。
fn authority(req: &Request) -> Option<String> {
    req.uri()
        .authority()
        .map(|a| a.as_str().to_string())
        .or_else(|| {
            req.headers()
                .get(header::HOST)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        })
        .map(|a| a.to_ascii_lowercase())
}

/// 変更系のリクエストが、この画面自身から送られたものか（ほかのサイトのページからでないか）。
fn same_origin(headers: &HeaderMap, authority: &str) -> bool {
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        return origin.to_ascii_lowercase() == format!("https://{authority}");
    }
    match headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        Some(site) => site == "same-origin" || site == "none",
        // ブラウザー以外（Origin も Sec-Fetch-Site も送らない）。Cookie と CSRF トークンの検査は別に行う
        None => true,
    }
}

/// すべてのリクエストに対する検査と、応答のヘッダーの追加。
async fn guard(State(app): AppState, mut req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    let read_only = method == Method::GET || method == Method::HEAD;
    let mut response = 'checked: {
        // 宛先のホストは、待ち受けるアドレス（と、設定で許可した名前）だけを受け付ける
        let Some(authority) = authority(&req).filter(|a| app.allowed_hosts.contains(a)) else {
            break 'checked error(
                StatusCode::MISDIRECTED_REQUEST,
                "unknown_host",
                "このホスト名では開けません。ルーターのアドレスで開いてください",
            );
        };
        if !read_only && !same_origin(req.headers(), &authority) {
            break 'checked error(
                StatusCode::FORBIDDEN,
                "cross_origin",
                "別のサイトからのリクエストは受け付けません",
            );
        }
        if path.starts_with("/api/") {
            // ログインと、ログイン状態の確認は、認証なしで受け付ける
            let open = path == SESSION_PATH && (method == Method::GET || method == Method::POST);
            if !open {
                let touch = !req.headers().contains_key(BACKGROUND_HEADER) && path != EVENTS_PATH;
                let token = token_of(req.headers());
                let csrf = token.as_deref().and_then(|t| app.auth.check(t, touch));
                let (Some(token), Some(csrf)) = (token, csrf) else {
                    break 'checked error(
                        StatusCode::UNAUTHORIZED,
                        "unauthenticated",
                        "ログインが必要です",
                    );
                };
                if !read_only {
                    let given = req
                        .headers()
                        .get(auth::CSRF_HEADER)
                        .and_then(|v| v.to_str().ok());
                    if !Auth::csrf_ok(&csrf, given) {
                        break 'checked error(
                            StatusCode::FORBIDDEN,
                            "csrf",
                            "CSRF トークンが一致しません",
                        );
                    }
                }
                req.extensions_mut().insert(SessionToken(token));
            }
        }
        next.run(req).await
    };
    let h = response.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; img-src 'self' data:; object-src 'none'; base-uri 'none'; \
             frame-ancestors 'none'; form-action 'self'",
        ),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        "permissions-policy",
        HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
    );
    h.insert(
        "cross-origin-opener-policy",
        HeaderValue::from_static("same-origin"),
    );
    h.insert(
        "cross-origin-resource-policy",
        HeaderValue::from_static("same-origin"),
    );
    if path.starts_with("/api/") {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}

// ---- セッション ------------------------------------------------------------

async fn session_get(State(app): AppState, headers: HeaderMap) -> Response {
    let csrf = token_of(&headers).and_then(|t| app.auth.check(&t, false));
    super::cfgapi::refresh_for_hint(&app).await;
    Json(json!({
        "authenticated": csrf.is_some(),
        "csrf": csrf,
        "password_configured": app.auth.configured(),
        // バージョンは、ログインの前には返さない
        "version": csrf.as_ref().map(|_| env!("CARGO_PKG_VERSION")),
        // 設定の適用の確認待ちかどうかと、残りの秒数だけは、ログインの前にも返す
        // （適用で接続が切れた後、ログインし直して確定するまでの時間を画面に出すため）
        "confirm": super::cfgapi::confirm_hint(&app),
    }))
    .into_response()
}

pub(super) fn login_error(e: LoginError) -> Response {
    match e {
        LoginError::Wrong => error(
            StatusCode::UNAUTHORIZED,
            "wrong_password",
            "パスワードが正しくありません。",
        ),
        LoginError::Locked(secs) => {
            let mut r = (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({
                    "error": "locked",
                    "message": "ログインの失敗が続いたため、しばらく受け付けません",
                    "retry_after_secs": secs,
                })),
            )
                .into_response();
            if let Ok(v) = HeaderValue::from_str(&secs.to_string()) {
                r.headers_mut().insert(header::RETRY_AFTER, v);
            }
            r
        }
        LoginError::NotConfigured => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "not_configured",
            "管理者パスワードが未設定です。ルーターで mapex serve passwd を実行してください",
        ),
    }
}

#[derive(Deserialize)]
struct LoginBody {
    password: String,
}

async fn session_post(
    State(app): AppState,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<LoginBody>,
) -> Response {
    let ip = peer.ip();
    // 制限中の送信元は、ここで拒否する（計算の順番待ちに入れない）。全体の失敗が続いているときは、遅らせる
    let delay = match app.auth.precheck(ip) {
        Ok(delay) => delay,
        Err(e) => return login_error(e),
    };
    tokio::time::sleep(delay).await;
    // argon2 の計算は重い。同時に 1 つだけ実行する
    let Ok(_permit) = app.login_gate.acquire().await else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "しばらくしてから、もう一度試してください",
        );
    };
    let a = app.clone();
    let result = tokio::task::spawn_blocking(move || a.auth.login(ip, &body.password)).await;
    match result {
        Ok(Ok((token, csrf))) => {
            println!("管理画面：ログイン（送信元 {ip}）");
            let mut r = Json(json!({ "authenticated": true, "csrf": csrf })).into_response();
            r.headers_mut()
                .insert(header::SET_COOKIE, session_cookie(&token, None));
            r
        }
        Ok(Err(LoginError::Wrong)) => {
            // warning の行には送信元を書かない（ログの転送に、LAN の中のアドレスを出さない）
            crate::warning!("警告：管理画面のログインに失敗した（詳細は次の行）");
            eprintln!("  送信元 {ip}");
            login_error(LoginError::Wrong)
        }
        Ok(Err(e)) => login_error(e),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "内部のエラー",
        ),
    }
}

async fn session_delete(
    State(app): AppState,
    Extension(token): Extension<SessionToken>,
) -> Response {
    app.auth.logout(&token.0);
    let mut r = Json(json!({ "authenticated": false })).into_response();
    r.headers_mut()
        .insert(header::SET_COOKIE, session_cookie("", Some(0)));
    r
}

// ---- 読み取り --------------------------------------------------------------

/// 状態を読む処理（ブロックする）を実行して、JSON で返す。
async fn read<F>(app: Arc<App>, f: F) -> Response
where
    F: FnOnce(&collect::Ctx, &App) -> Value + Send + 'static,
{
    let result = tokio::task::spawn_blocking(move || {
        let loaded = app.loaded.read().unwrap().clone();
        let bpf = app.bpf.read().unwrap().clone();
        let ctx = collect::Ctx {
            loaded: &loaded,
            net_state: &app.net_state,
            bpf: &bpf,
        };
        f(&ctx, &app)
    })
    .await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "状態を読めませんでした",
        ),
    }
}

async fn status(State(app): AppState) -> Response {
    read(app, |ctx, _| collect::status(ctx)).await
}

#[derive(Deserialize)]
struct NatQuery {
    proto: Option<String>,
}

async fn nat(State(app): AppState, Query(q): Query<NatQuery>) -> Response {
    let name = q.proto.as_deref().unwrap_or("tcp");
    let Some(proto) = collect::parse_proto(name) else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_proto",
            "proto は tcp・udp・icmp のどれかです",
        );
    };
    read(app, move |ctx, _| collect::nat(ctx, proto)).await
}

async fn clients(State(app): AppState) -> Response {
    read(app, |ctx, _| collect::clients(ctx)).await
}

async fn stats(State(app): AppState) -> Response {
    read(app, |ctx, _| collect::stats(ctx)).await
}

async fn interfaces(State(app): AppState) -> Response {
    read(app, |ctx, _| collect::interfaces(ctx)).await
}

async fn iface_choices(State(app): AppState) -> Response {
    read(app, |ctx, _| collect::iface_choices(ctx)).await
}

async fn map(State(app): AppState) -> Response {
    read(app, |ctx, _| collect::map(ctx)).await
}

async fn lan(State(app): AppState) -> Response {
    read(app, |ctx, _| collect::lan(ctx)).await
}

async fn firewall(State(app): AppState) -> Response {
    read(app, |ctx, app| {
        collect::firewall(ctx, &app.listen, app.port)
    })
    .await
}

async fn notify(State(app): AppState) -> Response {
    read(app, |ctx, _| collect::notify(ctx)).await
}

async fn system(State(app): AppState) -> Response {
    read(app, |ctx, app| {
        let mut v = collect::system(ctx);
        v["console"] = json!({
            "listen": app.listen,
            "port": app.port,
            "cert_fingerprint_sha256": app.fingerprint,
        });
        v
    })
    .await
}

#[derive(Deserialize)]
struct LogQuery {
    priority: Option<u8>,
    lines: Option<u32>,
}

async fn logs(State(app): AppState, Query(q): Query<LogQuery>) -> Response {
    let (priority, lines) = (q.priority.unwrap_or(6), q.lines.unwrap_or(100));
    read(app, move |ctx, _| collect::logs(ctx, priority, lines)).await
}

async fn history(State(app): AppState) -> Response {
    let points: Vec<Value> = app.history.lock().unwrap().iter().cloned().collect();
    Json(json!({ "interval_secs": 1, "points": points })).into_response()
}

/// 設定ファイルのダウンロード。秘密の値（community など）は伏せる。管理者パスワードは別のファイルなので含まない。
async fn backup(State(app): AppState) -> Response {
    let loaded = app.loaded.read().unwrap().clone();
    let body = conf::mask_secrets(&loaded.text);
    (
        [
            (header::CONTENT_TYPE, "application/toml; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"mapex.toml\"",
            ),
        ],
        body,
    )
        .into_response()
}

/// SSE：1 秒ごとの状態。セッションが切れたら、配信を終える。
async fn events(State(app): AppState, Extension(token): Extension<SessionToken>) -> Response {
    let rx = app.live.subscribe();
    let stream = futures_util::stream::unfold(
        (rx, app, token.0, true),
        |(mut rx, app, token, first)| async move {
            // 最初の 1 件は、待たずに直近の値を送る
            if !first && rx.changed().await.is_err() {
                return None;
            }
            app.auth.check(&token, false)?;
            let data = rx.borrow_and_update().clone();
            let event = Event::default().event("live").data(data.as_str());
            Some((Ok::<_, Infallible>(event), (rx, app, token, false)))
        },
    );
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

// ---- 診断 ------------------------------------------------------------------

#[derive(Deserialize)]
struct DiagBody {
    target: String,
    server: Option<String>,
}

fn diag_target(body: &DiagBody) -> Result<diag::Target, Response> {
    diag::parse_target(body.target.trim())
        .map_err(|message| error(StatusCode::BAD_REQUEST, "invalid_target", message))
}

fn diag_busy() -> Response {
    error(
        StatusCode::TOO_MANY_REQUESTS,
        "busy",
        "ほかの診断を実行中です。終わってから、もう一度実行してください",
    )
}

async fn diag_ping(State(app): AppState, Json(body): Json<DiagBody>) -> Response {
    let target = match diag_target(&body) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let Ok(_permit) = app.diag.try_acquire() else {
        return diag_busy();
    };
    Json(diag::ping(&target).await).into_response()
}

async fn diag_traceroute(State(app): AppState, Json(body): Json<DiagBody>) -> Response {
    let target = match diag_target(&body) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let Ok(_permit) = app.diag.try_acquire() else {
        return diag_busy();
    };
    Json(diag::traceroute(&target).await).into_response()
}

async fn diag_dns(State(app): AppState, Json(body): Json<DiagBody>) -> Response {
    let name = match diag_target(&body) {
        Ok(diag::Target::Name(n)) => n,
        Ok(diag::Target::Addr(_)) => {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid_target",
                "DNS の確認には、ホスト名を入力してください",
            );
        }
        Err(r) => return r,
    };
    let server: IpAddr = match body
        .server
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(text) => match text.parse() {
            Ok(a) => a,
            Err(_) => {
                return error(
                    StatusCode::BAD_REQUEST,
                    "invalid_server",
                    "DNS サーバーは IP アドレスで入力してください",
                );
            }
        },
        None => {
            // 既定：DNS の中継が有効なら、ルーターの LAN 側のアドレス（端末と同じ経路）。無ければ、ルーター自身の設定
            let loaded = app.loaded.read().unwrap().clone();
            let relay = loaded
                .settings
                .lan_services
                .dns
                .as_ref()
                .and(loaded.settings.lan_address)
                .map(|(a, _)| IpAddr::V4(a));
            match relay.or_else(diag::system_resolver) {
                Some(a) => a,
                None => {
                    return error(
                        StatusCode::BAD_REQUEST,
                        "no_server",
                        "DNS サーバーが分かりません。アドレスを指定してください",
                    );
                }
            }
        }
    };
    let Ok(_permit) = app.diag.try_acquire() else {
        return diag_busy();
    };
    Json(diag::dns(&name, server).await).into_response()
}

// ---- システム診断 ----------------------------------------------------------

/// 直近の結果（まだ実行していなければ null）と、実行中かどうか。
async fn selfcheck_get(State(app): AppState) -> Response {
    let last = app.selfcheck.last();
    Json(json!({ "running": app.selfcheck.running(), "result": last.as_deref() })).into_response()
}

/// システム診断を実行して、結果を返す。画面を閉じても最後まで実行して、結果を残す。
async fn selfcheck_post(State(app): AppState) -> Response {
    match tokio::spawn(selfcheck::run(app)).await {
        Ok(Some(result)) => Json(json!({ "running": false, "result": &*result })).into_response(),
        Ok(None) => error(
            StatusCode::TOO_MANY_REQUESTS,
            "busy",
            "システム診断を実行中です。終わってから、もう一度実行してください",
        ),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "システム診断を実行できませんでした",
        ),
    }
}

#[derive(Deserialize)]
struct ReportQuery {
    format: Option<String>,
}

/// 直近の結果のダウンロード（テキストか JSON）。
async fn selfcheck_report(State(app): AppState, Query(q): Query<ReportQuery>) -> Response {
    let Some(result) = app.selfcheck.last() else {
        return error(
            StatusCode::NOT_FOUND,
            "no_result",
            "システム診断の結果がありません。先に実行してください",
        );
    };
    let (content_type, disposition, body) = match q.format.as_deref() {
        Some("json") => (
            "application/json; charset=utf-8",
            "attachment; filename=\"mapex-selfcheck.json\"",
            format!("{result:#}\n"),
        ),
        _ => (
            "text/plain; charset=utf-8",
            "attachment; filename=\"mapex-selfcheck.txt\"",
            selfcheck::text_report(&result),
        ),
    };
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CONTENT_DISPOSITION, disposition),
        ],
        body,
    )
        .into_response()
}

// ---- 画面のファイル --------------------------------------------------------

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

async fn fallback(req: Request) -> Response {
    let path = req.uri().path();
    if path.starts_with("/api/") {
        // 設計にあるが実装していない操作（設定の変更など）は、501 にする
        return if req.method() == Method::GET {
            error(StatusCode::NOT_FOUND, "not_found", "この API はありません")
        } else {
            error(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "この操作は未実装です",
            )
        };
    }
    if req.method() != Method::GET && req.method() != Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let name = match path.trim_start_matches('/') {
        "" => "index.html",
        p => p,
    };
    let Some(file) = Assets::get(name) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    // 名前に内容のハッシュが入るファイル（assets/）は、長く保持させる
    let cache = if name.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    (
        [
            (header::CONTENT_TYPE, content_type(name)),
            (header::CACHE_CONTROL, cache),
        ],
        Body::from(file.data.into_owned()),
    )
        .into_response()
}

pub(super) fn router(app: Arc<App>) -> Router {
    Router::new()
        .route(
            SESSION_PATH,
            get(session_get).post(session_post).delete(session_delete),
        )
        .route("/api/v1/status", get(status))
        .route("/api/v1/nat", get(nat))
        .route("/api/v1/clients", get(clients))
        .route("/api/v1/stats", get(stats))
        .route("/api/v1/history", get(history))
        .route("/api/v1/interfaces", get(interfaces))
        .route("/api/v1/interfaces/choices", get(iface_choices))
        .route("/api/v1/map", get(map))
        .route("/api/v1/lan", get(lan))
        .route("/api/v1/firewall", get(firewall))
        .route("/api/v1/notify", get(notify))
        .route("/api/v1/system", get(system))
        .route("/api/v1/system/logs", get(logs))
        .route("/api/v1/system/backup", get(backup))
        .route(EVENTS_PATH, get(events))
        .route("/api/v1/diagnostics/ping", post(diag_ping))
        .route("/api/v1/diagnostics/traceroute", post(diag_traceroute))
        .route("/api/v1/diagnostics/dns", post(diag_dns))
        .route("/api/v1/selfcheck", get(selfcheck_get).post(selfcheck_post))
        .route("/api/v1/selfcheck/report", get(selfcheck_report))
        .merge(super::cfgapi::routes())
        .fallback(fallback)
        .layer(DefaultBodyLimit::max(16 * 1024))
        .layer(axum::middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app)
}
