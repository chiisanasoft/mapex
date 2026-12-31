//! 設定の検査・差分・適用・確定・戻しを行う CLI（`mapex config`）の呼び出しと、保守のコマンド。
//!
//! 管理画面は、設定ファイル（mapex.toml）を自分で書かない。unit も自分で起動し直さない。
//! - `validate`・`diff`・`status`：そのまま実行する（読み取りだけ）
//! - `apply`・`confirm`・`rollback`：`systemd-run` で一時的な unit として実行する
//!   （管理画面の unit は、書き込める場所を制限しているため。確認待ちのタイマーは CLI の側が持つ）
//! - 保守（`mapex run` の起動し直し、本体の再起動）：`systemd-run` で、決まったコマンドだけを実行する
//!
//! CLI の出力は JSON（`--json`）。形は `crates/mapex/systemd/README.md` の「設定の検査・比較・適用」。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::collect::CMD_PATH;

/// 確認待ちの時間（秒）。この時間のうちに確定しなければ、CLI が元の設定に戻す。画面から、この範囲で選べる。
pub const TIMEOUT_MIN_SECS: u32 = 60;
pub const TIMEOUT_MAX_SECS: u32 = 300;
/// 既定の確認待ちの時間。`mapex-net` 以下すべてを起動し直す適用（管理画面が一度止まる）は長くする。
pub const TIMEOUT_DEFAULT_SECS: u32 = 60;
pub const TIMEOUT_DEFAULT_NET_SECS: u32 = 180;
/// `mapex config` の状態の置き場所の既定（CLI の既定と同じ）。
pub const DEFAULT_STATE_DIR: &str = "/etc/mapex/config-state";
/// 管理画面からの `diff`・`apply` に常に付ける引数。root が実行するコマンドと、読み書きするファイルの場所のキー
/// （`cfgcmd::LOCKED_KEYS`）が現在の設定と違えば、CLI が何も変更せずにエラーにする。
const LOCK_PATHS: &str = "--lock-paths";
/// 読み取りだけのコマンドの上限。
const READ_TIMEOUT: Duration = Duration::from_secs(15);
/// 適用・確定・戻しの上限（XDP の載せ直しとリンクの復帰を含む）。
const CHANGE_TIMEOUT: Duration = Duration::from_secs(150);
const MAX_OUTPUT: u64 = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct Cli {
    /// `config` サブコマンドを持つ実行ファイル（既定は、動いている mapex 自身）
    pub exe: PathBuf,
    /// 設定の正本
    pub config: PathBuf,
    /// `mapex config` の状態の置き場所（`--state-dir`。指定が無ければ、CLI の既定）
    pub state_dir: Option<PathBuf>,
    /// `mapex net up` の状態ファイル（`--net-state`。設定の断片だけを置き直す適用で、CLI が使う）
    pub net_state: PathBuf,
    /// `systemd-run` を使わずに、そのまま実行する（testbed 用。systemd が無い環境）
    pub direct: bool,
    /// 保守のコマンドの差し替え（testbed 用）。指定すると、`<コマンド> restart-run|reboot` を実行する
    pub maint_cmd: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Maint {
    RestartRun,
    Reboot,
}

/// コマンドを実行して、（終了コード、標準出力、標準エラーの 1 行目）を返す。
/// `capture` が false のときは、出力を受け取らない（呼び出し側が、出力先を決めておく）。
fn run(
    mut command: Command,
    limit: Duration,
    capture: bool,
) -> Result<(Option<i32>, String, String), String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let child = command
        .env_clear()
        .env("PATH", CMD_PATH)
        .env("LC_ALL", "C")
        .stdin(Stdio::null());
    if capture {
        child.stdout(Stdio::piped()).stderr(Stdio::piped());
    }
    let mut child = child
        .spawn()
        .map_err(|e| format!("{program} を実行できない: {e}"))?;
    fn reader(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.by_ref().take(MAX_OUTPUT).read_to_end(&mut buf);
                let _ = std::io::copy(&mut pipe, &mut std::io::sink());
            }
            buf
        })
    }
    let (stdout, stderr) = (reader(child.stdout.take()), reader(child.stderr.take()));
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{program} が {} 秒で終わらなかった",
                    limit.as_secs()
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(format!("{program} の終了を待てない: {e}")),
        }
    };
    let stdout = String::from_utf8_lossy(&stdout.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&stderr.join().unwrap_or_default())
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    Ok((status.code(), stdout, stderr))
}

impl Cli {
    pub fn state_dir(&self) -> PathBuf {
        self.state_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from(DEFAULT_STATE_DIR))
    }

    /// `mapex config <sub> <args> --json` のコマンドを作る。`validate` は正本も状態も読まないので、`--file` だけ。
    /// `pipe`：`systemd-run` に `--pipe` を付けて、CLI の出力を受け取る。
    fn command(&self, sub: &str, args: &[&str], privileged: bool, pipe: bool) -> Command {
        let mut command = if privileged && !self.direct {
            let mut c = Command::new("systemd-run");
            c.args(["--quiet", "--wait", "--collect", "--service-type=exec"]);
            if pipe {
                c.arg("--pipe");
            }
            c.arg(format!("--description=mapex console: config {sub}"));
            c.arg("--").arg(&self.exe);
            c
        } else {
            Command::new(&self.exe)
        };
        command.arg("config").arg(sub).args(args);
        if sub != "validate" {
            command.arg("--config").arg(&self.config);
            if let Some(dir) = &self.state_dir {
                command.arg("--state-dir").arg(dir);
            }
            command.arg("--net-state").arg(&self.net_state);
        }
        command.arg("--json");
        command
    }

    /// 読み取りだけのコマンド。そのまま実行して、JSON を返す。
    /// 終了コードが 0 でなくても、標準出力が JSON ならそれを返す（検査のエラーは JSON で返るため）。
    fn read(&self, sub: &str, args: &[&str]) -> Result<Value, String> {
        let (code, stdout, stderr) =
            run(self.command(sub, args, false, false), READ_TIMEOUT, true)?;
        match serde_json::from_str::<Value>(stdout.trim()) {
            Ok(value) if value.is_object() => Ok(value),
            _ => Err(format!(
                "mapex config {sub} の結果を読めない（終了コード {}）{}{stderr}",
                code.map(|c| c.to_string()).unwrap_or("なし".to_string()),
                if stderr.is_empty() { "" } else { ": " },
            )),
        }
    }

    /// 変更するコマンド（`systemd-run` 経由。管理画面の unit の制限の外で動き、管理画面が止まっても続く）。
    /// 標準出力の JSON は、読めたときだけ返す（読めなければ None。結果は `status` で確認する）。
    ///
    /// `detached`：CLI の出力を受け取らない（`--pipe` を付けない。出力は journal に出る）。
    /// 管理画面そのものが起動し直される適用で使う。管理画面が先に終わっても、CLI の出力の書き込み先が無くならない。
    /// 結果は常に None（`status` で確認する）。
    fn change(&self, sub: &str, args: &[&str], detached: bool) -> Result<Option<Value>, String> {
        let mut command = self.command(sub, args, true, !detached);
        if detached {
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }
        let (_, stdout, _) = run(command, CHANGE_TIMEOUT, !detached)?;
        if detached {
            return Ok(None);
        }
        Ok(serde_json::from_str::<Value>(stdout.trim())
            .ok()
            .filter(Value::is_object))
    }

    /// 本体が、ポート開放（`mapex port-forwards`）に対応している版か。`--help` が成功するかで判定する
    /// （設定ファイルの誤りでは `--json` が失敗するので、状態の取得の成否では判定しない）。
    pub fn port_forwards_supported(&self) -> bool {
        let mut command = Command::new(&self.exe);
        command.arg("port-forwards").arg("--help");
        matches!(run(command, READ_TIMEOUT, true), Ok((Some(0), _, _)))
    }

    /// ポート開放の状態（`mapex port-forwards --config <toml> --json`。何も変更しない）。
    /// 設定ファイルに誤りがあるときは、JSON が出ずにエラーになる。
    pub fn port_forwards(&self) -> Result<Value, String> {
        let mut command = Command::new(&self.exe);
        command
            .arg("port-forwards")
            .arg("--config")
            .arg(&self.config)
            .arg("--json");
        let (code, stdout, _) = run(command, READ_TIMEOUT, true)?;
        match serde_json::from_str::<Value>(stdout.trim()) {
            Ok(value) if value.is_object() && code == Some(0) => Ok(value),
            _ => Err("mapex port-forwards の結果を読めない".to_string()),
        }
    }

    pub fn validate(&self, file: &Path) -> Result<Value, String> {
        self.read("validate", &["--file", &file.to_string_lossy()])
    }

    pub fn diff(&self, file: &Path) -> Result<Value, String> {
        self.read("diff", &["--file", &file.to_string_lossy(), LOCK_PATHS])
    }

    pub fn status(&self) -> Result<Value, String> {
        self.read("status", &[])
    }

    pub fn history(&self) -> Result<Value, String> {
        self.read("history", &[])
    }

    pub fn apply(
        &self,
        file: &Path,
        timeout_secs: u32,
        detached: bool,
    ) -> Result<Option<Value>, String> {
        let timeout = timeout_secs.to_string();
        self.change(
            "apply",
            &[
                "--file",
                &file.to_string_lossy(),
                "--timeout",
                &timeout,
                LOCK_PATHS,
            ],
            detached,
        )
    }

    pub fn confirm(&self) -> Result<Option<Value>, String> {
        self.change("confirm", &[], false)
    }

    pub fn rollback(&self) -> Result<Option<Value>, String> {
        self.change("rollback", &[], false)
    }

    /// 保守のコマンド。応答を返してから実行されるように、少し後に実行する。
    pub fn maint(&self, what: Maint) -> Result<(), String> {
        let command = match (&self.maint_cmd, what) {
            (Some(cmd), _) => {
                let mut c = Command::new(cmd);
                c.arg(match what {
                    Maint::RestartRun => "restart-run",
                    Maint::Reboot => "reboot",
                });
                c
            }
            (None, _) => {
                let mut c = Command::new("systemd-run");
                c.args(["--quiet", "--collect", "--on-active=2"]);
                c.arg("--").arg("systemctl");
                match what {
                    Maint::RestartRun => c.args(["restart", "mapex-run.service"]),
                    Maint::Reboot => c.arg("reboot"),
                };
                c
            }
        };
        match run(command, READ_TIMEOUT, true)? {
            (Some(0), _, _) => Ok(()),
            (code, _, stderr) => Err(format!(
                "実行できない（終了コード {}）{}{stderr}",
                code.map(|c| c.to_string()).unwrap_or("なし".to_string()),
                if stderr.is_empty() { "" } else { ": " },
            )),
        }
    }
}
