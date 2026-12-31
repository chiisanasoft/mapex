//! 管理画面（mapex console）の API サーバー：`mapex serve`。
//!
//! - HTTPS（自己署名証明書）で、設定した LAN 側・管理用のアドレスだけで待ち受ける。WAN 側では待ち受けない
//! - 画面（`web/dist`。React の SPA）を実行ファイルに埋め込んで配る
//! - 読み取り、診断、設定の変更（保留 → 適用 → 確定）。設定ファイルの書き換えと unit の起動し直しは、
//!   `mapex config`（CLI）が行う。管理画面は、CLI を呼ぶだけ（`cfgcli`・`cfgapi`）
//! - `mapex run` とは別のプロセス。NAT 表とカウンターは、動いている `mapex run` の BPF マップを読む
//!
//! ファイルの構成：`conf`（`[console]` と設定の読み込み）、`auth`（パスワード・セッション・CSRF）、
//! `tls`（証明書）、`collect`（状態の読み取り）、`diag`（診断）、`api`（ルーティングとハンドラー）、
//! `cfgdoc`（設定ファイルの編集できる範囲）、`cfgcli`（`mapex config` の呼び出し）、`cfgapi`（設定の変更の API）。

mod api;
mod auth;
mod cfgapi;
mod cfgcli;
mod cfgdoc;
mod collect;
mod conf;
mod diag;
mod limit;
mod selfcheck;
mod tls;

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use clap::{Args, Subcommand};
use serde_json::{Value, json};
use tokio::sync::{Semaphore, watch};

use conf::Loaded;

/// 同時に受け付ける接続の数（待ち受けるアドレスの全体で）。超えた接続は、TLS の処理の前に切る。
const MAX_CONNECTIONS: usize = 64;
/// 同じ送信元のアドレスからの接続の数（ブラウザーが 1 つの宛先に開く接続は、HTTP/1.1 でも 6 本まで）。
const MAX_CONNECTIONS_PER_SOURCE: usize = 16;
/// 接続してから、リクエストのヘッダーを読み終えるまでの上限。
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// スループットの履歴を残す数（1 秒ごと）。
const HISTORY_LEN: usize = 300;

#[derive(Debug, Args)]
pub struct ServeArgs {
    #[command(subcommand)]
    command: Option<ServeCommand>,
    /// mapex の設定ファイル
    #[arg(long, global = true, default_value = conf::DEFAULT_CONFIG)]
    config: PathBuf,
    /// 管理画面だけの設定ファイル（`[console]`。mapex の設定ファイルに `[console]` があれば、そちらを使う）
    #[arg(long, global = true, default_value = conf::DEFAULT_CONSOLE_CONFIG)]
    console_config: PathBuf,
    /// 管理者パスワードのハッシュを置くファイル
    #[arg(long, global = true, default_value = auth::DEFAULT_PASSWD_FILE)]
    passwd_file: PathBuf,
    /// 証明書と鍵を置くディレクトリ
    #[arg(long, default_value = tls::DEFAULT_CERT_DIR)]
    cert_dir: PathBuf,
    /// `mapex net up` の状態ファイル（予備の回線へ切り替わっているかの判定に使う）
    #[arg(long, default_value = crate::net::DEFAULT_STATE)]
    net_state: PathBuf,
    /// `config` サブコマンド（validate・diff・apply・confirm・rollback・status）を持つ実行ファイル。
    /// 既定は、動いている mapex 自身
    #[arg(long)]
    config_cli: Option<PathBuf>,
    /// mapex config の状態の置き場所（確認用。既定は、mapex config の既定）
    #[arg(long, hide = true)]
    config_state_dir: Option<PathBuf>,
    /// apply・confirm・rollback を、systemd-run を使わずにそのまま実行する（systemd が無い環境での確認用）
    #[arg(long, hide = true)]
    no_systemd_run: bool,
    /// 保守のコマンド（mapex run の起動し直し・本体の再起動）の差し替え（確認用）
    #[arg(long, hide = true)]
    maint_cmd: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum ServeCommand {
    /// 管理者パスワードを設定する（端末から入力する。パイプで 1 行を渡すこともできる）
    Passwd,
    /// 管理画面を動かす設定かどうかを、終了コードで返す（0：動かす、1：動かさない、255：設定の誤り。
    /// unit の ExecCondition 用）
    Needed,
}

/// 実行中の状態。
pub(crate) struct App {
    pub config_path: PathBuf,
    pub console_path: PathBuf,
    pub net_state: PathBuf,
    pub auth: auth::Auth,
    pub loaded: RwLock<Arc<Loaded>>,
    /// 直近に読んだ BPF マップ（1 秒ごとに更新する）
    pub bpf: RwLock<Arc<Result<collect::Bpf, String>>>,
    /// 1 秒ごとの状態（JSON の文字列）。SSE で配る
    pub live: watch::Sender<Arc<String>>,
    pub history: Mutex<VecDeque<Value>>,
    pub listen: Vec<String>,
    /// 受け付ける Host（:authority）の一覧
    pub allowed_hosts: Vec<String>,
    pub port: u16,
    pub fingerprint: String,
    /// 保留中の設定などを置くディレクトリ（証明書と同じ。unit が書き込めるのはここだけ）
    pub state_dir: PathBuf,
    pub cli: cfgcli::Cli,
    /// 設定の変更の操作を、同時に 1 つにする
    pub config_lock: tokio::sync::Mutex<()>,
    /// 直近に読んだ、設定の適用の状態（SSE に載せる）
    pub cfg_status: Mutex<Value>,
    /// cfg_status を読んだ時刻
    pub cfg_at: Mutex<Option<Instant>>,
    /// `mapex config status` の実行を、同時に 1 つにする
    pub status_gate: Mutex<()>,
    /// 画面からの読み取り（差分）で起動する `mapex config` の、同時の数の上限
    pub cfg_read_gate: Semaphore,
    pub diag: Semaphore,
    /// argon2 の計算を同時に 1 つにする
    pub login_gate: Semaphore,
    /// システム診断：同時の実行の制限、直近の結果、破棄のカウンターの履歴
    pub selfcheck: selfcheck::State,
}

/// 1 秒前の値（増えた分から、毎秒の数を計算する）。
#[derive(Default)]
struct Prev {
    at: Option<Instant>,
    out_packets: u64,
    in_packets: u64,
    wan_rx: u64,
    wan_tx: u64,
    have_bpf: bool,
    have_wan: bool,
}

fn rate(now: u64, before: u64, secs: f64) -> f64 {
    // mapex run が起動し直すと、カウンターは 0 に戻る
    (now.saturating_sub(before) as f64 / secs).round()
}

/// 状態を 1 回読む（ブロックする処理。spawn_blocking の中で呼ぶ）。
fn sample(app: &App, prev: &mut Prev) -> Value {
    // 設定ファイルが変わっていたら読み直す。読めなければ、前の設定のまま続ける
    let mut config_error = None;
    let current = app.loaded.read().unwrap().clone();
    if conf::mtime(&app.config_path) != current.mtime {
        match conf::load(&app.config_path, &app.console_path) {
            Ok(loaded) => {
                // 待ち受けるアドレス・ポート・ホスト名が変わったら、終了する（unit が起動し直し、新しいアドレスで
                // 待ち受け、証明書と Host の許可リストも作り直す）
                if let Ok(addrs) = loaded.console.listen_addrs(&loaded.settings)
                    && loaded.console.enabled
                    && loaded.console.allowed_hosts(&addrs) != app.allowed_hosts
                {
                    crate::notice!("管理画面：待ち受けるアドレスの設定が変わったので、起動し直す");
                    std::process::exit(3);
                }
                *app.loaded.write().unwrap() = Arc::new(loaded)
            }
            Err(e) => config_error = Some(format!("{e:#}")),
        }
    }
    let loaded = app.loaded.read().unwrap().clone();
    let bpf = Arc::new(collect::read_bpf().map_err(|e| format!("{e:#}")));
    *app.bpf.write().unwrap() = bpf.clone();
    let ctx = collect::Ctx {
        loaded: &loaded,
        net_state: &app.net_state,
        bpf: &bpf,
    };
    let status = collect::status(&ctx);

    let now = Instant::now();
    let secs = prev.at.map(|t| now.duration_since(t).as_secs_f64());
    let mut rates =
        json!({ "out_pps": null, "in_pps": null, "wan_rx_bps": null, "wan_tx_bps": null });
    let mut drops = Value::Null;
    if let Ok(b) = bpf.as_ref() {
        let out = b.stat("lan_nat") + b.stat("lan_nat_shared");
        let inp = b.stat("wan_nat") + b.stat("wan_nat_shared");
        if let (Some(secs), true) = (secs, prev.have_bpf) {
            rates["out_pps"] = json!(rate(out, prev.out_packets, secs));
            rates["in_pps"] = json!(rate(inp, prev.in_packets, secs));
        }
        (prev.out_packets, prev.in_packets, prev.have_bpf) = (out, inp, true);
        let full = b.stat("lan_drop_full_tcp")
            + b.stat("lan_drop_full_udp")
            + b.stat("lan_drop_full_icmp");
        let total: u64 = b
            .stats
            .iter()
            .filter(|(n, _)| n.contains("_drop_"))
            .map(|(_, v)| v.iter().sum::<u64>())
            .sum();
        drops = json!({ "nat_full": full, "total": total });
        app.selfcheck.record_drops(full, b.stat("lan_drop_race"));
    } else {
        prev.have_bpf = false;
    }
    if let Some((rx, tx)) = collect::wan_bytes(&loaded.settings) {
        if let (Some(secs), true) = (secs, prev.have_wan) {
            rates["wan_rx_bps"] = json!(rate(rx, prev.wan_rx, secs) * 8.0);
            rates["wan_tx_bps"] = json!(rate(tx, prev.wan_tx, secs) * 8.0);
        }
        (prev.wan_rx, prev.wan_tx, prev.have_wan) = (rx, tx, true);
    } else {
        prev.have_wan = false;
    }
    prev.at = Some(now);

    // 設定の適用の状態（`mapex config status` を起動して読む）。
    // - 起動の直後に 1 回（確認待ちのあいだに管理画面が起動し直された場合のため）
    // - 確認待ち・適用の途中・中断のあいだは 2 秒ごと
    // - それ以外は、画面を開いている接続（SSE）があるときだけ、5 秒ごと
    // 誰も開いていないあいだは、起動しない（ログインの画面を開いたときは、session の取得が読み直す）
    let (waiting, first) = {
        let state = app.cfg_status.lock().unwrap()["state"].clone();
        (
            state != "idle" && state != "unknown",
            app.cfg_at.lock().unwrap().is_none(),
        )
    };
    let max_age = if first {
        Some(Duration::ZERO)
    } else if waiting {
        Some(Duration::from_millis(1900))
    } else if app.live.receiver_count() > 0 {
        Some(Duration::from_millis(4900))
    } else {
        None
    };
    if let Some(max_age) = max_age {
        cfgapi::status_blocking(app, max_age, false);
    }
    let cfg = cfgapi::status_cached(app);

    let time_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let mut point = rates.clone();
    point["t"] = json!(time_ms);
    let mut history = app.history.lock().unwrap();
    if history.len() >= HISTORY_LEN {
        history.pop_front();
    }
    history.push_back(point);
    json!({
        "time_unix_ms": time_ms,
        "state": status["state"],
        "run_active": status["datapath"]["run_active"],
        "forwarding": status["datapath"]["forwarding"],
        "line": status["line"]["current"],
        "prefix_present": !status["prefix"]["value"].is_null(),
        "nat": status["nat"],
        "rates": rates,
        "drops": drops,
        "config_error": config_error,
        "config": {
            "state": cfg["state"],
            "remaining_secs": cfg["remaining_secs"],
            "pending": cfg["pending"],
            "last": cfg["last"],
        },
    })
}

async fn sampler(app: Arc<App>) {
    let mut prev = Prev::default();
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let a = app.clone();
        let result = tokio::task::spawn_blocking(move || {
            let live = sample(&a, &mut prev);
            (live, prev)
        })
        .await;
        match result {
            Ok((live, p)) => {
                prev = p;
                app.live.send_replace(Arc::new(live.to_string()));
            }
            Err(e) => {
                eprintln!("状態の読み取りが異常終了した: {e}");
                prev = Prev::default();
            }
        }
    }
}

fn exit_on_config_error<T>(r: anyhow::Result<T>) -> T {
    match r {
        Ok(v) => v,
        Err(e) => {
            // 「動かさない」（終了コード 1）と区別するため、設定の誤りは 255 で終わる
            eprintln!("Error: {e:#}");
            std::process::exit(255);
        }
    }
}

pub async fn main(args: ServeArgs) -> anyhow::Result<()> {
    match args.command {
        Some(ServeCommand::Passwd) => return auth::set_password_interactive(&args.passwd_file),
        Some(ServeCommand::Needed) => {
            let loaded = exit_on_config_error(conf::load(&args.config, &args.console_config));
            exit_on_config_error(loaded.console.listen_addrs(&loaded.settings));
            if !loaded.console.enabled {
                std::process::exit(1);
            }
            return Ok(());
        }
        None => {}
    }
    let loaded = conf::load(&args.config, &args.console_config)?;
    if !loaded.console.enabled {
        bail!(
            "管理画面は無効（[console] enabled = true にする。書く場所は {} か {}）",
            args.console_config.display(),
            args.config.display()
        );
    }
    let addrs = loaded.console.listen_addrs(&loaded.settings)?;
    let port = loaded.console.port;
    let allowed_hosts = loaded.console.allowed_hosts(&addrs);
    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_string())
        .unwrap_or_default();
    let cert = tls::ensure(&args.cert_dir, &addrs, &hostname)?;
    if cert.generated {
        println!("自己署名証明書を生成した: {}", cert.cert.display());
    }
    println!("証明書の指紋（SHA-256）: {}", cert.fingerprint);
    // 暗号の実装は ring を使う（既定の aws-lc は、ビルドに C のツールが追加で要るため）
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("TLS の暗号の実装を登録できない"))?;
    let tls_config = axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert.cert, &cert.key)
        .await
        .context("証明書と鍵を読めない")?;

    // 以前の置き場所のパスワードは、新しい置き場所に無いときだけ読む（置き場所を指定した場合は読まない）
    let legacy = (args.passwd_file == std::path::Path::new(auth::DEFAULT_PASSWD_FILE))
        .then(|| PathBuf::from(auth::LEGACY_PASSWD_FILE));
    let auth = auth::Auth::with_store(
        args.passwd_file.clone(),
        legacy,
        Some(args.cert_dir.join("sessions.json")),
    );
    let cli = cfgcli::Cli {
        exe: match args.config_cli {
            Some(path) => path,
            None => std::env::current_exe().context("実行ファイルの場所が分からない")?,
        },
        config: args.config.clone(),
        state_dir: args.config_state_dir,
        net_state: args.net_state.clone(),
        direct: args.no_systemd_run,
        maint_cmd: args.maint_cmd,
    };
    if !auth.configured() {
        crate::warning!(
            "警告：管理者パスワードが未設定（{}）。設定するまでログインできない：mapex serve passwd",
            args.passwd_file.display()
        );
    }
    let (live, _) = watch::channel(Arc::new("{}".to_string()));
    let app = Arc::new(App {
        config_path: args.config,
        console_path: args.console_config,
        net_state: args.net_state,
        auth,
        loaded: RwLock::new(Arc::new(loaded)),
        bpf: RwLock::new(Arc::new(Err("まだ読んでいない".to_string()))),
        live,
        history: Mutex::new(VecDeque::with_capacity(HISTORY_LEN)),
        listen: addrs.iter().map(|a| a.to_string()).collect(),
        allowed_hosts,
        port,
        fingerprint: cert.fingerprint,
        state_dir: args.cert_dir.clone(),
        cli,
        config_lock: tokio::sync::Mutex::new(()),
        cfg_status: Mutex::new(
            json!({ "state": "unknown", "remaining_secs": null, "pending": false, "last": null }),
        ),
        cfg_at: Mutex::new(None),
        status_gate: Mutex::new(()),
        cfg_read_gate: Semaphore::new(2),
        diag: Semaphore::new(diag::MAX_CONCURRENT),
        login_gate: Semaphore::new(1),
        selfcheck: selfcheck::State::new(),
    });
    tokio::spawn(sampler(app.clone()));

    let router = api::router(app.clone());
    let connections = limit::Limits::new(MAX_CONNECTIONS, MAX_CONNECTIONS_PER_SOURCE);
    let handle = axum_server::Handle::new();
    let mut servers = Vec::new();
    for addr in &addrs {
        let sock = SocketAddr::new(*addr, port);
        // 待ち受けるアドレスが IF に付いていなければ、ここで失敗する（unit が起動し直す）
        let listener = std::net::TcpListener::bind(sock)
            .with_context(|| format!("{sock} で待ち受けられない"))?;
        listener.set_nonblocking(true)?;
        let mut server = axum_server::from_tcp(listener)
            .acceptor(limit::LimitAcceptor::new(
                tls_config.clone(),
                connections.clone(),
            ))
            .handle(handle.clone());
        // ヘッダーを送らずに接続を持ち続ける相手を切る。HTTP/2 は、応答の無い接続を keep-alive で検出して切る
        let builder = server.http_builder();
        builder
            .http1()
            .timer(hyper_util::rt::TokioTimer::new())
            .header_read_timeout(HEADER_READ_TIMEOUT);
        builder
            .http2()
            .timer(hyper_util::rt::TokioTimer::new())
            .keep_alive_interval(Some(Duration::from_secs(20)))
            .keep_alive_timeout(Duration::from_secs(10))
            .max_concurrent_streams(32);
        let server = server.serve(
            router
                .clone()
                .into_make_service_with_connect_info::<SocketAddr>(),
        );
        servers.push(tokio::spawn(server));
        // notice の行には、アドレスを書かない（ログの転送に出さない）
        println!("待ち受け: https://{sock}/");
    }
    crate::notice!(
        "管理画面：待ち受けを開始した（{} か所、ポート {port}）",
        addrs.len()
    );
    tokio::select! {
        r = crate::wait_for_signal() => r?,
        r = futures_util::future::select_all(servers) => {
            let (result, _, _) = r;
            result.context("待ち受けのタスクが異常終了した")?.context("待ち受けが止まった")?;
        }
    }
    handle.graceful_shutdown(Some(Duration::from_secs(2)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    Ok(())
}
