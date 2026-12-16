//! `vapor`: a legendary-style command-line front end for the Aurora
//! engine (`crates/client`), modelled on legendary (user CLI) and heroic-gogdl
//! (machine-readable `--json` output). Human progress goes to stderr so stdout
//! stays parseable when `--json` is given.
//!
//! It shares the desktop app's saved accounts: the refresh token lives in
//! the OS credential store (see `client::store`), so a login done here is
//! reused by the GUI and vice versa. Downloads use the same on-disk queue as
//! the GUI (`client` session persists pending `InstallRequest`s), so
//! interrupting an install and re-running it resumes where it left off.

use client::{Client, Command, Event, LaunchArgs};
use model::{AppId, InstalledGame, OwnedApp, Persona, Relationship, SteamId};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

const HELP: &str = "\
vapor - Aurora on the command line (legendary-style)

Usage: vapor [global options] <command> [options]

Global options:
  --json            Machine-readable output on stdout (progress stays on stderr)
  -y, --yes         Answer yes to prompts (install size, uninstall, ...)
  --debug           Debug logging on stderr
  --account <name>  Saved account to use (default: first saved, or $VAPOR_ACCOUNT)
  --version, -v     Print version
  -h, --help        This help

Commands:
  auth [--qr] [--delete] [account]
                    Log in (password prompt, or QR with --qr). --delete forgets
                    a saved account. Password may come from $VAPOR_PASSWORD.
                    --import-token [account] imports a refresh token from
                    $VAPOR_REFRESH_TOKEN (or --token-stdin) and validates it.
  status [--offline]
                    Show saved accounts and who is signed in.
  list [--offline] [--include-dlc] [--slim] [--json]
                    List games owned by the signed-in account. --slim reduces
                    --json entries to app_id, name and kind.
  list-installed [--json] [--slim] [--show-dirs]
                    List games installed on this machine (no login needed).
  search <term...> [--json] [--limit N] [--country US] [--language english]
                    Search the store by name (no login needed).
  info <appid-or-name> [--json] [--offline] [--country US] [--language english]
                    Show a game's store page info (no login needed online).
  install <appid-or-name> [options]   (aliases: download, update, repair)
                    Install or update a game. Resumable: re-run to resume.
                      --library <path>     Library folder (default: first library)
                      --platform windows|linux
                      --branch <name>      Depot branch (default: public)
                      --language <name>    Steam language name (default: english)
                      --skip-dlc <id,id>   DLC app ids to skip
                      --add-dlc <id,id>    DLC app ids to add on update
                      --max-workers <n>    Parallel chunk downloads (1-64)
                      --limit-kbps <n>     Download speed limit, KB/s (0 = none)
  verify <appid-or-name> [--json]
                    Check an installed game's files against its manifests.
  uninstall <appid-or-name> [-y]
                    Delete an installed game.
  files <appid-or-name> [--json | --hashlist]
                    List an installed game's manifest files (path, size, sha1).
  move <appid-or-name> <dest-library> [-y]
                    Move an installed game to another library folder.
  launch <appid-or-name> [--offline] [--no-cloud] [--skip-shaders]
                    [--accept-anti-cheat] [--keep-local | --keep-cloud]
                    [--proton <build>] [--dry-run]
                    [-- <game arguments>]
                    Launch an installed game and wait for it to exit.
                      --no-cloud           Skip the Steam Cloud check
                      --skip-shaders       Do not wait for shader compilation
                      --accept-anti-cheat  Launch anti-cheat games via the
                                           headless host without asking
                      --keep-local         On a cloud conflict keep this PC's saves
                      --keep-cloud         On a cloud conflict keep the cloud saves
                      --proton <build>     Proton build for this launch
                      --dry-run            Print the launch plan and exit
                      --set-defaults       Save the launch flags above as this
                                           game's defaults in vapor.toml and exit
                      --reset-defaults     Forget this game's saved defaults
  achievements <appid-or-name> [--json] [--language english]
                    List a game's achievements and your unlock status.
  activate <product-key>
                    Redeem a Steam product key on the signed-in account.
  cloud-list <appid-or-name> [--json]
                    List a game's Steam Cloud saves (installed games only).
  cloud-sync <appid-or-name> [--keep-local | --keep-cloud]
                    Sync a game's Steam Cloud saves now.
  cloud-delete <appid-or-name> <name>... [-y]
                    Delete saves from a game's Steam Cloud.
  workshop-sync <appid-or-name>
                    Download/update a game's subscribed Workshop items.
  workshop-subscribe <appid-or-name> <file-id>
  workshop-unsubscribe <appid-or-name> <file-id>
  friends [--json]              List friends, presence and what's playing.
  send <steamid-or-name> <text...>
                    Send a chat message (one-shot; waits for the echo).
  config [--json]               Show the vapor.toml path and contents.
  completions <bash|zsh>        Print shell completions to stdout.
  self-update [--check]         Update vapor itself from GitHub releases.

Game arguments are app ids, or names resolved against your library /
installed games (legendary-style): exact match first, then a unique
case-insensitive substring.

Exit codes: 0 ok, 1 error, 2 needs your decision (anti-cheat / cloud conflict),
130 interrupted (Ctrl-C; downloads are paused and resumable).
";

/// User defaults from `vapor.toml` (legendary's config file, vapor edition):
/// global defaults plus per-game launch defaults saved by
/// `launch --set-defaults`. Explicit flags always win over this file.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct VaporConfig {
    account: Option<String>,
    library: Option<String>,
    platform: Option<String>,
    language: Option<String>,
    branch: Option<String>,
    max_workers: Option<u32>,
    limit_kbps: Option<u64>,
    proton: Option<String>,
    #[serde(default)]
    apps: std::collections::BTreeMap<String, AppDefaults>,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct AppDefaults {
    proton: Option<String>,
    args: Option<String>,
    #[serde(default)]
    no_cloud: bool,
    #[serde(default)]
    offline: bool,
}

fn vapor_config_path() -> PathBuf {
    client::store::config_dir().join("vapor.toml")
}

fn load_vapor_config() -> VaporConfig {
    let path = vapor_config_path();
    match std::fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).unwrap_or_else(|e| {
            eprintln!("note: ignoring malformed {}: {e}", path.display());
            VaporConfig::default()
        }),
        Err(_) => VaporConfig::default(),
    }
}

fn save_vapor_config(cfg: &VaporConfig) -> Result<(), String> {
    let path = vapor_config_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let text = toml::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    std::fs::write(&path, text).map_err(|e| e.to_string())
}

#[derive(Clone, Default)]
struct Cfg {
    json: bool,
    yes: bool,
    debug: bool,
    account: Option<String>,
    config: VaporConfig,
}

impl Cfg {
    /// Human-readable line: stdout normally, stderr with --json.
    fn say(&self, msg: &str) {
        if self.json {
            eprintln!("{msg}");
        } else {
            println!("{msg}");
        }
    }
    fn confirm(&self, prompt: &str) -> bool {
        if self.yes {
            return true;
        }
        if self.json {
            return false; // machine mode never blocks; pass -y to proceed
        }
        eprint!("{prompt} [y/N] ");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        if std::io::stdin().lock().read_line(&mut line).is_err() {
            return false;
        }
        matches!(line.trim().to_lowercase().as_str(), "y" | "yes")
    }
}

// ---------------------------------------------------------------------------
// tiny argument parsing (the workspace has no clap; the desktop parses by hand)

#[derive(Default)]
struct Parsed {
    pos: Vec<String>,
    vals: HashMap<String, String>,
    bools: HashSet<String>,
    /// Everything after a bare `--` (game arguments for `launch`).
    tail: Vec<String>,
}

impl Parsed {
    fn get(&self, flag: &str) -> Option<&str> {
        self.vals.get(flag).map(String::as_str)
    }
    fn has(&self, flag: &str) -> bool {
        self.bools.contains(flag) || self.vals.contains_key(flag)
    }
    fn app_ref(&self) -> Result<AppRef, String> {
        let s = self.pos.first().ok_or("missing <appid-or-name>")?;
        Ok(parse_app_ref(s))
    }
}

/// `value_flags`: flags that take a value. Unknown flags are an error.
fn parse_rest(
    rest: &[String],
    value_flags: &[&str],
    bool_flags: &[&str],
) -> Result<Parsed, String> {
    let mut p = Parsed::default();
    let mut i = 0;
    while i < rest.len() {
        let tok = &rest[i];
        if tok == "--" {
            p.tail.extend(rest[i + 1..].iter().cloned());
            break;
        }
        if let Some(long) = tok.strip_prefix("--") {
            let (name, inline) = match long.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (long, None),
            };
            if bool_flags.contains(&name) {
                if inline.is_some() {
                    return Err(format!("--{name} takes no value"));
                }
                p.bools.insert(name.to_string());
            } else if value_flags.contains(&name) {
                let v = match inline {
                    Some(v) => v,
                    None => {
                        i += 1;
                        rest.get(i)
                            .cloned()
                            .ok_or_else(|| format!("--{name} needs a value"))?
                    }
                };
                p.vals.insert(name.to_string(), v);
            } else {
                return Err(format!("unknown option --{name}"));
            }
        } else if tok.starts_with('-')
            && tok.len() > 1
            && !tok[1..].chars().next().is_some_and(|c| c.is_ascii_digit())
        {
            // short flags: only -y is meaningful beyond the globals
            for c in tok[1..].chars() {
                match c {
                    'y' => {
                        p.bools.insert("yes".to_string());
                    }
                    _ => return Err(format!("unknown option -{c}")),
                }
            }
        } else {
            p.pos.push(tok.clone());
        }
        i += 1;
    }
    Ok(p)
}

fn parse_csv_u32(s: &str) -> Vec<u32> {
    s.split(',').filter_map(|t| t.trim().parse().ok()).collect()
}

fn fmt_bytes(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

fn fmt_playtime(minutes: Option<u64>) -> String {
    match minutes {
        Some(m) if m >= 60 => format!("{:.1}h", m as f64 / 60.0),
        Some(m) => format!("{m}m"),
        None => "-".to_string(),
    }
}

fn read_line_stdin() -> String {
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    line.trim().to_string()
}

/// Password prompt without echo on Unix terminals; plain line elsewhere
/// (pipes and scripts). Never echoes the secret we read.
fn read_password(prompt: &str) -> String {
    #[cfg(unix)]
    {
        use std::io::IsTerminal;
        eprint!("{prompt}");
        let _ = std::io::stderr().flush();
        if std::io::stdin().is_terminal() {
            unsafe {
                let fd = 0i32;
                let mut orig: libc::termios = std::mem::zeroed();
                if libc::tcgetattr(fd, &mut orig) == 0 {
                    let mut noecho = orig;
                    noecho.c_lflag &= !libc::ECHO;
                    libc::tcsetattr(fd, libc::TCSANOW, &noecho);
                    let mut line = String::new();
                    let r = std::io::stdin().lock().read_line(&mut line);
                    libc::tcsetattr(fd, libc::TCSANOW, &orig);
                    eprintln!();
                    if r.is_ok() {
                        return line.trim_end_matches(['\n', '\r']).to_string();
                    }
                }
            }
            String::new()
        } else {
            read_line_stdin()
        }
    }
    #[cfg(not(unix))]
    {
        eprint!("{prompt}");
        let _ = std::io::stderr().flush();
        read_line_stdin()
    }
}

/// Render a Steam QR-challenge URL as a scannable terminal QR code
/// (two terminal cells per module, ANSI background colours).
fn print_qr(url: &str) {
    if let Ok(code) = qrcode::QrCode::new(url.as_bytes()) {
        let n = code.width();
        let dark: Vec<bool> = code
            .to_colors()
            .into_iter()
            .map(|c| c == qrcode::Color::Dark)
            .collect();
        let quiet = 2usize;
        let total = n + quiet * 2;
        let mut out = String::new();
        for y in 0..total {
            for x in 0..total {
                let d = x >= quiet
                    && x < quiet + n
                    && y >= quiet
                    && y < quiet + n
                    && dark[(y - quiet) * n + (x - quiet)];
                out.push_str(if d { "\u{1b}[40m  " } else { "\u{1b}[47m  " });
            }
            out.push_str("\u{1b}[0m\n");
        }
        eprint!("{out}");
    }
    eprintln!("Scan the QR code with the Steam Mobile app (or open: {url})");
}

// ---------------------------------------------------------------------------
// Engine wrapper: spawns the client session and stashes the app list

struct Engine {
    client: Client,
    rx: tokio::sync::mpsc::UnboundedReceiver<Event>,
    apps: Option<Vec<OwnedApp>>,
}

enum Login {
    Saved(String),
    Password { account: String, password: String },
    Qr,
    Offline(String),
}

impl Engine {
    fn spawn(handle: &tokio::runtime::Handle) -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
        let sink: client::Sink = Arc::new(move |e: Event| {
            let _ = tx.send(e);
        });
        Self {
            client: Client::spawn(handle, sink),
            rx,
            apps: None,
        }
    }

    fn send(&self, cmd: Command) {
        self.client.send(cmd);
    }

    fn stash(&mut self, e: &Event) {
        if let Event::Apps(apps) = e {
            self.apps = Some(apps.clone());
        }
    }

    /// Drive a login to completion, answering Steam Guard / QR prompts on
    /// the terminal. Returns (steam_id, account name). The engine itself
    /// saves the refresh token to the OS credential store on success.
    async fn login(&mut self, mode: Login, timeout_secs: u64) -> Result<(u64, String), String> {
        match &mode {
            Login::Saved(a) => self.send(Command::LoginSaved { account: a.clone() }),
            Login::Password { account, password } => self.send(Command::LoginPassword {
                account: account.clone(),
                password: password.clone(),
            }),
            Login::Qr => self.send(Command::LoginQr),
            Login::Offline(a) => self.send(Command::StartOffline { account: a.clone() }),
        }
        let fut = async {
            loop {
                let Some(e) = self.rx.recv().await else {
                    return Err("client session ended during login".to_string());
                };
                self.stash(&e);
                match e {
                    Event::LoggedIn { steam_id, account } => return Ok((steam_id, account)),
                    Event::GuardRequired { guards } => {
                        eprintln!(
                            "Steam Guard needed ({guards:?}). Preferred: {:?}",
                            guards.first()
                        );
                        eprint!("Steam Guard code: ");
                        let _ = std::io::stderr().flush();
                        let code = read_line_stdin();
                        if code.is_empty() {
                            return Err("no Steam Guard code given".to_string());
                        }
                        self.send(Command::SubmitCode(code));
                    }
                    Event::GuardCodeRejected(m) => eprintln!("Steam Guard code rejected: {m}"),
                    Event::QrChallenge { url } => print_qr(&url),
                    Event::LoginFailed(m) => return Err(m),
                    Event::ConnectionError {
                        message,
                        offline_ready,
                        ..
                    } => {
                        let hint = if offline_ready {
                            " (a cached library exists: retry with --offline)"
                        } else {
                            ""
                        };
                        return Err(format!("{message}{hint}"));
                    }
                    Event::Error(m) => eprintln!("note: {m}"),
                    _ => {}
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(timeout_secs), fut)
            .await
            .map_err(|_| format!("timed out after {timeout_secs}s waiting for login"))?
    }

    async fn wait_apps(&mut self, timeout_secs: u64) -> Result<Vec<OwnedApp>, String> {
        if let Some(apps) = &self.apps {
            return Ok(apps.clone());
        }
        let fut = async {
            loop {
                let Some(e) = self.rx.recv().await else {
                    return Err("client session ended".to_string());
                };
                match e {
                    Event::Apps(apps) => {
                        self.apps = Some(apps.clone());
                        return Ok(apps);
                    }
                    Event::LoginFailed(m) => return Err(m),
                    other => self.stash(&other),
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(timeout_secs), fut)
            .await
            .map_err(|_| format!("timed out after {timeout_secs}s waiting for the app list"))?
    }

    /// Login with a saved account (or offline cache) and fetch the app list.
    async fn login_and_apps(
        &mut self,
        cfg: &Cfg,
        account: &str,
        offline: bool,
    ) -> Result<Vec<OwnedApp>, String> {
        let mode = if offline {
            Login::Offline(account.to_string())
        } else {
            Login::Saved(account.to_string())
        };
        let _ = cfg;
        self.login(mode, 90).await?;
        self.wait_apps(90).await
    }
}

fn resolve_account(cfg: &Cfg, explicit: Option<&str>) -> Result<String, String> {
    if let Some(a) = explicit.or(cfg.account.as_deref()) {
        return Ok(a.to_string());
    }
    if let Ok(a) = std::env::var("VAPOR_ACCOUNT").or_else(|_| std::env::var("AURORA_ACCOUNT")) {
        if !a.trim().is_empty() {
            return Ok(a);
        }
    }
    if let Some(a) = cfg.config.account.as_deref() {
        if !a.trim().is_empty() {
            return Ok(a.to_string());
        }
    }
    match client::store::load().into_iter().next() {
        Some(a) => Ok(a.account_name),
        None => Err("no saved account: run `vapor auth` first".to_string()),
    }
}

fn find_installed(games: &[InstalledGame], app_id: AppId) -> Option<&InstalledGame> {
    games.iter().find(|g| g.app_id == app_id)
}

/// A game reference as typed by the user: a numeric app id, or a name to
/// resolve against a game list (legendary takes names; vapor takes both).
#[derive(Clone, Debug)]
enum AppRef {
    Id(AppId),
    Name(String),
}

fn parse_app_ref(s: &str) -> AppRef {
    match s.trim().parse::<u32>() {
        Ok(id) => AppRef::Id(id),
        Err(_) => AppRef::Name(s.trim().to_string()),
    }
}

/// Resolve a reference against installed games: exact case-insensitive name
/// first, then a unique substring match.
fn resolve_in_games(input: &AppRef, games: &[InstalledGame]) -> Result<InstalledGame, String> {
    match input {
        AppRef::Id(id) => find_installed(games, *id)
            .cloned()
            .ok_or_else(|| format!("app {id} is not installed")),
        AppRef::Name(name) => {
            let lower = name.to_lowercase();
            let exact: Vec<&InstalledGame> = games
                .iter()
                .filter(|g| g.name.to_lowercase() == lower)
                .collect();
            let hits: Vec<&InstalledGame> = if exact.len() == 1 {
                exact
            } else {
                games
                    .iter()
                    .filter(|g| g.name.to_lowercase().contains(&lower))
                    .collect()
            };
            match hits.as_slice() {
                [g] => Ok((*g).clone()),
                [] => Err(format!("no installed game matches '{name}'")),
                many => Err(format!(
                    "'{name}' matches {} installed games ({}); use an app id",
                    many.len(),
                    many.iter()
                        .map(|g| format!("{} ({})", g.name, g.app_id))
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
            }
        }
    }
}

/// Resolve a reference against the owned-app list (after login).
fn resolve_in_apps(input: &AppRef, apps: &[OwnedApp]) -> Result<OwnedApp, String> {
    match input {
        AppRef::Id(id) => apps
            .iter()
            .find(|a| a.app_id == *id)
            .cloned()
            .ok_or_else(|| format!("app {id} is not in your library")),
        AppRef::Name(name) => {
            let lower = name.to_lowercase();
            let exact: Vec<&OwnedApp> = apps
                .iter()
                .filter(|a| a.name.to_lowercase() == lower)
                .collect();
            let hits: Vec<&OwnedApp> = if exact.len() == 1 {
                exact
            } else {
                apps.iter()
                    .filter(|a| a.name.to_lowercase().contains(&lower))
                    .collect()
            };
            match hits.as_slice() {
                [a] => Ok((*a).clone()),
                [] => Err(format!("no owned game matches '{name}'")),
                many => Err(format!(
                    "'{name}' matches {} owned games ({}); use an app id",
                    many.len(),
                    many.iter()
                        .map(|a| format!("{} ({})", a.name, a.app_id))
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
            }
        }
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn fmt_unix(secs: u64) -> String {
    // Days-since-epoch to YYYY-MM-DD without a date crate (good enough for logs).
    if secs == 0 {
        return "-".to_string();
    }
    let days = (secs / 86_400) as i64;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    // Howard Hinnant's civil_from_days.
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

// ---------------------------------------------------------------------------
// Commands. Each returns a process exit code.

async fn cmd_auth(cfg: &Cfg, rest: &[String]) -> i32 {
    let p = match parse_rest(
        rest,
        &["account"],
        &[
            "qr",
            "delete",
            "password-stdin",
            "import-token",
            "token-stdin",
        ],
    ) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}\nusage: vapor auth [--qr] [--delete] [--import-token] [account]");
            return 2;
        }
    };
    let account_arg = p
        .pos
        .first()
        .cloned()
        .or_else(|| p.get("account").map(str::to_string));

    if p.has("delete") {
        let account = match account_arg.or_else(|| {
            let saved = client::store::load();
            (saved.len() == 1).then(|| saved[0].account_name.clone())
        }) {
            Some(a) => a,
            None => {
                eprintln!("error: which account? `vapor auth --delete <account>`");
                return 1;
            }
        };
        // `store::remove` is exactly what the session does for
        // `Command::ForgetAccount` (keyring + fallback file + metadata);
        // no engine round-trip needed (it emits no event to wait for).
        client::store::remove(&account);
        cfg.say(&format!("Forgot saved account {account}"));
        return 0;
    }

    if p.has("import-token") {
        let Some(account) = account_arg.clone() else {
            eprintln!(
                "error: --import-token needs an account name\nusage: vapor auth --import-token <account>"
            );
            return 2;
        };
        let token = match std::env::var("VAPOR_REFRESH_TOKEN") {
            Ok(t) if !t.trim().is_empty() => t.trim().to_string(),
            _ if p.has("token-stdin") => read_line_stdin(),
            _ => {
                eprintln!("error: set VAPOR_REFRESH_TOKEN or pass --token-stdin");
                return 2;
            }
        };
        if token.is_empty() {
            eprintln!("error: empty token");
            return 2;
        }
        client::store::upsert(client::SavedAccount {
            account_name: account.clone(),
            steam_id: 0,
            persona_name: String::new(),
            avatar_hash: None,
            refresh_token: token,
            guard_data: None,
        });
        let mut engine = Engine::spawn(&tokio::runtime::Handle::current());
        return match engine.login(Login::Saved(account.clone()), 90).await {
            Ok((steam_id, name)) => {
                cfg.say(&format!("Logged in as {name} ({steam_id})"));
                0
            }
            Err(e) => {
                client::store::remove(&account);
                eprintln!("error: token login failed (entry rolled back): {e}");
                1
            }
        };
    }

    let mode = if p.has("qr") {
        Login::Qr
    } else {
        let account = match account_arg {
            Some(a) => a,
            None => {
                eprint!("Account name: ");
                let _ = std::io::stderr().flush();
                let a = read_line_stdin();
                if a.is_empty() {
                    eprintln!("error: no account name given");
                    return 1;
                }
                a
            }
        };
        let password = match std::env::var("VAPOR_PASSWORD")
            .or_else(|_| std::env::var("AURORA_CLI_PASSWORD"))
        {
            Ok(pw) if !pw.is_empty() => pw,
            _ if p.has("password-stdin") => read_line_stdin(),
            _ => read_password("Password: "),
        };
        if password.is_empty() {
            eprintln!("error: empty password ($VAPOR_PASSWORD or --password-stdin for scripts)");
            return 1;
        }
        Login::Password { account, password }
    };

    let mut engine = Engine::spawn(&tokio::runtime::Handle::current());
    match engine.login(mode, 300).await {
        Ok((steam_id, account)) => {
            cfg.say(&format!("Logged in as {account} ({steam_id})"));
            0
        }
        Err(e) => {
            eprintln!("error: login failed: {e}");
            1
        }
    }
}

async fn cmd_status(cfg: &Cfg, rest: &[String]) -> i32 {
    let p = match parse_rest(rest, &["account"], &["offline"]) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let saved = client::store::load();
    let mut logged_in: Option<serde_json::Value> = None;
    if !p.has("offline") && !saved.is_empty() {
        let account = match resolve_account(cfg, p.get("account")) {
            Ok(a) => a,
            Err(_) => String::new(),
        };
        if !account.is_empty() {
            let mut engine = Engine::spawn(&tokio::runtime::Handle::current());
            if let Ok((steam_id, name)) = engine.login(Login::Saved(account), 45).await {
                logged_in = Some(serde_json::json!({"account": name, "steam_id": steam_id}));
            }
        }
    }
    if cfg.json {
        println!(
            "{}",
            serde_json::json!({
                "accounts": saved.iter().map(|a| serde_json::json!({
                    "account": a.account_name, "steam_id": a.steam_id, "persona_name": a.persona_name
                })).collect::<Vec<_>>(),
                "logged_in": logged_in,
            })
        );
    } else {
        if saved.is_empty() {
            println!("No saved accounts. Run `vapor auth` to log in.");
        }
        for a in &saved {
            println!(
                "{} ({}){}",
                a.account_name,
                a.steam_id,
                if a.persona_name.is_empty() {
                    String::new()
                } else {
                    format!(" - {}", a.persona_name)
                }
            );
        }
        match &logged_in {
            Some(v) => println!(
                "Signed in as {} ({})",
                v["account"].as_str().unwrap_or("?"),
                v["steam_id"].as_u64().unwrap_or(0)
            ),
            None if p.has("offline") => println!("(offline; not signed in)"),
            None if !saved.is_empty() => eprintln!(
                "note: not signed in (login failed or timed out; accounts above are saved)"
            ),
            _ => {}
        }
    }
    0
}

/// Project a serialized record down to `keep` fields (slim JSON output).
fn slim_json<T: serde::Serialize>(value: &T, keep: &[&str]) -> serde_json::Value {
    let mut v = serde_json::to_value(value).unwrap_or(serde_json::Value::Null);
    if let serde_json::Value::Object(map) = &mut v {
        map.retain(|k, _| keep.iter().any(|field| field == k));
    }
    v
}

async fn cmd_list(cfg: &Cfg, rest: &[String]) -> i32 {
    let p = match parse_rest(rest, &["account"], &["offline", "include-dlc", "slim"]) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let account = match resolve_account(cfg, p.get("account")) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let mut engine = Engine::spawn(&tokio::runtime::Handle::current());
    let apps = match engine.login_and_apps(cfg, &account, p.has("offline")).await {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let mut shown: Vec<&OwnedApp> = apps
        .iter()
        .filter(|a| p.has("include-dlc") || a.kind != "dlc")
        .collect();
    shown.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    if cfg.json {
        if p.has("slim") {
            let list: Vec<serde_json::Value> = shown
                .iter()
                .map(|a| slim_json(a, &["app_id", "name", "kind"]))
                .collect();
            println!(
                "{}",
                serde_json::to_string_pretty(&list).unwrap_or_default()
            );
        } else {
            let list: Vec<&OwnedApp> = shown.clone();
            println!(
                "{}",
                serde_json::to_string_pretty(&list).unwrap_or_default()
            );
        }
    } else {
        for a in &shown {
            println!("{:>8}  {}  [{}]", a.app_id, a.name, a.kind);
        }
        println!("{} apps", shown.len());
    }
    0
}

fn cmd_list_installed(cfg: &Cfg, rest: &[String]) -> i32 {
    let p = match parse_rest(rest, &[], &["show-dirs", "slim"]) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    if !p.pos.is_empty() {
        eprintln!("error: list-installed takes no arguments");
        return 2;
    }
    let state = match local::load(None) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: could not read local Steam libraries: {e}");
            return 1;
        }
    };
    if cfg.json {
        if p.has("slim") {
            let list: Vec<serde_json::Value> = state
                .games
                .iter()
                .map(|g| slim_json(g, &["app_id", "name", "install_dir", "library"]))
                .collect();
            println!(
                "{}",
                serde_json::to_string_pretty(&list).unwrap_or_default()
            );
        } else {
            println!(
                "{}",
                serde_json::to_string_pretty(&state.games).unwrap_or_default()
            );
        }
        return 0;
    }
    for g in &state.games {
        let mut line = format!(
            "{:>8}  {}  {}  played {}  {:?}",
            g.app_id,
            g.name,
            fmt_bytes(g.size_on_disk),
            fmt_playtime(g.playtime_minutes),
            g.state
        );
        if p.has("show-dirs") {
            line.push_str(&format!("  {}", g.install_dir.display()));
        }
        println!("{line}");
    }
    println!(
        "{} installed (libraries: {})",
        state.games.len(),
        state.libraries.len()
    );
    0
}

async fn cmd_info(cfg: &Cfg, rest: &[String]) -> i32 {
    let p = match parse_rest(rest, &["country", "language"], &["offline"]) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let app_ref = match p.app_ref() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}\nusage: vapor info <appid-or-name>");
            return 2;
        }
    };
    let state_games = local::load(None).map(|s| s.games).unwrap_or_default();
    let mut installed: Option<InstalledGame> = None;
    let app_id: AppId = match &app_ref {
        AppRef::Id(id) => {
            installed = find_installed(&state_games, *id).cloned();
            *id
        }
        AppRef::Name(name) => match resolve_in_games(&app_ref, &state_games) {
            Ok(g) => {
                let id = g.app_id;
                installed = Some(g);
                id
            }
            Err(_) if p.has("offline") => {
                eprintln!("error: no installed game matches '{name}'");
                return 1;
            }
            Err(_) => {
                let client = store::StoreClient::new(
                    p.get("country").unwrap_or("US"),
                    p.get("language").unwrap_or("english"),
                );
                match client.search(name).await {
                    Ok(items) if !items.is_empty() => items[0].app_id,
                    _ => {
                        eprintln!("error: no game matches '{name}' locally or on the store");
                        return 1;
                    }
                }
            }
        },
    };

    if !p.has("offline") {
        let country = p.get("country").unwrap_or("US");
        let language = p.get("language").unwrap_or("english");
        let client = store::StoreClient::new(country, language);
        match client.details(app_id).await {
            Ok(d) => {
                if cfg.json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "app_id": d.app_id, "name": d.name, "kind": d.kind,
                            "developers": d.developers, "publishers": d.publishers,
                            "genres": d.genres, "categories": d.categories,
                            "release_date": d.release_date, "coming_soon": d.coming_soon,
                            "is_free": d.is_free, "price_text": d.price_text,
                            "metacritic": d.metacritic, "recommendations": d.recommendations,
                            "short_description": d.short_description,
                            "platforms": {"windows": d.platforms.0, "mac": d.platforms.1, "linux": d.platforms.2},
                            "dlc": d.dlc, "website": d.website,
                            "installed": installed.as_ref().map(|g| g.install_dir.display().to_string()),
                        })
                    );
                } else {
                    println!("{}", d.name);
                    println!("  app {} [{}]", d.app_id, d.kind);
                    if !d.developers.is_empty() {
                        println!("  Developers: {}", d.developers.join(", "));
                    }
                    if !d.publishers.is_empty() {
                        println!("  Publishers: {}", d.publishers.join(", "));
                    }
                    println!(
                        "  Released: {}{}",
                        d.release_date,
                        if d.coming_soon { " (coming soon)" } else { "" }
                    );
                    match &d.price_text {
                        Some(t) => println!("  Price: {t}"),
                        None if d.is_free => println!("  Price: Free"),
                        _ => {}
                    }
                    if !d.genres.is_empty() {
                        println!("  Genres: {}", d.genres.join(", "));
                    }
                    if !d.short_description.is_empty() {
                        let short: String = d.short_description.chars().take(200).collect();
                        println!("  {short}");
                    }
                    if !d.dlc.is_empty() {
                        println!("  DLC apps: {} listed on the store page;", d.dlc.len());
                    }
                    if let Some(g) = &installed {
                        println!(
                            "  Installed at {} ({})",
                            g.install_dir.display(),
                            fmt_bytes(g.size_on_disk)
                        );
                    }
                }
                return 0;
            }
            Err(e) => {
                eprintln!("note: store lookup failed: {e}");
            }
        }
    }
    match installed {
        Some(g) => {
            if cfg.json {
                println!("{}", serde_json::to_string(&g).unwrap_or_default());
            } else {
                println!(
                    "{} ({}), installed at {}",
                    g.name,
                    g.app_id,
                    g.install_dir.display()
                );
                println!(
                    "  size {}  played {}  state {:?}",
                    fmt_bytes(g.size_on_disk),
                    fmt_playtime(g.playtime_minutes),
                    g.state
                );
            }
            0
        }
        None => {
            eprintln!(
                "error: app {app_id} not found{}",
                if p.has("offline") {
                    " locally"
                } else {
                    " on the store"
                }
            );
            1
        }
    }
}

fn local_state() -> Option<local::LocalState> {
    local::load(None).ok()
}

fn print_progress_download(s: &model::DownloadStatus) {
    let pct = if s.disk_total > 0 {
        s.disk_done as f64 * 100.0 / s.disk_total as f64
    } else {
        0.0
    };
    eprint!(
        "\r{:?} {:>5.1}%  {} / {}  @ {}/s   ",
        s.phase,
        pct,
        fmt_bytes(s.downloaded),
        fmt_bytes(s.download_total),
        fmt_bytes(s.speed)
    );
    let _ = std::io::stderr().flush();
}

/// Register an install target library (best-effort).
///
/// Mirrors what `move` does for its destination: without this the game
/// stays invisible to list-installed/launch. A failure warns on stderr
/// but must not block the download itself.
fn register_library(library: &std::path::Path) {
    if let Err(e) = local::add_library(library) {
        eprintln!("warning: could not register library {}: {e}", library.display());
    }
}

async fn cmd_install(cfg: &Cfg, rest: &[String]) -> i32 {
    let p = match parse_rest(
        rest,
        &[
            "account",
            "library",
            "platform",
            "branch",
            "language",
            "skip-dlc",
            "add-dlc",
            "max-workers",
            "limit-kbps",
        ],
        &[],
    ) {
        Ok(p) => p,
        Err(e) => {
            eprintln!(
                "error: {e}\nusage: vapor install <appid> [--library <path>] [--platform windows|linux] [-y]"
            );
            return 2;
        }
    };
    let app_ref = match p.app_ref() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let account = match resolve_account(cfg, p.get("account")) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let platform = p
        .get("platform")
        .or(cfg.config.platform.as_deref())
        .unwrap_or("")
        .to_string();
    if !platform.is_empty() && platform != "windows" && platform != "linux" && platform != "macos" {
        eprintln!("error: --platform must be windows or linux");
        return 2;
    }
    let state = local_state();
    let library: PathBuf = match p.get("library").or(cfg.config.library.as_deref()) {
        Some(l) => PathBuf::from(l),
        None => state
            .as_ref()
            .and_then(|s| s.libraries.first().cloned())
            .or_else(|| state.as_ref().map(|s| s.steam_root.clone()))
            .or_else(local::own_root)
            .unwrap_or_else(|| PathBuf::from(".")),
    };
    let steam_root: PathBuf = state
        .as_ref()
        .map(|s| {
            if s.steam_root.as_os_str().is_empty() {
                library.clone()
            } else {
                s.steam_root.clone()
            }
        })
        .unwrap_or_else(|| library.clone());
    let mut engine = Engine::spawn(&tokio::runtime::Handle::current());
    let apps = match engine.login_and_apps(cfg, &account, false).await {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let app = match resolve_in_apps(&app_ref, &apps) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e} (signed in as {account})");
            return 1;
        }
    };
    let app_id = app.app_id;
    let installed_game = state
        .as_ref()
        .and_then(|s| find_installed(&s.games, app_id).cloned());
    let req = client::download::InstallRequest {
        app_id,
        library: library.clone(),
        steam_root: steam_root.clone(),
        branch: p
            .get("branch")
            .or(cfg.config.branch.as_deref())
            .unwrap_or("public")
            .to_string(),
        language: p
            .get("language")
            .or(cfg.config.language.as_deref())
            .unwrap_or("english")
            .to_string(),
        skip_dlc: p.get("skip-dlc").map(parse_csv_u32).unwrap_or_default(),
        add_dlc: p.get("add-dlc").map(parse_csv_u32).unwrap_or_default(),
        platform,
    };
    // Estimate the download size from the depots this install would pick.
    let owned: HashSet<AppId> = apps.iter().map(|a| a.app_id).collect();
    let installed_depots: HashSet<u32> = installed_game
        .as_ref()
        .map(|g| {
            local::manage::installed_depots(g)
                .into_iter()
                .map(|d| d.depot)
                .collect()
        })
        .unwrap_or_default();
    let size: u64 = client::download::pick_depots(&app, &owned, &req, &installed_depots)
        .iter()
        .filter_map(|d| d.manifest(&req.branch))
        .map(|m| m.1)
        .sum();
    cfg.say(&format!(
        "Installing {} ({}) - about {} into {}",
        app.name,
        app_id,
        fmt_bytes(size),
        library.display()
    ));
    if !cfg.yes && (cfg.json || !cfg.confirm("Proceed")) {
        eprintln!("Aborted (pass -y to skip this prompt).");
        return 2;
    }
    let limit_kbps: Option<u64> = p
        .get("limit-kbps")
        .and_then(|v| v.parse().ok())
        .or(cfg.config.limit_kbps);
    let max_workers: Option<u32> = p
        .get("max-workers")
        .and_then(|v| v.parse().ok())
        .or(cfg.config.max_workers);
    if limit_kbps.is_some() || max_workers.is_some() {
        engine.send(Command::DownloadLimits {
            limit_kbps: limit_kbps.unwrap_or(0),
            concurrency: max_workers.unwrap_or(8).clamp(1, 64),
        });
    }
    register_library(&library);
    engine.send(Command::Install(req));

    loop {
        tokio::select! {
            biased;
            _ = tokio::signal::ctrl_c() => {
                engine.send(Command::PauseDownload { app_id });
                eprintln!("\nDownload paused; the queue is saved - re-run `install {app_id}` to resume.");
                return 130;
            }
            next = engine.rx.recv() => {
                let Some(e) = next else {
                    eprintln!("\nerror: client session ended during download");
                    return 1;
                };
                engine.stash(&e);
                match e {
                    Event::Download(s) if s.app_id == app_id => print_progress_download(&s),
                    Event::DownloadFinished { app_id: done, result } if done == app_id => {
                        eprintln!();
                        return match result {
                            Ok(msg) => {
                                if cfg.json {
                                    println!("{}", serde_json::json!({"app_id": app_id, "status": "ok", "message": msg}));
                                } else {
                                    println!("Installed {}: {msg}", app.name);
                                }
                                0
                            }
                            Err(msg) => {
                                if cfg.json {
                                    println!("{}", serde_json::json!({"app_id": app_id, "status": "error", "error": msg}));
                                } else {
                                    eprintln!("error: download failed: {msg}");
                                }
                                1
                            }
                        };
                    }
                    Event::LoginFailed(m) => {
                        eprintln!("\nerror: {m}");
                        return 1;
                    }
                    Event::Error(m) => eprintln!("note: {m}"),
                    _ => {}
                }
            }
        }
    }
}

/// Run a blocking local job (verify / uninstall) with a live progress line.
async fn run_local_job<F, R>(label: &str, progress: Arc<local::manage::Progress>, job: F) -> R
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let handle = tokio::task::spawn_blocking(job);
    let mut last_print = Instant::now();
    loop {
        if handle.is_finished() {
            break;
        }
        tokio::select! {
            biased;
            _ = tokio::signal::ctrl_c() => {
                progress.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                eprintln!("\nCancelling {label}...");
            }
            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
        }
        if last_print.elapsed() >= Duration::from_millis(250) {
            last_print = Instant::now();
            eprint!("\r{label}: {:>5.1}%   ", progress.fraction() * 100.0);
            let _ = std::io::stderr().flush();
        }
    }
    eprintln!();
    handle.await.expect("local job panicked")
}

async fn cmd_verify(cfg: &Cfg, rest: &[String]) -> i32 {
    let p = match parse_rest(rest, &[], &[]) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let app_ref = match p.app_ref() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let Some(state) = local_state() else {
        eprintln!("error: no local Steam libraries found");
        return 1;
    };
    let game = match resolve_in_games(&app_ref, &state.games) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let app_id = game.app_id;
    let steam_root = state.steam_root.clone();
    let progress = Arc::new(local::manage::Progress::default());
    let prog = progress.clone();
    let report = run_local_job("Verifying", progress, move || {
        local::manage::verify(&steam_root, &game, &prog)
    })
    .await;
    if cfg.json {
        println!(
            "{}",
            serde_json::json!({
                "app_id": app_id, "files": report.files, "ok": report.ok,
                "missing": report.missing, "corrupt": report.corrupt,
                "unchecked_depots": report.unchecked_depots, "healthy": report.healthy(),
                "cancelled": report.cancelled,
            })
        );
    } else {
        println!(
            "{} files: {} ok, {} missing, {} corrupt, {} unchecked depots",
            report.files,
            report.ok,
            report.missing.len(),
            report.corrupt.len(),
            report.unchecked_depots.len()
        );
        for f in report.missing.iter().take(10) {
            println!("  missing: {f}");
        }
        if report.missing.len() > 10 {
            println!("  ... and {} more", report.missing.len() - 10);
        }
        for f in report.corrupt.iter().take(10) {
            println!("  corrupt: {f}");
        }
        if report.cancelled {
            println!("Verification cancelled.");
        }
    }
    if report.healthy() && !report.cancelled {
        0
    } else {
        1
    }
}

async fn cmd_uninstall(cfg: &Cfg, rest: &[String]) -> i32 {
    let p = match parse_rest(rest, &[], &[]) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let app_ref = match p.app_ref() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let Some(state) = local_state() else {
        eprintln!("error: no local Steam libraries found");
        return 1;
    };
    let game = match resolve_in_games(&app_ref, &state.games) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let app_id = game.app_id;
    cfg.say(&format!(
        "Uninstall {} ({}) - {} at {}",
        game.name,
        app_id,
        fmt_bytes(game.size_on_disk),
        game.install_dir.display()
    ));
    if !cfg.yes && (cfg.json || !cfg.confirm("Delete these files")) {
        eprintln!("Aborted (pass -y to confirm).");
        return 2;
    }
    let progress = Arc::new(local::manage::Progress::default());
    let prog = progress.clone();
    match run_local_job("Uninstalling", progress, move || {
        local::manage::uninstall_with(&game, &prog)
    })
    .await
    {
        Ok(()) => {
            cfg.say("Uninstalled.");
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

async fn cmd_launch(cfg: &Cfg, rest: &[String]) -> i32 {
    let p = match parse_rest(
        rest,
        &["account", "proton"],
        &[
            "offline",
            "no-cloud",
            "skip-shaders",
            "accept-anti-cheat",
            "keep-local",
            "keep-cloud",
            "dry-run",
            "set-defaults",
            "reset-defaults",
        ],
    ) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}\nusage: vapor launch <appid-or-name> [options] [-- <game args>]");
            return 2;
        }
    };
    if p.has("keep-local") && p.has("keep-cloud") {
        eprintln!("error: --keep-local and --keep-cloud are mutually exclusive");
        return 2;
    }
    let app_ref = match p.app_ref() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let Some(state) = local_state() else {
        eprintln!("error: no local Steam libraries found");
        return 1;
    };
    let game = match resolve_in_games(&app_ref, &state.games) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let app_id = game.app_id;
    // Per-game launch defaults from vapor.toml (see `launch --set-defaults`).
    let app_defaults = cfg.config.apps.get(&app_id.to_string()).cloned();
    if p.has("set-defaults") || p.has("reset-defaults") {
        let mut conf = cfg.config.clone();
        if p.has("reset-defaults") {
            conf.apps.remove(&app_id.to_string());
            return match save_vapor_config(&conf) {
                Ok(()) => {
                    cfg.say(&format!(
                        "Cleared launch defaults for {} ({app_id})",
                        game.name
                    ));
                    0
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
            };
        }
        conf.apps.insert(
            app_id.to_string(),
            AppDefaults {
                proton: p.get("proton").map(|s| s.to_string()),
                args: if p.tail.is_empty() {
                    None
                } else {
                    Some(p.tail.join(" "))
                },
                no_cloud: p.has("no-cloud"),
                offline: p.has("offline"),
            },
        );
        return match save_vapor_config(&conf) {
            Ok(()) => {
                cfg.say(&format!(
                    "Saved launch defaults for {} ({app_id}) in {}",
                    game.name,
                    vapor_config_path().display()
                ));
                0
            }
            Err(e) => {
                eprintln!("error: {e}");
                1
            }
        };
    }
    let skip_cloud = p.has("no-cloud") || app_defaults.as_ref().is_some_and(|d| d.no_cloud);
    let account = match resolve_account(cfg, p.get("account")) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let args = if !p.tail.is_empty() {
        LaunchArgs::user(p.tail.join(" "))
    } else if let Some(saved) = app_defaults
        .as_ref()
        .and_then(|d| d.args.as_deref())
        .filter(|s| !s.is_empty())
    {
        LaunchArgs::user(saved)
    } else {
        LaunchArgs::default()
    };
    let install_dir = game.install_dir.clone();
    let offline = p.has("offline") || app_defaults.as_ref().is_some_and(|d| d.offline);

    let mut engine = Engine::spawn(&tokio::runtime::Handle::current());
    let mode = if offline {
        Login::Offline(account.clone())
    } else {
        Login::Saved(account.clone())
    };
    if let Err(e) = engine.login(mode, 90).await {
        eprintln!("error: {e}");
        return 1;
    }
    // The session needs the app in its list before it can launch it.
    let owned_app = match engine.wait_apps(90).await {
        Ok(apps) => match apps.into_iter().find(|a| a.app_id == app_id) {
            Some(a) => a,
            None => {
                eprintln!("error: app {app_id} is not in {account}'s library");
                return 1;
            }
        },
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    let proton_flag = p
        .get("proton")
        .or_else(|| app_defaults.as_ref().and_then(|d| d.proton.as_deref()))
        .or(cfg.config.proton.as_deref());
    if let Some(proton) = proton_flag {
        if proton == "default" {
            client::set_app_proton(app_id, None);
        } else {
            let builds = client::proton_builds();
            if !builds.is_empty() && !builds.iter().any(|(name, _)| name == proton) {
                eprintln!(
                    "error: unknown Proton build '{proton}'. Available: {}",
                    builds
                        .iter()
                        .map(|(n, _)| n.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                return 2;
            }
            client::set_app_proton(app_id, Some(proton.to_string()));
        }
    }

    if p.has("dry-run") {
        let mode = client::launch_mode(&owned_app, &install_dir);
        let proton = client::app_proton(app_id).or_else(|| client::default_proton(app_id));
        if cfg.json {
            println!(
                "{}",
                serde_json::json!({
                    "app_id": app_id, "name": game.name, "install_dir": install_dir.display().to_string(),
                    "mode": format!("{mode:?}"), "proton": proton,
                    "user_args": args.user, "connect": args.connect,
                    "offline": offline, "skip_cloud": skip_cloud,
                })
            );
        } else {
            println!("{} ({})", game.name, app_id);
            println!("  install dir: {}", install_dir.display());
            println!("  launch mode: {mode:?}");
            println!("  proton: {}", proton.as_deref().unwrap_or("(default)"));
            if !args.user.is_empty() {
                println!("  args: {}", args.user);
            }
            println!(
                "  cloud: {}",
                if skip_cloud {
                    "skipped"
                } else {
                    "checked before launch"
                }
            );
        }
        return 0;
    }

    let launch = |engine: &Engine, args: LaunchArgs, without_cloud: bool| {
        engine.send(if without_cloud {
            Command::LaunchWithoutCloud {
                app_id,
                install_dir: install_dir.clone(),
                args,
            }
        } else {
            Command::Launch {
                app_id,
                install_dir: install_dir.clone(),
                args,
            }
        });
    };
    launch(&engine, args.clone(), skip_cloud);

    let mut skip_sent = false;
    let mut relaunched = false;
    let mut last_shader_print = Instant::now();
    loop {
        tokio::select! {
            biased;
            _ = tokio::signal::ctrl_c() => {
                engine.send(Command::StopGame { app_id });
                eprintln!("\nStopping game...");
                return 130;
            }
            next = engine.rx.recv() => {
                let Some(e) = next else {
                    eprintln!("error: client session ended");
                    return 1;
                };
                engine.stash(&e);
                match e {
                    Event::GameLaunching { app_id: id } if id == app_id => eprintln!("Launching..."),
                    Event::AntiCheatWarning { app_id: id, args: wargs, skip_cloud, .. } if id == app_id => {
                        if p.has("accept-anti-cheat") {
                            eprintln!("Anti-cheat game via the headless host (--accept-anti-cheat given).");
                            client::acknowledge_anti_cheat(app_id);
                            launch(&engine, wargs, skip_cloud);
                        } else {
                            eprintln!("error: this is an anti-cheat game; launching through the headless Steam host can fail or, rarely, get you kicked/banned from that game. Re-run with --accept-anti-cheat to proceed.");
                            return 2;
                        }
                    }
                    Event::ShaderCompile { app_id: id, done, total } if id == app_id => {
                        if p.has("skip-shaders") {
                            if !skip_sent {
                                skip_sent = true;
                                engine.send(Command::SkipShaderCompile { app_id });
                                eprintln!("Skipping shader compilation (--skip-shaders).");
                            }
                        } else if last_shader_print.elapsed() >= Duration::from_millis(500) {
                            last_shader_print = Instant::now();
                            eprint!("\rCompiling shaders: {done}/{total}   ");
                            let _ = std::io::stderr().flush();
                        }
                    }
                    Event::ShaderCompileDone { app_id: id } if id == app_id => eprintln!("\nShader compilation finished."),
                    Event::InstallScript { app_id: id, step } if id == app_id => {
                        match step {
                            Some(s) => eprintln!("Install script: {s}"),
                            None => eprintln!("Install script done."),
                        }
                    }
                    Event::CloudSyncing { app_id: id } if id == app_id => eprintln!("Syncing Steam Cloud saves..."),
                    Event::CloudReport { report, held_launch } if report.app_id == app_id => {
                        eprintln!("Cloud: {} downloaded, {} uploaded, {} up to date.", report.downloaded, report.uploaded, report.up_to_date);
                        if let Some(held) = held_launch {
                            for c in &report.conflicts {
                                eprintln!("  conflict: {} (local {} B, cloud {} B)", c.name, c.local_size, c.cloud_size);
                            }
                            let names: Vec<String> = report.conflicts.iter().map(|c| c.name.clone()).collect();
                            if p.has("keep-local") {
                                eprintln!("Keeping this PC's saves for the conflicting files.");
                                engine.send(Command::CloudSync { app_id, install_dir: install_dir.clone(), mode: client::cloud::Mode::Sync, keep_local: names, keep_cloud: vec![], then_launch: Some(held) });
                            } else if p.has("keep-cloud") {
                                eprintln!("Keeping the cloud saves for the conflicting files.");
                                engine.send(Command::CloudSync { app_id, install_dir: install_dir.clone(), mode: client::cloud::Mode::Sync, keep_local: vec![], keep_cloud: names, then_launch: Some(held) });
                            } else {
                                eprintln!("error: cloud save conflicts held the launch. Re-run with --keep-local, --keep-cloud, or --no-cloud.");
                                return 2;
                            }
                        }
                    }
                    Event::GameStarted { app_id: id } if id == app_id => {
                        eprintln!("Running.");
                        if cfg.json {
                            println!("{}", serde_json::json!({"app_id": app_id, "status": "running"}));
                        }
                    }
                    Event::RelaunchForSteamDrm { app_id: id } if id == app_id => {
                        eprintln!("Steam DRM refused the built-in steamclient; relaunching through Valve's engine.");
                        if !relaunched {
                            relaunched = true;
                            launch(&engine, args.clone(), skip_cloud);
                        }
                    }
                    Event::GameStopped { app_id: id } if id == app_id => {
                        eprintln!("Game stopped.");
                        return 0;
                    }
                    Event::Error(m) => eprintln!("note: {m}"),
                    _ => {}
                }
            }
        }
    }
}

async fn cmd_achievements(cfg: &Cfg, rest: &[String]) -> i32 {
    let p = match parse_rest(rest, &["account", "language"], &[]) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let app_ref = match p.app_ref() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}\nusage: vapor achievements <appid-or-name>");
            return 2;
        }
    };
    let account = match resolve_account(cfg, p.get("account")) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let mut engine = Engine::spawn(&tokio::runtime::Handle::current());
    let apps = match engine.login_and_apps(cfg, &account, false).await {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let app = match resolve_in_apps(&app_ref, &apps) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let language = p.get("language").unwrap_or("english").to_string();
    engine.send(Command::LoadAchievements {
        app_id: app.app_id,
        language,
    });
    let fut = async {
        loop {
            let Some(e) = engine.rx.recv().await else {
                return Err("client session ended".to_string());
            };
            engine.stash(&e);
            match e {
                Event::Achievements { app_id, result } if app_id == app.app_id => {
                    return Ok(result);
                }
                Event::LoginFailed(m) => return Err(m),
                _ => {}
            }
        }
    };
    let achievements = match tokio::time::timeout(Duration::from_secs(60), fut).await {
        Ok(Ok(Ok(list))) => list,
        Ok(Ok(Err(e))) => {
            eprintln!("error: {e}");
            return 1;
        }
        Ok(Err(e)) => {
            eprintln!("error: {e}");
            return 1;
        }
        Err(_) => {
            eprintln!("error: timed out waiting for achievements");
            return 1;
        }
    };
    let unlocked = achievements.iter().filter(|a| a.unlocked).count();
    if cfg.json {
        println!(
            "{}",
            serde_json::json!({
                "app_id": app.app_id, "name": app.name,
                "unlocked": unlocked, "total": achievements.len(),
                "achievements": achievements.iter().map(|a| serde_json::json!({
                    "name": a.name, "description": a.description, "hidden": a.hidden,
                    "unlocked": a.unlocked, "unlock_time": a.unlock_time,
                    "global_percent": a.global_percent,
                })).collect::<Vec<_>>(),
            })
        );
    } else {
        println!(
            "{}: {unlocked}/{} achievements unlocked",
            app.name,
            achievements.len()
        );
        for a in &achievements {
            let mark = if a.unlocked { "[x]" } else { "[ ]" };
            let hidden = a.hidden && !a.unlocked;
            let name = if hidden {
                "(hidden achievement)".to_string()
            } else {
                a.name.clone()
            };
            let desc = if hidden || a.description.is_empty() {
                String::new()
            } else {
                format!(" - {}", a.description)
            };
            println!("{mark} {name}{desc} ({:.1}% of players)", a.global_percent);
        }
    }
    0
}

async fn cmd_activate(cfg: &Cfg, rest: &[String]) -> i32 {
    let p = match parse_rest(rest, &["account"], &[]) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let Some(key) = p.pos.first() else {
        eprintln!("error: missing <product-key>\nusage: vapor activate <product-key>");
        return 2;
    };
    let account = match resolve_account(cfg, p.get("account")) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let mut engine = Engine::spawn(&tokio::runtime::Handle::current());
    if let Err(e) = engine.login(Login::Saved(account), 90).await {
        eprintln!("error: {e}");
        return 1;
    }
    engine.send(Command::ActivateKey { key: key.clone() });
    let fut = async {
        loop {
            let Some(e) = engine.rx.recv().await else {
                return Err("client session ended".to_string());
            };
            engine.stash(&e);
            match e {
                Event::KeyActivated(result) => return Ok(result),
                Event::LoginFailed(m) => return Err(m),
                _ => {}
            }
        }
    };
    match tokio::time::timeout(Duration::from_secs(60), fut).await {
        Ok(Ok(Ok(items))) => {
            if cfg.json {
                println!("{}", serde_json::json!({"activated": items}));
            } else {
                cfg.say(&format!("Activated: {}", items.join(", ")));
            }
            0
        }
        Ok(Ok(Err(m))) => {
            eprintln!("error: activation failed: {m}");
            1
        }
        Ok(Err(e)) => {
            eprintln!("error: {e}");
            1
        }
        Err(_) => {
            eprintln!("error: timed out waiting for activation");
            1
        }
    }
}

async fn cmd_files(cfg: &Cfg, rest: &[String]) -> i32 {
    let p = match parse_rest(rest, &[], &["hashlist"]) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let app_ref = match p.app_ref() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}\nusage: vapor files <appid-or-name>");
            return 2;
        }
    };
    let Some(state) = local_state() else {
        eprintln!("error: no local Steam libraries found");
        return 1;
    };
    let game = match resolve_in_games(&app_ref, &state.games) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let mut entries: Vec<local::manage::FileEntry> = Vec::new();
    let mut unchecked: Vec<u32> = Vec::new();
    for d in local::manage::installed_depots(&game) {
        let path = state
            .steam_root
            .join("depotcache")
            .join(format!("{}_{}.manifest", d.depot, d.manifest));
        match std::fs::read(&path)
            .ok()
            .and_then(|b| local::manage::read_manifest(&b).ok())
            .flatten()
        {
            Some(mut files) => entries.append(&mut files),
            None => unchecked.push(d.depot),
        }
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    entries.dedup_by(|a, b| a.path == b.path);
    if entries.is_empty() {
        eprintln!(
            "error: no manifests on disk for {} ({unchecked:?} unchecked) - run `vapor install {}` first",
            game.name, game.app_id
        );
        return 1;
    }
    if p.has("hashlist") {
        for f in &entries {
            println!("{}  {}", hex_lower(&f.sha1), f.path);
        }
        return 0;
    }
    if cfg.json {
        println!(
            "{}",
            serde_json::json!({
                "app_id": game.app_id, "name": game.name,
                "files": entries.iter().map(|f| serde_json::json!({
                    "path": f.path, "size": f.size, "sha1": hex_lower(&f.sha1),
                })).collect::<Vec<_>>(),
                "unchecked_depots": unchecked,
            })
        );
        return 0;
    }
    let total: u64 = entries.iter().map(|f| f.size).sum();
    for f in &entries {
        println!("{}\t{}", f.path, fmt_bytes(f.size));
    }
    println!(
        "{} files, {} total{}",
        entries.len(),
        fmt_bytes(total),
        if unchecked.is_empty() {
            String::new()
        } else {
            format!(" ({} depots unchecked: {unchecked:?})", unchecked.len())
        }
    );
    0
}

async fn cmd_move(cfg: &Cfg, rest: &[String]) -> i32 {
    let p = match parse_rest(rest, &["account"], &[]) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let app_ref = match p.app_ref() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}\nusage: vapor move <appid-or-name> <dest-library>");
            return 2;
        }
    };
    let Some(dest) = p.pos.get(1) else {
        eprintln!(
            "error: missing <dest-library>\nusage: vapor move <appid-or-name> <dest-library>"
        );
        return 2;
    };
    let dest = PathBuf::from(dest);
    let Some(state) = local_state() else {
        eprintln!("error: no local Steam libraries found");
        return 1;
    };
    let game = match resolve_in_games(&app_ref, &state.games) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    if dest == game.library {
        eprintln!("error: {} is already in {}", game.name, dest.display());
        return 1;
    }
    if let Err(e) = local::add_library(&dest) {
        eprintln!("error: could not create library {}: {e}", dest.display());
        return 1;
    }
    let app_id = game.app_id;
    cfg.say(&format!(
        "Move {} ({}) - {} from {} to {}",
        game.name,
        app_id,
        fmt_bytes(game.size_on_disk),
        game.library.display(),
        dest.display()
    ));
    if !cfg.yes && (cfg.json || !cfg.confirm("Move game")) {
        eprintln!("Aborted (pass -y to confirm).");
        return 2;
    }
    let account = match resolve_account(cfg, p.get("account")) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let mut engine = Engine::spawn(&tokio::runtime::Handle::current());
    if let Err(e) = engine.login(Login::Saved(account), 90).await {
        eprintln!("error: {e}");
        return 1;
    }
    engine.send(Command::MoveGame {
        game: game.clone(),
        dest_library: dest.clone(),
    });
    loop {
        tokio::select! {
            biased;
            _ = tokio::signal::ctrl_c() => {
                engine.send(Command::CancelMove { app_id });
                eprintln!("\nMove cancelled.");
                return 130;
            }
            next = engine.rx.recv() => {
                let Some(e) = next else {
                    eprintln!("error: client session ended during move");
                    return 1;
                };
                engine.stash(&e);
                match e {
                    Event::MoveProgress { app_id: id, done_bytes, total_bytes } if id == app_id => {
                        let pct = if total_bytes > 0 { done_bytes as f64 * 100.0 / total_bytes as f64 } else { 0.0 };
                        eprint!("\rMoving: {pct:>5.1}%   ");
                        let _ = std::io::stderr().flush();
                    }
                    Event::MoveFinished { app_id: id, result } if id == app_id => {
                        eprintln!();
                        return match result {
                            Ok(rep) => {
                                if cfg.json {
                                    println!("{}", serde_json::json!({
                                        "app_id": app_id, "from_library": rep.from_library.display().to_string(),
                                        "to_library": rep.to_library.display().to_string(),
                                        "new_install_dir": rep.new_install_dir.display().to_string(),
                                        "bytes_moved": rep.bytes_moved, "files_moved": rep.files_moved,
                                    }));
                                } else {
                                    println!("Moved {} to {}", game.name, rep.new_install_dir.display());
                                }
                                0
                            }
                            Err(m) => {
                                eprintln!("error: move failed: {m}");
                                1
                            }
                        };
                    }
                    Event::LoginFailed(m) => {
                        eprintln!("error: {m}");
                        return 1;
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn next_cloud_report(
    engine: &mut Engine,
    app_id: AppId,
    timeout_secs: u64,
) -> Result<model::CloudReport, String> {
    let fut = async {
        loop {
            let Some(e) = engine.rx.recv().await else {
                return Err("client session ended".to_string());
            };
            engine.stash(&e);
            match e {
                Event::CloudReport { report, .. } if report.app_id == app_id => return Ok(report),
                Event::LoginFailed(m) => return Err(m),
                _ => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(timeout_secs), fut)
        .await
        .map_err(|_| format!("timed out after {timeout_secs}s waiting for the cloud report"))?
}

fn print_cloud_report(cfg: &Cfg, report: &model::CloudReport, list_files: bool) {
    if cfg.json {
        println!(
            "{}",
            serde_json::json!({
                "app_id": report.app_id,
                "downloaded": report.downloaded, "uploaded": report.uploaded, "up_to_date": report.up_to_date,
                "cloud_files": report.cloud_files, "cloud_bytes": report.cloud_bytes, "quota_bytes": report.quota_bytes,
                "files": report.files.iter().map(|f| serde_json::json!({
                    "name": f.name, "raw": f.raw, "size": f.size, "time": f.time,
                })).collect::<Vec<_>>(),
                "conflicts": report.conflicts.iter().map(|c| serde_json::json!({
                    "name": c.name, "local_size": c.local_size, "cloud_size": c.cloud_size,
                    "local_time": c.local_time, "cloud_time": c.cloud_time,
                })).collect::<Vec<_>>(),
                "errors": report.errors,
            })
        );
        return;
    }
    println!(
        "Cloud: {} downloaded, {} uploaded, {} up to date ({} files, {} of {})",
        report.downloaded,
        report.uploaded,
        report.up_to_date,
        report.cloud_files,
        fmt_bytes(report.cloud_bytes),
        fmt_bytes(report.quota_bytes)
    );
    if list_files {
        for f in &report.files {
            println!("  {}  {}  {}", fmt_bytes(f.size), fmt_unix(f.time), f.raw);
        }
    }
    for c in &report.conflicts {
        eprintln!(
            "  conflict: {} (local {} B {}, cloud {} B {})",
            c.name,
            c.local_size,
            fmt_unix(c.local_time),
            c.cloud_size,
            fmt_unix(c.cloud_time)
        );
    }
    for (file, why) in &report.errors {
        eprintln!("  error: {file}: {why}");
    }
}

async fn cmd_cloud(cfg: &Cfg, rest: &[String], mode: &str) -> i32 {
    let p = match parse_rest(rest, &["account"], &["keep-local", "keep-cloud"]) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    if p.has("keep-local") && p.has("keep-cloud") {
        eprintln!("error: --keep-local and --keep-cloud are mutually exclusive");
        return 2;
    }
    let app_ref = match p.app_ref() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}\nusage: vapor cloud-{mode} <appid-or-name> [options]");
            return 2;
        }
    };
    let names: Vec<String> = if mode == "delete" {
        p.pos[1..].to_vec()
    } else {
        Vec::new()
    };
    if mode == "delete" && names.is_empty() {
        eprintln!(
            "error: missing <name>... (see `vapor cloud-list <appid>`)\nusage: vapor cloud-delete <appid-or-name> <name>... [-y]"
        );
        return 2;
    }
    let Some(state) = local_state() else {
        eprintln!("error: no local Steam libraries found");
        return 1;
    };
    let game = match resolve_in_games(&app_ref, &state.games) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("error: {e} (cloud commands need the game installed, for its save folders)");
            return 1;
        }
    };
    let app_id = game.app_id;
    let install_dir = game.install_dir.clone();
    if mode == "delete" {
        cfg.say(&format!(
            "Delete {} Steam Cloud file(s) of {} ({})?",
            names.len(),
            game.name,
            app_id
        ));
        for n in &names {
            cfg.say(&format!("  {n}"));
        }
        if !cfg.yes && (cfg.json || !cfg.confirm("Delete")) {
            eprintln!("Aborted (pass -y to confirm).");
            return 2;
        }
    }
    let account = match resolve_account(cfg, p.get("account")) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let mut engine = Engine::spawn(&tokio::runtime::Handle::current());
    if let Err(e) = engine.login(Login::Saved(account), 90).await {
        eprintln!("error: {e}");
        return 1;
    }
    match mode {
        "list" => {
            engine.send(Command::CloudSync {
                app_id,
                install_dir,
                mode: client::cloud::Mode::Check,
                keep_local: vec![],
                keep_cloud: vec![],
                then_launch: None,
            });
            match next_cloud_report(&mut engine, app_id, 120).await {
                Ok(report) => {
                    print_cloud_report(cfg, &report, true);
                    0
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
            }
        }
        "delete" => {
            engine.send(Command::CloudDelete {
                app_id,
                install_dir,
                names,
            });
            match next_cloud_report(&mut engine, app_id, 120).await {
                Ok(report) => {
                    print_cloud_report(cfg, &report, false);
                    0
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
            }
        }
        // sync
        _ => {
            engine.send(Command::CloudSync {
                app_id,
                install_dir: install_dir.clone(),
                mode: client::cloud::Mode::Sync,
                keep_local: vec![],
                keep_cloud: vec![],
                then_launch: None,
            });
            let mut resolved = false;
            loop {
                let report = match next_cloud_report(&mut engine, app_id, 300).await {
                    Ok(r) => r,
                    Err(e) => {
                        eprintln!("error: {e}");
                        return 1;
                    }
                };
                if report.conflicts.is_empty() {
                    print_cloud_report(cfg, &report, false);
                    return 0;
                }
                if resolved {
                    print_cloud_report(cfg, &report, false);
                    eprintln!(
                        "error: conflicts remain after resolving ({})",
                        report.conflicts.len()
                    );
                    return 1;
                }
                let names: Vec<String> = report.conflicts.iter().map(|c| c.name.clone()).collect();
                if p.has("keep-local") {
                    eprintln!(
                        "Keeping this PC's saves for {} conflicting file(s).",
                        names.len()
                    );
                    engine.send(Command::CloudSync {
                        app_id,
                        install_dir: install_dir.clone(),
                        mode: client::cloud::Mode::Sync,
                        keep_local: names,
                        keep_cloud: vec![],
                        then_launch: None,
                    });
                    resolved = true;
                } else if p.has("keep-cloud") {
                    eprintln!(
                        "Keeping the cloud saves for {} conflicting file(s).",
                        names.len()
                    );
                    engine.send(Command::CloudSync {
                        app_id,
                        install_dir: install_dir.clone(),
                        mode: client::cloud::Mode::Sync,
                        keep_local: vec![],
                        keep_cloud: names,
                        then_launch: None,
                    });
                    resolved = true;
                } else {
                    print_cloud_report(cfg, &report, false);
                    eprintln!(
                        "error: cloud save conflicts. Re-run with --keep-local or --keep-cloud."
                    );
                    return 2;
                }
            }
        }
    }
}

async fn cmd_search(cfg: &Cfg, rest: &[String]) -> i32 {
    let p = match parse_rest(rest, &["country", "language", "limit"], &[]) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}\nusage: vapor search <term...>");
            return 2;
        }
    };
    if p.pos.is_empty() {
        eprintln!("error: missing <term>\nusage: vapor search <term...>");
        return 2;
    }
    let term = p.pos.join(" ");
    let limit: usize = p.get("limit").and_then(|v| v.parse().ok()).unwrap_or(20);
    let client = store::StoreClient::new(
        p.get("country").unwrap_or("US"),
        p.get("language").unwrap_or("english"),
    );
    let items = match client.search(&term).await {
        Ok(items) => items,
        Err(e) => {
            eprintln!("error: store search failed: {e}");
            return 1;
        }
    };
    let shown: Vec<_> = items.into_iter().take(limit).collect();
    if cfg.json {
        println!(
            "{}",
            serde_json::json!(shown
                .iter()
                .map(|i| serde_json::json!({"app_id": i.app_id, "name": i.name, "windows": i.windows, "header": i.header}))
                .collect::<Vec<_>>())
        );
    } else {
        for i in &shown {
            println!(
                "{:>8}  {}{}",
                i.app_id,
                i.name,
                if i.windows {
                    ""
                } else {
                    "  [no Windows build]"
                }
            );
        }
        if shown.is_empty() {
            println!("No results for '{term}'.");
        }
    }
    0
}

async fn cmd_config(cfg: &Cfg, rest: &[String]) -> i32 {
    let p = match parse_rest(rest, &[], &[]) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    if !p.pos.is_empty() {
        eprintln!(
            "error: config takes no arguments (edit vapor.toml directly, or use `vapor launch --set-defaults`)"
        );
        return 2;
    }
    let path = vapor_config_path();
    if cfg.json {
        println!(
            "{}",
            serde_json::json!({
                "path": path.display().to_string(),
                "exists": path.is_file(),
                "config": serde_json::to_value(&cfg.config).unwrap_or_default(),
            })
        );
    } else {
        println!("Config: {}", path.display());
        match std::fs::read_to_string(&path) {
            Ok(text) if !text.trim().is_empty() => print!("{text}"),
            _ => println!("(no config file yet - builtin defaults apply)"),
        }
    }
    0
}

fn resolve_persona(name: &str, personas: &[Persona]) -> Result<SteamId, String> {
    let lower = name.to_lowercase();
    let exact: Vec<&Persona> = personas
        .iter()
        .filter(|p| p.name.to_lowercase() == lower)
        .collect();
    let hits: Vec<&Persona> = if exact.len() == 1 {
        exact
    } else {
        personas
            .iter()
            .filter(|p| p.name.to_lowercase().contains(&lower))
            .collect()
    };
    match hits.as_slice() {
        [p] => Ok(p.steam_id),
        [] => Err(format!("no friend matches '{name}'")),
        many => Err(format!(
            "'{name}' matches {} friends ({}); use a SteamID64",
            many.len(),
            many.iter()
                .map(|p| format!("{} ({})", p.name, p.steam_id))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

async fn collect_friends(
    engine: &mut Engine,
    timeout_secs: u64,
) -> Result<(Vec<(SteamId, Relationship)>, Vec<Persona>), String> {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let mut friends: Option<Vec<(SteamId, Relationship)>> = None;
    let mut by_id: HashMap<SteamId, Persona> = HashMap::new();
    let mut grace_until: Option<Instant> = None;
    loop {
        let now = Instant::now();
        if now >= deadline || grace_until.is_some_and(|g| now >= g) {
            break;
        }
        let wait = match grace_until {
            Some(g) => g.saturating_duration_since(now),
            None => deadline.saturating_duration_since(now),
        };
        match tokio::time::timeout(wait, engine.rx.recv()).await {
            Ok(Some(e)) => {
                engine.stash(&e);
                match e {
                    Event::Friends(f) => {
                        if friends.is_none() {
                            grace_until = Some(Instant::now() + Duration::from_secs(3));
                        }
                        friends = Some(f);
                    }
                    Event::Personas(ps) => {
                        for p in ps {
                            by_id.insert(p.steam_id, p);
                        }
                    }
                    Event::LoginFailed(m) => return Err(m),
                    _ => {}
                }
            }
            Ok(None) => return Err("client session ended".to_string()),
            Err(_) => {
                if grace_until.is_some() {
                    break;
                }
            }
        }
    }
    match friends {
        Some(f) => Ok((f, by_id.into_values().collect())),
        None => Err(format!(
            "timed out after {timeout_secs}s waiting for the friends list"
        )),
    }
}

async fn cmd_friends(cfg: &Cfg, rest: &[String]) -> i32 {
    let p = match parse_rest(rest, &["account"], &[]) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let account = match resolve_account(cfg, p.get("account")) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let mut engine = Engine::spawn(&tokio::runtime::Handle::current());
    if let Err(e) = engine.login(Login::Saved(account), 90).await {
        eprintln!("error: {e}");
        return 1;
    }
    let (friends, personas) = match collect_friends(&mut engine, 60).await {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let by_id: HashMap<SteamId, &Persona> = personas.iter().map(|p| (p.steam_id, p)).collect();
    if cfg.json {
        let rows: Vec<_> = friends
            .iter()
            .map(|(id, rel)| {
                let p = by_id.get(id);
                serde_json::json!({
                    "steam_id": id,
                    "name": p.map(|p| p.name.clone()),
                    "relationship": format!("{rel:?}"),
                    "state": p.map(|p| format!("{:?}", p.state)),
                    "game": p.and_then(|p| p.game_name.clone()),
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&rows).unwrap_or_default()
        );
        return 0;
    }
    let mut rows: Vec<(String, String)> = friends
        .iter()
        .map(|(id, rel)| {
            let p = by_id.get(id);
            let name = p.map(|p| p.name.as_str()).unwrap_or("?");
            let detail = match p {
                Some(p) => {
                    let mut d = format!("{:?}", p.state);
                    if let Some(g) = &p.game_name {
                        d.push_str(&format!(" - playing {g}"));
                    }
                    d
                }
                None => String::new(),
            };
            (
                name.to_lowercase(),
                format!("{id:>18}  {name:<32} {rel:?} {detail}"),
            )
        })
        .collect();
    rows.sort();
    for (_, line) in &rows {
        println!("{line}");
    }
    println!("{} friends", rows.len());
    0
}

async fn cmd_send(cfg: &Cfg, rest: &[String]) -> i32 {
    let p = match parse_rest(rest, &["account"], &[]) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let Some(target) = p.pos.first() else {
        eprintln!(
            "error: missing <steamid-or-name>\nusage: vapor send <steamid-or-name> <message...>"
        );
        return 2;
    };
    if p.pos.len() < 2 {
        eprintln!("error: missing <message>\nusage: vapor send <steamid-or-name> <message...>");
        return 2;
    }
    let text = p.pos[1..].join(" ");
    let account = match resolve_account(cfg, p.get("account")) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let mut engine = Engine::spawn(&tokio::runtime::Handle::current());
    let (me, _) = match engine.login(Login::Saved(account), 90).await {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let to: SteamId = match target.parse::<u64>() {
        Ok(id) => id,
        Err(_) => {
            let (_, personas) = match collect_friends(&mut engine, 60).await {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            };
            match resolve_persona(target, &personas) {
                Ok(id) => id,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            }
        }
    };
    engine.send(Command::SendMessage {
        to,
        text: text.clone(),
    });
    let fut = async {
        loop {
            let Some(e) = engine.rx.recv().await else {
                return Err("client session ended".to_string());
            };
            engine.stash(&e);
            match e {
                Event::Message(m) if m.from == me && m.friend == to => return Ok(()),
                Event::LoginFailed(msg) => return Err(msg),
                _ => {}
            }
        }
    };
    match tokio::time::timeout(Duration::from_secs(15), fut).await {
        Ok(Ok(())) => {
            cfg.say(&format!("Sent to {to}: {text}"));
            0
        }
        _ => {
            eprintln!(
                "error: could not confirm delivery within 15s (the message may still have been sent)"
            );
            1
        }
    }
}

const COMPLETION_BASH: &str = r#"# bash completion for vapor
_vapor() {
    local cur prev words cword
    _init_completion || return
    local commands="auth login status list list-games list-installed search info install download update repair verify verify-game uninstall files list-files move launch run achievements activate cloud-list cloud-sync cloud-delete workshop-sync workshop-subscribe workshop-unsubscribe friends send config completions self-update"
    if [ "$cword" -eq 1 ]; then
        COMPREPLY=( $(compgen -W "$commands --json --yes --debug --account --version --help" -- "$cur") )
        return
    fi
    case "${words[1]}" in
        install|download|update|repair) COMPREPLY=( $(compgen -W "--library --platform --branch --language --skip-dlc --add-dlc --max-workers --limit-kbps --account -y --yes" -- "$cur") ) ;;
        launch|run) COMPREPLY=( $(compgen -W "--offline --no-cloud --skip-shaders --accept-anti-cheat --keep-local --keep-cloud --proton --dry-run --set-defaults --reset-defaults --account" -- "$cur") ) ;;
        auth|login) COMPREPLY=( $(compgen -W "--qr --delete --import-token --token-stdin --password-stdin --account" -- "$cur") ) ;;
        info) COMPREPLY=( $(compgen -W "--offline --country --language" -- "$cur") ) ;;
        list|list-games) COMPREPLY=( $(compgen -W "--offline --include-dlc --slim --account" -- "$cur") ) ;;
        search) COMPREPLY=( $(compgen -W "--limit --country --language" -- "$cur") ) ;;
        files|list-files) COMPREPLY=( $(compgen -W "--hashlist" -- "$cur") ) ;;
        cloud-sync) COMPREPLY=( $(compgen -W "--keep-local --keep-cloud --account" -- "$cur") ) ;;
        achievements) COMPREPLY=( $(compgen -W "--language --account" -- "$cur") ) ;;
        completions) COMPREPLY=( $(compgen -W "bash zsh" -- "$cur") ) ;;
        self-update) COMPREPLY=( $(compgen -W "--check" -- "$cur") ) ;;
        *) COMPREPLY=( $(compgen -W "--json --yes --debug --account --version --help" -- "$cur") ) ;;
    esac
}
complete -F _vapor vapor
"#;

const COMPLETION_ZSH: &str = r#"#compdef vapor
local -a commands
commands=(
  'auth:Log in (password or --qr), --delete forgets, --import-token imports a refresh token'
  'status:Show saved accounts and sign-in state'
  'list:List owned games'
  'list-games:List owned games'
  'list-installed:List installed games'
  'search:Search the store by name'
  'info:Show store page info for a game'
  'install:Install or update a game'
  'download:Alias for install'
  'update:Alias for install'
  'repair:Alias for install'
  'verify:Verify an installed game'
  'uninstall:Delete an installed game'
  'files:List an installed game manifest files'
  'list-files:Alias for files'
  'move:Move a game to another library'
  'launch:Launch a game'
  'run:Alias for launch'
  'achievements:List achievements and unlock status'
  'activate:Redeem a Steam product key'
  'cloud-list:List a game Steam Cloud saves'
  'cloud-sync:Sync a game Steam Cloud saves'
  'cloud-delete:Delete a game Steam Cloud saves'
  'workshop-sync:Sync subscribed Workshop items'
  'workshop-subscribe:Subscribe to a Workshop item'
  'workshop-unsubscribe:Unsubscribe from a Workshop item'
  'friends:List friends and presence'
  'send:Send a chat message'
  'config:Show vapor.toml path and contents'
  'completions:Print shell completions (bash or zsh)'
  'self-update:Update vapor itself from GitHub releases'
)
_arguments \
  '--json[Machine-readable JSON output]' \
  '--yes[Answer yes to prompts]' \
  '--debug[Debug logging]' \
  '--account=[Saved account]:account:' \
  '--version[Print version]' \
  '--help[Show help]' \
  '1:command:_values "vapor command" $commands' \
  '*:args:'
"#;

async fn cmd_completions(cfg: &Cfg, rest: &[String]) -> i32 {
    let _ = cfg;
    let shell = rest.first().map(String::as_str);
    match shell {
        Some("bash") => print!("{COMPLETION_BASH}"),
        Some("zsh") => print!("{COMPLETION_ZSH}"),
        _ => {
            eprintln!("error: which shell?\nusage: vapor completions <bash|zsh>");
            return 2;
        }
    }
    0
}

async fn cmd_update(cfg: &Cfg, rest: &[String]) -> i32 {
    let p = match parse_rest(rest, &[], &["check"]) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}\nusage: vapor self-update [--check]");
            return 2;
        }
    };
    if !p.pos.is_empty() {
        eprintln!("error: update takes no arguments");
        return 2;
    }
    let current = env!("CARGO_PKG_VERSION").to_string();
    let http = reqwest::Client::new();
    let resp = match http
        .get("https://api.github.com/repos/ByPythonCoder/vapor/releases/latest")
        .header("User-Agent", format!("vapor/{current}"))
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: could not reach GitHub: {e}");
            return 1;
        }
    };
    if !resp.status().is_success() {
        eprintln!("error: GitHub releases request failed: {}", resp.status());
        return 1;
    }
    let rel: serde_json::Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: bad release response: {e}");
            return 1;
        }
    };
    let tag_full = rel["tag_name"].as_str().unwrap_or("").to_string();
    let latest = tag_full.strip_prefix('v').unwrap_or(&tag_full).to_string();
    let assets = rel["assets"].as_array().cloned().unwrap_or_default();
    let asset = assets.iter().find(|a| {
        let n = a["name"].as_str().unwrap_or("");
        n == "vapor" || n == "vapor.exe" || n.starts_with("vapor-") || n.starts_with("vapor_")
    });
    let asset_name = asset.and_then(|a| a["name"].as_str()).map(str::to_string);
    let status_str = if latest.is_empty() {
        "unknown"
    } else if latest == current {
        "up-to-date"
    } else if asset.is_none() {
        "no-vapor-asset"
    } else {
        "update-available"
    };
    if cfg.json {
        println!(
            "{}",
            serde_json::json!({"current": current, "latest": latest, "tag": tag_full, "status": status_str, "asset": asset_name})
        );
    } else {
        match status_str {
            "up-to-date" => cfg.say(&format!("vapor {current} is up to date ({tag_full})")),
            "no-vapor-asset" => eprintln!(
                "Latest vapor release is {tag_full}, but it publishes no vapor-linux binary asset (check the release assets on GitHub)."
            ),
            "update-available" => cfg.say(&format!(
                "Update available: {current} -> {latest} ({})",
                asset_name.as_deref().unwrap_or("vapor")
            )),
            _ => eprintln!("error: could not determine the latest release"),
        }
    }
    if status_str == "up-to-date" {
        return 0;
    }
    if asset.is_none() {
        return 1;
    }
    if p.has("check") {
        return 0;
    }
    let asset = asset.expect("checked above");
    let name = asset["name"].as_str().unwrap_or("vapor");
    if name.ends_with(".tar.gz")
        || name.ends_with(".tgz")
        || name.ends_with(".zip")
        || name.ends_with(".deb")
        || name.ends_with(".rpm")
        || name.ends_with(".AppImage")
        || name.ends_with(".pkg.tar.zst")
    {
        eprintln!(
            "error: the vapor asset '{name}' is an archive/package; install it manually from the release page"
        );
        return 1;
    }
    let url = asset["browser_download_url"].as_str().unwrap_or("");
    let bytes = match http.get(url).send().await {
        Ok(r) => match r.bytes().await {
            Ok(b) => b,
            Err(e) => {
                eprintln!("error: download failed: {e}");
                return 1;
            }
        },
        Err(e) => {
            eprintln!("error: download failed: {e}");
            return 1;
        }
    };
    if bytes.is_empty() {
        eprintln!("error: downloaded asset is empty");
        return 1;
    }
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("error: cannot locate own executable: {e}");
            return 1;
        }
    };
    let tmp = exe.with_file_name(format!(".vapor-update-{}", std::process::id()));
    if let Err(e) = std::fs::write(&tmp, &bytes) {
        eprintln!("error: could not write update: {e}");
        return 1;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
    }
    if let Err(e) = std::fs::rename(&tmp, &exe) {
        let _ = std::fs::remove_file(&tmp);
        eprintln!("error: could not replace {}: {e}", exe.display());
        return 1;
    }
    cfg.say(&format!("Updated vapor {current} -> {latest}"));
    0
}

async fn cmd_workshop(cfg: &Cfg, rest: &[String], mode: &str) -> i32 {
    let p = match parse_rest(rest, &["account"], &[]) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let app_ref = match p.app_ref() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let file_id: u64 = if mode == "sync" {
        0
    } else {
        match p.pos.get(1).and_then(|s| s.parse().ok()) {
            Some(id) => id,
            None => {
                eprintln!("error: missing <file-id>");
                return 2;
            }
        }
    };
    let account = match resolve_account(cfg, p.get("account")) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let mut engine = Engine::spawn(&tokio::runtime::Handle::current());
    let apps = match engine.login_and_apps(cfg, &account, false).await {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let app_id = match resolve_in_apps(&app_ref, &apps) {
        Ok(a) => a.app_id,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    engine.send(match mode {
        "sync" => Command::SyncWorkshop { app_id },
        "subscribe" => Command::WorkshopSubscribe { app_id, file_id },
        _ => Command::UnsubscribeWorkshop { app_id, file_id },
    });
    let deadline = Instant::now() + Duration::from_secs(3600);
    loop {
        if Instant::now() > deadline {
            eprintln!("error: timed out waiting for workshop");
            return 1;
        }
        let Some(e) = engine.rx.recv().await else {
            eprintln!("error: client session ended");
            return 1;
        };
        engine.stash(&e);
        match e {
            Event::WorkshopSync { app_id: id, result } if mode == "sync" && id == app_id => {
                match result {
                    Ok(report) => {
                        cfg.say(&format!(
                            "Workshop: {} downloaded/updated, {} failed",
                            report.downloaded.len(),
                            report.failed.len()
                        ));
                        for f in &report.failed {
                            eprintln!("  failed {} ({}): {}", f.0, f.1, f.2);
                        }
                        return if report.failed.is_empty() { 0 } else { 1 };
                    }
                    Err(m) => {
                        eprintln!("error: {m}");
                        return 1;
                    }
                }
            }
            Event::WorkshopSubscribed {
                file_id: id,
                result,
            } if mode == "subscribe" && id == file_id => match result {
                Ok(()) => {
                    cfg.say("Subscribed.");
                    return 0;
                }
                Err(m) => {
                    eprintln!("error: {m}");
                    return 1;
                }
            },
            Event::WorkshopUnsubscribed {
                file_id: id,
                result,
            } if mode == "unsubscribe" && id == file_id => match result {
                Ok(()) => {
                    cfg.say("Unsubscribed.");
                    return 0;
                }
                Err(m) => {
                    eprintln!("error: {m}");
                    return 1;
                }
            },
            Event::LoginFailed(m) => {
                eprintln!("error: {m}");
                return 1;
            }
            _ => {}
        }
    }
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> std::process::ExitCode {
    // Die quietly on SIGPIPE like C CLIs (e.g. `vapor files x | head`)
    // instead of panicking from println!.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut cfg = Cfg::default();
    let mut i = 0;
    let command: String;
    loop {
        let Some(tok) = argv.get(i) else {
            print!("{HELP}");
            return std::process::ExitCode::from(2);
        };
        i += 1;
        if tok == "--" {
            continue;
        }
        if let Some(v) = tok.strip_prefix("--account=") {
            cfg.account = Some(v.to_string());
            continue;
        }
        match tok.as_str() {
            "--json" => cfg.json = true,
            "-y" | "--yes" => cfg.yes = true,
            "--debug" => cfg.debug = true,
            "--account" => {
                let Some(v) = argv.get(i) else {
                    eprintln!("error: --account needs a value");
                    return std::process::ExitCode::from(2);
                };
                cfg.account = Some(v.clone());
                i += 1;
            }
            "--version" | "-v" => {
                println!("vapor {}", env!("CARGO_PKG_VERSION"));
                return std::process::ExitCode::SUCCESS;
            }
            "-h" | "--help" => {
                print!("{HELP}");
                return std::process::ExitCode::SUCCESS;
            }
            _ if tok.starts_with('-') => {
                eprintln!("error: unknown global option {tok}\nrun `vapor --help`");
                return std::process::ExitCode::from(2);
            }
            other => {
                command = other.to_string();
                break;
            }
        }
    }
    // -y/--yes may also appear after the command (legendary accepts it
    // anywhere): lift it out before dispatch, but never past a bare `--`
    // (everything after that belongs to the game being launched).
    let mut rest: Vec<String> = Vec::new();
    let mut past_dd = false;
    for tok in &argv[i..] {
        if !past_dd && tok == "--" {
            past_dd = true;
            rest.push(tok.clone());
        } else if !past_dd && (tok == "-y" || tok == "--yes") {
            cfg.yes = true;
        } else if !past_dd && tok == "--json" {
            cfg.json = true;
        } else if !past_dd && tok == "--debug" {
            cfg.debug = true;
        } else {
            rest.push(tok.clone());
        }
    }
    let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| {
        if cfg.debug {
            "debug".into()
        } else {
            // Credential-store hiccups (e.g. no Secret Service on a headless
            // box, where the 0600 fallback file is used instead) are expected
            // noise at warn level; keep them at error unless debugging.
            "warn,client::store=error".into()
        }
    });
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .try_init();
    cfg.config = load_vapor_config();

    let code = match command.as_str() {
        "auth" | "login" => cmd_auth(&cfg, &rest).await,
        "status" => cmd_status(&cfg, &rest).await,
        "list" | "list-games" => cmd_list(&cfg, &rest).await,
        "list-installed" => cmd_list_installed(&cfg, &rest),
        "info" => cmd_info(&cfg, &rest).await,
        "install" | "download" | "update" | "repair" => cmd_install(&cfg, &rest).await,
        "search" => cmd_search(&cfg, &rest).await,
        "config" => cmd_config(&cfg, &rest).await,
        "friends" => cmd_friends(&cfg, &rest).await,
        "send" => cmd_send(&cfg, &rest).await,
        "completions" => cmd_completions(&cfg, &rest).await,
        "self-update" => cmd_update(&cfg, &rest).await,
        "achievements" => cmd_achievements(&cfg, &rest).await,
        "activate" => cmd_activate(&cfg, &rest).await,
        "files" | "list-files" => cmd_files(&cfg, &rest).await,
        "move" => cmd_move(&cfg, &rest).await,
        "cloud-list" => cmd_cloud(&cfg, &rest, "list").await,
        "cloud-sync" => cmd_cloud(&cfg, &rest, "sync").await,
        "cloud-delete" => cmd_cloud(&cfg, &rest, "delete").await,
        "verify" | "verify-game" => cmd_verify(&cfg, &rest).await,
        "uninstall" => cmd_uninstall(&cfg, &rest).await,
        "launch" | "run" => cmd_launch(&cfg, &rest).await,
        "workshop-sync" => cmd_workshop(&cfg, &rest, "sync").await,
        "workshop-subscribe" => cmd_workshop(&cfg, &rest, "subscribe").await,
        "workshop-unsubscribe" => cmd_workshop(&cfg, &rest, "unsubscribe").await,
        "-h" | "--help" | "help" => {
            print!("{HELP}");
            0
        }
        other => {
            eprintln!("error: unknown command '{other}'\nrun `vapor --help`");
            2
        }
    };
    std::process::ExitCode::from(code.clamp(0, 255) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn game(app_id: AppId, name: &str) -> InstalledGame {
        InstalledGame {
            app_id,
            name: name.to_string(),
            install_dir: PathBuf::from("/games/common/x"),
            library: PathBuf::from("/games"),
            size_on_disk: 0,
            last_updated: None,
            last_update_bytes: None,
            last_played: None,
            playtime_minutes: None,
            state: model::InstallState::Installed,
        }
    }

    fn owned(app_id: AppId, name: &str) -> OwnedApp {
        OwnedApp {
            app_id,
            name: name.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn parse_rest_flags_and_tail() {
        let rest: Vec<String> = [
            "261550",
            "--library=/x y",
            "--platform",
            "linux",
            "--",
            "-y",
            "+connect",
            "1.2.3.4",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let p = parse_rest(&rest, &["library", "platform"], &[]).unwrap();
        assert_eq!(p.pos, ["261550"]);
        assert_eq!(p.get("library"), Some("/x y"));
        assert_eq!(p.get("platform"), Some("linux"));
        assert_eq!(p.tail, ["-y", "+connect", "1.2.3.4"]);
    }

    #[test]
    fn parse_rest_unknown_flag_is_an_error() {
        let rest = vec!["--bogus".to_string()];
        assert!(parse_rest(&rest, &[], &[]).is_err());
        let rest = vec!["--library".to_string()];
        assert!(parse_rest(&rest, &["library"], &[]).is_err());
    }

    #[test]
    fn app_ref_parses_id_or_name() {
        assert!(matches!(parse_app_ref("261550"), AppRef::Id(261550)));
        assert!(matches!(parse_app_ref("Bannerlord"), AppRef::Name(_)));
    }

    #[test]
    fn resolve_games_exact_then_unique_substring() {
        let games = vec![
            game(261550, "Mount & Blade II: Bannerlord"),
            game(111, "Mount & Blade Warband"),
        ];
        assert_eq!(
            resolve_in_games(&AppRef::Name("mount & blade ii: bannerlord".into()), &games)
                .unwrap()
                .app_id,
            261550
        );
        assert_eq!(
            resolve_in_games(&AppRef::Name("Bannerlord".into()), &games)
                .unwrap()
                .app_id,
            261550
        );
        assert!(
            resolve_in_games(&AppRef::Name("Mount".into()), &games).is_err(),
            "ambiguous substring must fail"
        );
        assert!(resolve_in_games(&AppRef::Id(999), &games).is_err());
    }

    #[test]
    fn resolve_apps_exact_then_unique_substring() {
        let apps = vec![
            owned(730, "Counter-Strike 2"),
            owned(440, "Team Fortress 2"),
        ];
        assert_eq!(
            resolve_in_apps(&AppRef::Id(440), &apps).unwrap().name,
            "Team Fortress 2"
        );
        assert_eq!(
            resolve_in_apps(&AppRef::Name("fortress".into()), &apps)
                .unwrap()
                .app_id,
            440
        );
        assert!(resolve_in_apps(&AppRef::Name("half-life".into()), &apps).is_err());
    }

    #[test]
    fn fmt_bytes_scales() {
        assert_eq!(fmt_bytes(0), "0 B");
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(1024), "1.0 KB");
        assert_eq!(fmt_bytes(1536), "1.5 KB");
        assert_eq!(fmt_bytes(1 << 30), "1.0 GB");
    }

    #[test]
    fn civil_dates_are_right() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        assert_eq!(fmt_unix(1_794_528_000), "2026-11-13");
    }

    #[test]
    fn config_toml_roundtrip_and_defaults() {
        let text = "account = \"alice\"\nlibrary = \"/games/lib\"\nmax_workers = 4\n\n[apps.\"261550\"]\nproton = \"Proton-GE\"\nargs = \"-novid\"\nno_cloud = true\n";
        let conf: VaporConfig = toml::from_str(text).unwrap();
        assert_eq!(conf.account.as_deref(), Some("alice"));
        assert_eq!(conf.max_workers, Some(4));
        let app = conf.apps.get("261550").unwrap();
        assert_eq!(app.proton.as_deref(), Some("Proton-GE"));
        assert!(app.no_cloud);
        assert!(!app.offline);
        let empty: VaporConfig = toml::from_str("").unwrap();
        assert!(empty.apps.is_empty());
        assert!(toml::from_str::<VaporConfig>("max_workers = \"soon\"").is_err());
    }

    #[test]
    fn resolve_persona_exact_and_substring() {
        let personas = vec![
            Persona {
                steam_id: 111,
                name: "Alice".into(),
                ..Default::default()
            },
            Persona {
                steam_id: 222,
                name: "Bob Alice".into(),
                ..Default::default()
            },
        ];
        assert_eq!(resolve_persona("alice", &personas).unwrap(), 111);
        assert_eq!(resolve_persona("bob", &personas).unwrap(), 222);
        assert!(resolve_persona("carol", &personas).is_err());
    }

    #[test]
    fn slim_json_keeps_only_listed_fields() {
        let v = serde_json::json!({
            "app_id": 261550,
            "name": "Mount & Blade II: Bannerlord",
            "kind": "game",
            "depots": [{"id": 228980}],
            "branches": [{"name": "public"}],
            "parent": null,
        });
        let slim = slim_json(&v, &["app_id", "name", "kind"]);
        assert_eq!(
            slim,
            serde_json::json!({
                "app_id": 261550,
                "name": "Mount & Blade II: Bannerlord",
                "kind": "game",
            })
        );
        let p = parse_rest(
            &["--slim".to_string()],
            &["account"],
            &["offline", "include-dlc", "slim"],
        )
        .unwrap();
        assert!(p.has("slim"));
    }

    #[test]
    fn register_library_writes_libraries_txt() {
        // SAFETY: this is the only test touching env vars, and no other
        // test reads the XDG dirs; originals are restored afterwards.
        // HOME/XDG_CONFIG_HOME point at a temp dir so the real Steam
        // libraryfolders.vdf is never synced from a test run.
        let base = std::env::temp_dir().join(format!("vapor-register-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let prev_home = std::env::var_os("HOME");
        let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let prev_root = std::env::var_os("STEAM_ROOT");
        unsafe {
            std::env::set_var("HOME", base.join("home"));
            std::env::set_var("XDG_CONFIG_HOME", base.join("config"));
            std::env::remove_var("STEAM_ROOT");
        }
        let library = base.join("GamesLibrary");
        register_library(&library);
        let file = base.join("config/steaminrust/libraries.txt");
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains(&library.display().to_string()));
        assert!(library.join("steamapps").is_dir());
        unsafe {
            match &prev_home {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
            match &prev_xdg {
                Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
                None => std::env::remove_var("XDG_CONFIG_HOME"),
            }
            if let Some(v) = &prev_root {
                std::env::set_var("STEAM_ROOT", v);
            }
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}
