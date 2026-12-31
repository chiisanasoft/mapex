//! 認証：管理者パスワード（argon2）、Cookie のセッション、CSRF トークン、ログインの試行回数の制限。
//!
//! - パスワードは 1 つ。ハッシュ（PHC 形式）をファイル（既定は `/etc/mapex/console/passwd`、権限 600）に置く。
//!   設定は `mapex serve passwd`
//! - セッションは、値のハッシュと時刻だけをファイルにも保存する（`mapex serve` を起動し直しても、ログインしたままにする）
//! - 変更系のリクエスト（GET・HEAD 以外）は、セッションごとの CSRF トークンをヘッダーで要求する。
//!   CSRF トークンは、セッションの値から計算する（保存しない）

use std::collections::HashMap;
use std::io::{BufRead as _, Write as _};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context as _, anyhow, bail};
use argon2::password_hash::{PasswordHash, SaltString};
use argon2::{Argon2, PasswordHasher as _, PasswordVerifier as _};
use rand_core::{OsRng, RngCore as _};

/// 管理者パスワードのハッシュの置き場所。管理画面の unit が書き込めるディレクトリの中に置く
/// （画面からのパスワードの変更で書き換えるため）。
pub const DEFAULT_PASSWD_FILE: &str = "/etc/mapex/console/passwd";
/// 以前の置き場所。新しい置き場所に一度も書いていないあいだだけ読む（書き込みは、常に新しい置き場所へ行う）。
pub const LEGACY_PASSWD_FILE: &str = "/etc/mapex/console.passwd";
/// 新しい置き場所に書いたことの印（パスワードのファイルと同じディレクトリに置く）。
/// あれば、以前の置き場所は読まない（新しいファイルが消えても、以前のパスワードが有効に戻らないようにする）。
const MIGRATED_MARK: &str = "passwd.migrated";

fn migrated_mark(passwd_file: &Path) -> PathBuf {
    passwd_file.with_file_name(MIGRATED_MARK)
}

/// 新しい置き場所に書いた後の処理：印を置き、以前の置き場所のファイルを消す
/// （管理画面の unit からは消せないことがある。その場合も、印があるので読まれない）。
fn retire_legacy(passwd_file: &Path, legacy: &Path) {
    let _ = write_private(&migrated_mark(passwd_file), b"");
    let _ = std::fs::remove_file(legacy);
}
/// `__Host-` の接頭辞：ブラウザーは、Secure・Path=/・Domain なしの Cookie だけを、この名前で受け付ける
pub const COOKIE: &str = "__Host-mapex_session";
pub const CSRF_HEADER: &str = "x-csrf-token";
pub const MIN_PASSWORD_LEN: usize = 10;
const MAX_PASSWORD_LEN: usize = 256;

/// 操作が無いままセッションが切れるまでの時間と、ログインからの上限。
const IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const ABSOLUTE_TIMEOUT: Duration = Duration::from_secs(12 * 3600);
const MAX_SESSIONS: usize = 16;

/// ログインの失敗の制限。同じ送信元から WINDOW のうちに MAX_FAILS 回失敗すると、LOCK のあいだ受け付けない。
/// 送信元を変えながらの試行に備えて、全体でも数える。全体の失敗が GLOBAL_MAX_FAILS 回に達したら、WINDOW が
/// 過ぎるまで、すべてのログインを GLOBAL_DELAY だけ遅らせる（拒否はしない。拒否にすると、LAN の端末 1 台が
/// 失敗を繰り返すだけで、管理者がログインできなくなるため）。
const WINDOW: Duration = Duration::from_secs(10 * 60);
const MAX_FAILS: u32 = 5;
const LOCK: Duration = Duration::from_secs(5 * 60);
const GLOBAL_MAX_FAILS: u32 = 20;
const GLOBAL_DELAY: Duration = Duration::from_secs(2);

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    OsRng.fill_bytes(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// 長さによらず同じ時間で比べる。
fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub fn hash_password(password: &str) -> anyhow::Result<String> {
    let n = password.chars().count();
    if n < MIN_PASSWORD_LEN {
        bail!("パスワードは {MIN_PASSWORD_LEN} 文字以上にする");
    }
    if password.len() > MAX_PASSWORD_LEN {
        bail!("パスワードが長すぎる（{MAX_PASSWORD_LEN} バイトまで）");
    }
    let salt = SaltString::generate(&mut OsRng);
    Ok(Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| anyhow!("ハッシュを計算できない: {e}"))?
        .to_string())
}

fn verify_password(hash: &str, password: &str) -> bool {
    PasswordHash::new(hash)
        .map(|h| {
            Argon2::default()
                .verify_password(password.as_bytes(), &h)
                .is_ok()
        })
        .unwrap_or(false)
}

/// 権限 600 のファイルに書く（一時ファイルに書いてから置き換える）。ディレクトリが無ければ、権限 700 で作る。
pub fn write_private(path: &Path, content: &[u8]) -> anyhow::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if let Some(dir) = path.parent().filter(|d| !d.exists()) {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("{} を作れない", dir.display()))?;
    }
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    let tmp = path.with_file_name(name);
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("{} を作れない", tmp.display()))?;
    f.write_all(content)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path).with_context(|| format!("{} を置き換えられない", path.display()))
}

/// ハッシュをファイルに書く（権限は 600）。
pub fn write_hash(path: &Path, hash: &str) -> anyhow::Result<()> {
    write_private(path, format!("{hash}\n").as_bytes())
}

fn mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn read_hash(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let line = text.lines().next()?.trim();
    (!line.is_empty()).then(|| line.to_string())
}

/// 端末から、表示せずに 1 行読む。端末でなければ（パイプ）、そのまま 1 行読む。
fn read_secret(prompt: &str) -> anyhow::Result<String> {
    let stdin = std::io::stdin();
    // SAFETY: fd 0 に対する isatty・tcgetattr・tcsetattr。termios は tcgetattr が初期化する
    let tty = unsafe { libc::isatty(0) } == 1;
    let mut saved: Option<libc::termios> = None;
    if tty {
        eprint!("{prompt}");
        std::io::stderr().flush().ok();
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut t) == 0 {
                saved = Some(t);
                t.c_lflag &= !libc::ECHO;
                libc::tcsetattr(0, libc::TCSANOW, &t);
            }
        }
    }
    let mut line = String::new();
    let read = stdin.lock().read_line(&mut line);
    if let Some(t) = saved {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &t) };
        eprintln!();
    }
    read.context("パスワードを読めない")?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

/// `mapex serve passwd`：パスワードを読んで、ハッシュをファイルに書く。
pub fn set_password_interactive(path: &Path) -> anyhow::Result<()> {
    let first = read_secret("新しい管理者パスワード: ")?;
    // 端末では、打ち間違いに備えて 2 回入力させる
    if unsafe { libc::isatty(0) } == 1 {
        let second = read_secret("もう一度: ")?;
        if first != second {
            bail!("2 回の入力が一致しない");
        }
    }
    let hash = hash_password(&first)?;
    write_hash(path, &hash)?;
    // 以前の置き場所のファイルは、読まれなくなるので消す
    if path == Path::new(DEFAULT_PASSWD_FILE) {
        retire_legacy(path, Path::new(LEGACY_PASSWD_FILE));
    }
    println!(
        "管理者パスワードを設定した（{}）。動いている mapex serve は、ログイン中のセッションをすべて破棄し、次のログインから新しいパスワードを使う",
        path.display()
    );
    Ok(())
}

/// セッション。時刻は UNIX 時刻（秒）で持つ（ファイルに保存して、起動し直した後も続けるため）。
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Session {
    created: u64,
    last: u64,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// セッションの値のハッシュ。表とファイルには、値そのものではなくハッシュを持つ。
fn token_key(token: &str) -> String {
    ring::digest::digest(&ring::digest::SHA256, token.as_bytes())
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// CSRF トークン。セッションの値から計算する（表にもファイルにも持たない）。
/// セッションの値のハッシュ（`token_key`）からは計算できない。
fn csrf_of(token: &str) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"mapex-console-csrf\0");
    ctx.update(token.as_bytes());
    ctx.finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Default)]
struct Fails {
    by_ip: HashMap<IpAddr, (u32, Instant, Option<Instant>)>,
    global: Option<(u32, Instant)>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum LoginError {
    /// パスワードのファイルが無い
    NotConfigured,
    /// 試行回数の制限。残りの秒数
    Locked(u64),
    Wrong,
}

pub struct Auth {
    passwd_file: PathBuf,
    /// 以前の置き場所（passwd_file が無いときだけ読む）
    legacy_file: Option<PathBuf>,
    /// キーは、セッションの値のハッシュ
    sessions: Mutex<HashMap<String, Session>>,
    /// セッションを保存するファイル（管理画面が起動し直した後も、ログインしたままにする。
    /// 設定の適用で管理画面が起動し直しても、確認時間のうちに確定を送れるようにするため）
    store: Option<PathBuf>,
    fails: Mutex<Fails>,
    /// セッションを作ったときの、パスワードのファイルの更新時刻。変わったら、セッションをすべて破棄する
    passwd_mtime: Mutex<Option<SystemTime>>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Stored {
    /// 保存したときの、パスワードのファイルの更新時刻（UNIX 時刻のナノ秒）。違っていたら読まない
    passwd_mtime: Option<u128>,
    sessions: HashMap<String, Session>,
}

fn mtime_nanos(t: Option<SystemTime>) -> Option<u128> {
    t.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
}

impl Auth {
    #[cfg(test)]
    pub fn new(passwd_file: PathBuf) -> Self {
        Self::with_store(passwd_file, None, None)
    }

    pub fn with_store(
        passwd_file: PathBuf,
        legacy_file: Option<PathBuf>,
        store: Option<PathBuf>,
    ) -> Self {
        let auth = Self {
            sessions: Mutex::new(HashMap::new()),
            fails: Mutex::new(Fails::default()),
            passwd_mtime: Mutex::new(None),
            passwd_file,
            legacy_file,
            store,
        };
        let current = mtime(&auth.effective_file());
        *auth.passwd_mtime.lock().unwrap() = current;
        if let Some(stored) = auth
            .store
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|t| serde_json::from_str::<Stored>(&t).ok())
            && stored.passwd_mtime == mtime_nanos(current)
        {
            let now = unix_now();
            let mut sessions = stored.sessions;
            sessions.retain(|_, s| Self::alive(s, now));
            *auth.sessions.lock().unwrap() = sessions;
        }
        auth
    }

    /// 読むファイル：新しい置き場所。新しい置き場所に一度も書いていないあいだだけ、以前の置き場所。
    /// パスワードのファイル（読んでいるもの）と、以前の置き場所にファイルが残っているか。
    pub fn passwd_files(&self) -> (PathBuf, bool) {
        let legacy_left = self.legacy_file.as_ref().is_some_and(|p| p.exists());
        (self.effective_file(), legacy_left)
    }

    fn effective_file(&self) -> PathBuf {
        match &self.legacy_file {
            Some(legacy)
                if !self.passwd_file.exists()
                    && !migrated_mark(&self.passwd_file).exists()
                    && legacy.exists() =>
            {
                legacy.clone()
            }
            _ => self.passwd_file.clone(),
        }
    }

    /// セッションの表を保存する（失敗しても、動作は続ける）。
    fn save(&self, sessions: &HashMap<String, Session>) {
        let Some(path) = &self.store else { return };
        // 期限の切れたセッションは、保存しない
        let now = unix_now();
        let stored = Stored {
            passwd_mtime: mtime_nanos(*self.passwd_mtime.lock().unwrap()),
            sessions: sessions
                .iter()
                .filter(|(_, s)| Self::alive(s, now))
                .map(|(k, s)| (k.clone(), s.clone()))
                .collect(),
        };
        if let Ok(text) = serde_json::to_string(&stored) {
            let _ = write_private(path, text.as_bytes());
        }
    }

    /// パスワードのファイルが変わっていたら（`mapex serve passwd`、画面からの変更）、セッションをすべて破棄する。
    fn drop_sessions_if_password_changed(&self) {
        let current = mtime(&self.effective_file());
        let mut seen = self.passwd_mtime.lock().unwrap();
        if *seen != current {
            *seen = current;
            drop(seen);
            let mut sessions = self.sessions.lock().unwrap();
            sessions.clear();
            self.save(&sessions);
        }
    }

    /// ログインの処理の前に呼ぶ。送信元が制限中ならエラー、そうでなければ、処理の前に待つ時間を返す。
    pub fn precheck(&self, ip: IpAddr) -> Result<Duration, LoginError> {
        let now = Instant::now();
        if let Some(secs) = self.locked(ip, now) {
            return Err(LoginError::Locked(secs));
        }
        let fails = self.fails.lock().unwrap();
        Ok(match fails.global {
            Some((n, start)) if n >= GLOBAL_MAX_FAILS && now.duration_since(start) < WINDOW => {
                GLOBAL_DELAY
            }
            _ => Duration::ZERO,
        })
    }

    pub fn configured(&self) -> bool {
        read_hash(&self.effective_file()).is_some()
    }

    /// 危険な操作の前の、現在のパスワードの確認。失敗は、ログインの失敗と同じ制限で数える。
    /// argon2 の計算は重いので、呼び出し側は spawn_blocking の中で呼ぶ。
    pub fn reauth(&self, ip: IpAddr, password: &str) -> Result<(), LoginError> {
        let now = Instant::now();
        if let Some(secs) = self.locked(ip, now) {
            return Err(LoginError::Locked(secs));
        }
        let Some(hash) = read_hash(&self.effective_file()) else {
            return Err(LoginError::NotConfigured);
        };
        if password.len() > MAX_PASSWORD_LEN || !verify_password(&hash, password) {
            self.record_failure(ip, now);
            return Err(LoginError::Wrong);
        }
        Ok(())
    }

    /// 管理者パスワードを変更する。ファイルが変わるので、セッションはすべて切れる。
    pub fn change_password(&self, new: &str) -> anyhow::Result<()> {
        write_hash(&self.passwd_file, &hash_password(new)?)?;
        if let Some(legacy) = &self.legacy_file {
            retire_legacy(&self.passwd_file, legacy);
        }
        *self.passwd_mtime.lock().unwrap() = mtime(&self.effective_file());
        let mut sessions = self.sessions.lock().unwrap();
        sessions.clear();
        self.save(&sessions);
        Ok(())
    }

    fn locked(&self, ip: IpAddr, now: Instant) -> Option<u64> {
        let fails = self.fails.lock().unwrap();
        let left = |until: Instant| until.saturating_duration_since(now).as_secs().max(1);
        match fails.by_ip.get(&ip) {
            Some((_, _, Some(until))) if *until > now => Some(left(*until)),
            _ => None,
        }
    }

    fn record_failure(&self, ip: IpAddr, now: Instant) {
        let mut fails = self.fails.lock().unwrap();
        fails.by_ip.retain(|_, (_, start, lock)| {
            now.duration_since(*start) < WINDOW || lock.is_some_and(|u| u > now)
        });
        let entry = fails.by_ip.entry(ip).or_insert((0, now, None));
        entry.0 += 1;
        if entry.0 >= MAX_FAILS {
            *entry = (0, now, Some(now + LOCK));
            // warning の行には送信元を書かない（ログの転送に、LAN の中のアドレスを出さない）
            crate::warning!(
                "警告：管理画面のログインの失敗が {MAX_FAILS} 回続いた。この送信元からのログインを {} 秒のあいだ受け付けない（送信元は次の行）",
                LOCK.as_secs()
            );
            eprintln!("  送信元 {ip}");
        }
        let global = match fails.global {
            Some((n, start)) if now.duration_since(start) < WINDOW => (n + 1, start),
            _ => (1, now),
        };
        fails.global = Some(global);
    }

    /// パスワードを確認して、セッションを作る。戻り値は（セッションの値、CSRF トークン）。
    /// argon2 の計算は重いので、呼び出し側は spawn_blocking の中で呼ぶ。
    pub fn login(&self, ip: IpAddr, password: &str) -> Result<(String, String), LoginError> {
        self.reauth(ip, password)?;
        self.fails.lock().unwrap().by_ip.remove(&ip);
        self.drop_sessions_if_password_changed();
        let now = unix_now();
        let token = random_hex(32);
        let csrf = csrf_of(&token);
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|_, s| Self::alive(s, now));
        while sessions.len() >= MAX_SESSIONS {
            let Some(oldest) = sessions
                .iter()
                .min_by_key(|(_, s)| s.last)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            sessions.remove(&oldest);
        }
        sessions.insert(
            token_key(&token),
            Session {
                created: now,
                last: now,
            },
        );
        self.save(&sessions);
        Ok((token, csrf))
    }

    fn alive(s: &Session, now: u64) -> bool {
        now.saturating_sub(s.last) < IDLE_TIMEOUT.as_secs()
            && now.saturating_sub(s.created) < ABSOLUTE_TIMEOUT.as_secs()
    }

    /// セッションが有効なら、CSRF トークンを返す。`touch` が true なら、操作があったものとして期限を延ばす
    /// （SSE のような、画面が自動で送るリクエストでは延ばさない）。
    pub fn check(&self, token: &str, touch: bool) -> Option<String> {
        self.drop_sessions_if_password_changed();
        let now = unix_now();
        let key = token_key(token);
        let mut sessions = self.sessions.lock().unwrap();
        let s = sessions.get_mut(&key)?;
        if !Self::alive(s, now) {
            sessions.remove(&key);
            self.save(&sessions);
            return None;
        }
        if touch {
            // 保存するのは、1 分に 1 回まで（リクエストのたびに書かない）
            let save = now.saturating_sub(s.last) >= 60;
            s.last = now;
            if save {
                self.save(&sessions);
            }
        }
        Some(csrf_of(token))
    }

    pub fn csrf_ok(expected: &str, given: Option<&str>) -> bool {
        given.is_some_and(|g| ct_eq(expected, g))
    }

    pub fn logout(&self, token: &str) {
        let mut sessions = self.sessions.lock().unwrap();
        sessions.remove(&token_key(token));
        self.save(&sessions);
    }
}

/// Cookie ヘッダーから、セッションの値を取り出す。
pub fn cookie_value(header: &str) -> Option<&str> {
    header.split(';').find_map(|part| {
        let (name, value) = part.trim().split_once('=')?;
        (name == COOKIE && !value.is_empty()).then_some(value)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth_with(password: &str) -> (Auth, PathBuf) {
        let path =
            std::env::temp_dir().join(format!("mapex-console-test-{}.passwd", random_hex(8)));
        write_hash(&path, &hash_password(password).unwrap()).unwrap();
        (Auth::new(path.clone()), path)
    }

    #[test]
    fn sessions_survive_restart_and_password_change_clears_them() {
        let dir = std::env::temp_dir().join(format!("mapex-console-test-{}", random_hex(8)));
        let passwd = dir.join("passwd");
        let store = dir.join("sessions.json");
        write_hash(&passwd, &hash_password("first-password").unwrap()).unwrap();
        let ip: IpAddr = "192.0.2.1".parse().unwrap();
        let auth = Auth::with_store(passwd.clone(), None, Some(store.clone()));
        let (token, _) = auth.login(ip, "first-password").unwrap();
        // 保存したファイルに、トークンそのものは無い
        let csrf = csrf_of(&token);
        let saved = std::fs::read_to_string(&store).unwrap();
        assert!(!saved.contains(&token) && !saved.contains(&csrf));
        // 起動し直しても、同じトークンで通る
        let again = Auth::with_store(passwd.clone(), None, Some(store.clone()));
        assert_eq!(again.check(&token, false), Some(csrf));
        // 現在のパスワードの確認、変更。変更で、セッションはすべて切れる
        assert!(again.reauth(ip, "wrong-password").is_err());
        assert!(again.reauth(ip, "first-password").is_ok());
        again.change_password("second-password").unwrap();
        assert!(again.check(&token, false).is_none());
        assert!(again.login(ip, "first-password").is_err());
        assert!(again.login(ip, "second-password").is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_password_file_is_read_until_the_new_one_exists() {
        let dir = std::env::temp_dir().join(format!("mapex-console-test-{}", random_hex(8)));
        let (new, old) = (dir.join("console/passwd"), dir.join("console.passwd"));
        write_hash(&old, &hash_password("legacy-password").unwrap()).unwrap();
        let ip: IpAddr = "192.0.2.1".parse().unwrap();
        let auth = Auth::with_store(new.clone(), Some(old.clone()), None);
        assert!(auth.login(ip, "legacy-password").is_ok());
        // 変更は新しい置き場所に書き、以後はそちらを読む
        auth.change_password("changed-password").unwrap();
        assert!(new.exists());
        assert!(auth.login(ip, "legacy-password").is_err());
        assert!(auth.login(ip, "changed-password").is_ok());
        // 新しい置き場所のファイルが消えても、以前の置き場所は読まない
        write_hash(&old, &hash_password("legacy-password").unwrap()).unwrap();
        std::fs::remove_file(&new).unwrap();
        let auth = Auth::with_store(new.clone(), Some(old.clone()), None);
        assert!(!auth.configured());
        assert_eq!(
            auth.login(ip, "legacy-password"),
            Err(LoginError::NotConfigured)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn password_rules_and_file_mode() {
        use std::os::unix::fs::PermissionsExt;
        assert!(hash_password("short").is_err());
        let (auth, path) = auth_with("correct horse battery");
        assert!(auth.configured());
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // ファイルには、パスワードそのものは無い
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("correct horse")
        );
        std::fs::remove_file(path).unwrap();
        assert!(!auth.configured());
    }

    #[test]
    fn login_session_and_logout() {
        let (auth, path) = auth_with("correct horse battery");
        let ip: IpAddr = "192.0.2.10".parse().unwrap();
        assert_eq!(
            auth.login(ip, "wrong password").unwrap_err(),
            LoginError::Wrong
        );
        let (token, csrf) = auth.login(ip, "correct horse battery").unwrap();
        assert_eq!(auth.check(&token, true), Some(csrf.clone()));
        assert_eq!(auth.check("0000", true), None);
        assert!(Auth::csrf_ok(&csrf, Some(&csrf)));
        assert!(!Auth::csrf_ok(&csrf, Some("x")) && !Auth::csrf_ok(&csrf, None));
        auth.logout(&token);
        assert_eq!(auth.check(&token, true), None);
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            auth.login(ip, "correct horse battery").unwrap_err(),
            LoginError::NotConfigured
        );
    }

    #[test]
    fn repeated_failures_lock_the_source() {
        let (auth, path) = auth_with("correct horse battery");
        let ip: IpAddr = "192.0.2.10".parse().unwrap();
        let other: IpAddr = "192.0.2.11".parse().unwrap();
        for _ in 0..MAX_FAILS {
            assert_eq!(
                auth.login(ip, "wrong password").unwrap_err(),
                LoginError::Wrong
            );
        }
        // 正しいパスワードでも、制限のあいだは受け付けない。ほかの送信元は受け付ける
        assert!(matches!(
            auth.login(ip, "correct horse battery").unwrap_err(),
            LoginError::Locked(_)
        ));
        assert!(matches!(auth.precheck(ip), Err(LoginError::Locked(_))));
        assert_eq!(auth.precheck(other), Ok(Duration::ZERO));
        assert!(auth.login(other, "correct horse battery").is_ok());
        // 全体の失敗が続いても、拒否はしない（遅らせるだけ）
        for i in 0..GLOBAL_MAX_FAILS {
            let ip = IpAddr::from([192, 0, 2, 100 + i as u8]);
            assert_eq!(
                auth.login(ip, "wrong password").unwrap_err(),
                LoginError::Wrong
            );
        }
        assert_eq!(auth.precheck(other), Ok(GLOBAL_DELAY));
        assert!(auth.login(other, "correct horse battery").is_ok());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn changing_the_password_drops_sessions() {
        let (auth, path) = auth_with("correct horse battery");
        let ip: IpAddr = "192.0.2.10".parse().unwrap();
        let (token, _) = auth.login(ip, "correct horse battery").unwrap();
        assert!(auth.check(&token, true).is_some());
        write_hash(&path, &hash_password("another long password").unwrap()).unwrap();
        // 更新時刻の分解能が粗いファイルシステムでも変化が分かるように、時刻を明示的に進める
        let later = SystemTime::now() + Duration::from_secs(5);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(later)
            .unwrap();
        assert!(auth.check(&token, true).is_none());
        assert!(auth.login(ip, "correct horse battery").is_err());
        assert!(auth.login(ip, "another long password").is_ok());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn cookie_parsing() {
        assert_eq!(
            cookie_value("a=1; __Host-mapex_session=abc; b=2"),
            Some("abc")
        );
        assert_eq!(cookie_value("__Host-mapex_session="), None);
        assert_eq!(cookie_value("other=1"), None);
    }
}
