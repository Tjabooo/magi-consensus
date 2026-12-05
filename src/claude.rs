//! Claude as the brain: `claude -p` (Claude Code's CLI, signed in with a Claude subscription) for the
//! planner, the votes, writing and spoken summaries. With several logins (CLAUDE_CONFIG_DIR folders) the
//! one with the most usage left goes first; a login that hit its limit is skipped for a while. When no
//! login answers, llm.rs falls back to the local OpenAI-compatible endpoint.

use crate::config::{self, Config};
use serde_json::{json, Value};
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
/// a login that hit a limit is left alone this long (the usage API can lag behind)
const LIMITED_FOR_S: u64 = 15 * 60;

/// `model` names that go to Claude: "claude" (the configured model) or "claude:opus" / "claude:sonnet".
pub fn route<'a>(cfg: &'a Config, model: &'a str) -> Option<&'a str> {
    if !cfg.claude.enabled {
        return None;
    }
    match model {
        "claude" => Some(cfg.claude.model.as_str()),
        m => m.strip_prefix("claude:").filter(|m| !m.is_empty()),
    }
}

fn now_s() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// One login: its config folder (None = the CLI's default) and the usage left, in percent.
#[derive(Debug, Clone)]
pub struct Login {
    pub dir: Option<PathBuf>,
    pub name: String,
    /// 100 - the fullest limit; None = unknown (token expired, offline)
    pub left: Option<f64>,
    pub detail: String,
}

fn logins(cfg: &Config) -> Vec<(Option<PathBuf>, String)> {
    if cfg.claude.accounts.is_empty() {
        return vec![(None, "default".into())];
    }
    cfg.claude
        .accounts
        .iter()
        .map(|a| {
            let p = config::expand(a);
            let name =
                p.file_name().map(|n| n.to_string_lossy().trim_start_matches('.').to_string()).unwrap_or_default();
            (Some(p), name)
        })
        .collect()
}

fn cache_path() -> PathBuf {
    config::state_dir().join("claude-usage.json")
}

fn read_cache() -> Value {
    std::fs::read_to_string(cache_path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| json!({}))
}

fn write_cache(v: &Value) {
    let p = cache_path();
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let tmp = p.with_extension("tmp");
    if std::fs::write(&tmp, v.to_string()).is_ok() {
        let _ = std::fs::rename(tmp, p);
    }
}

/// Remember that a login just hit a limit: it goes last until LIMITED_FOR_S has passed.
fn mark_limited(name: &str) {
    let mut c = read_cache();
    c[name] = json!({"at": now_s(), "left": 0.0, "detail": "hit a limit", "limited_until": now_s() + LIMITED_FOR_S});
    write_cache(&c);
}

/// The fullest limit's percentage from the usage API reply (session, week; a model-scoped week only
/// when it is the model we use).
pub fn used_percent(v: &Value, model: &str) -> Option<(f64, String)> {
    let mut worst: Option<(f64, String)> = None;
    let mut see = |p: f64, label: String| {
        if worst.as_ref().is_none_or(|(w, _)| p > *w) {
            worst = Some((p, label));
        }
    };
    if let Some(limits) = v.get("limits").and_then(Value::as_array).filter(|l| !l.is_empty()) {
        for l in limits {
            let p = l.get("percent").and_then(Value::as_f64).unwrap_or(0.0);
            match l.get("kind").and_then(Value::as_str).unwrap_or("") {
                "session" => see(p, "session".into()),
                "weekly_all" => see(p, "week".into()),
                "weekly_scoped" => {
                    let scope = l.pointer("/scope/model/display_name").and_then(Value::as_str).unwrap_or("");
                    if !scope.is_empty() && model.to_lowercase().contains(&scope.to_lowercase()) {
                        see(p, format!("{scope} week"));
                    }
                }
                _ => {}
            }
        }
    } else {
        for (k, label) in [("five_hour", "session"), ("seven_day", "week")] {
            if let Some(p) = v.pointer(&format!("/{k}/utilization")).and_then(Value::as_f64) {
                see(p, label.into());
            }
        }
    }
    worst
}

fn fetch_usage(dir: &Option<PathBuf>, model: &str) -> Result<(f64, String), String> {
    let creds = dir.clone().unwrap_or_else(|| config::home().join(".claude")).join(".credentials.json");
    let text = std::fs::read_to_string(&creds).map_err(|e| format!("{}: {e}", creds.display()))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let token = v.pointer("/claudeAiOauth/accessToken").and_then(Value::as_str).ok_or("no OAuth token")?;
    if let Some(exp) = v.pointer("/claudeAiOauth/expiresAt").and_then(Value::as_u64) {
        if exp / 1000 <= now_s() {
            return Err("token expired (the CLI renews it on its next run)".into());
        }
    }
    // the token goes in on stdin (curl --config -), never on the command line
    let mut child = Command::new("curl")
        .args(["-sS", "-m", "4", "--config", "-", USAGE_URL])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("curl: {e}"))?;
    if let Some(mut si) = child.stdin.take() {
        let _ = write!(
            si,
            "header = \"Authorization: Bearer {token}\"\nheader = \"anthropic-beta: oauth-2025-04-20\"\nheader = \"User-Agent: magi-consensus\"\n"
        );
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_slice(&out.stdout).map_err(|_| "usage: bad reply".to_string())?;
    if v.get("error").is_some() {
        return Err(format!("usage: {}", v["error"]));
    }
    used_percent(&v, model).ok_or_else(|| "usage: no limits in the reply".into())
}

/// Every login with its usage left, most left first (unknown after known, limited last).
pub fn ranked(cfg: &Config, model: &str) -> Vec<Login> {
    let mut cache = read_cache();
    let mut changed = false;
    let mut out: Vec<Login> = Vec::new();
    let list = logins(cfg);
    // one login: nothing to choose, skip the lookup
    let lookup = list.len() > 1;
    for (dir, name) in list {
        let c = &cache[&name];
        let fresh = c["at"].as_u64().is_some_and(|at| now_s().saturating_sub(at) < cfg.claude.usage_cache_s);
        let limited = c["limited_until"].as_u64().is_some_and(|u| u > now_s());
        let (left, detail) = if limited {
            (Some(0.0), "hit a limit".to_string())
        } else if !lookup {
            (None, String::new())
        } else if fresh {
            (c["left"].as_f64(), c["detail"].as_str().unwrap_or("").to_string())
        } else {
            let (left, detail) = match fetch_usage(&dir, model) {
                Ok((used, what)) => (Some((100.0 - used).max(0.0)), format!("{used:.0}% of the {what} used")),
                Err(e) => (None, e),
            };
            cache[&name] = json!({"at": now_s(), "left": left, "detail": detail});
            changed = true;
            (left, detail)
        };
        out.push(Login { dir, name, left, detail });
    }
    if changed {
        write_cache(&cache);
    }
    // known headroom first (most left), then unknown, then the empty ones
    let rank = |l: &Login| match l.left {
        Some(x) if x > 0.0 => x + 1000.0,
        None => 500.0,
        Some(_) => 0.0,
    };
    out.sort_by(|a, b| rank(b).total_cmp(&rank(a)));
    out
}

fn looks_limited(text: &str) -> bool {
    let t = text.to_lowercase();
    [
        "usage limit",
        "rate limit",
        "rate_limit",
        "hit your",
        "limit reached",
        "limit · resets",
        "out of extra usage",
        "credit balance",
    ]
    .iter()
    .any(|w| t.contains(w))
}

/// The CLI to run: a bare name is looked up on PATH, then in ~/.local/bin (where Claude Code's installer
/// puts it; systemd user services usually don't have that folder on PATH).
fn binary(b: &str) -> PathBuf {
    let p = config::expand(b);
    if p.components().count() > 1 {
        return p;
    }
    let on_path =
        std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|d| d.join(&p).is_file()));
    let local = config::home().join(".local/bin").join(&p);
    if !on_path && local.is_file() {
        local
    } else {
        p
    }
}

/// The `claude -p` command for one login.
fn command(cfg: &Config, login: &Login, model: &str, system: &str, output: &str, tools: bool) -> Command {
    let c = &cfg.claude;
    let mut cmd = Command::new(binary(&c.binary));
    if let Some(d) = &login.dir {
        cmd.env("CLAUDE_CONFIG_DIR", d);
    }
    // a bare assistant: no CLAUDE.md, no hooks, no MCP servers, no saved sessions
    cmd.env("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1");
    let state = config::state_dir();
    let _ = std::fs::create_dir_all(&state);
    cmd.current_dir(&state);
    cmd.args(["-p", "--model", model, "--output-format", output, "--system-prompt", system]);
    if !c.effort.is_empty() {
        cmd.args(["--effort", &c.effort]);
    }
    let t = if tools { c.tools.as_str() } else { "" };
    cmd.args(["--tools", t]);
    if !t.is_empty() {
        cmd.args(["--allowedTools", t]);
    }
    cmd.args(["--no-session-persistence", "--strict-mcp-config", "--setting-sources", ""]);
    cmd.args(["--settings", r#"{"disableAllHooks":true}"#]);
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd
}

fn feed(child: &mut Child, user: &str) {
    if let Some(mut si) = child.stdin.take() {
        let _ = si.write_all(user.as_bytes());
    }
}

/// Wait for a child with a deadline; kills it when time runs out.
fn finish(mut child: Child, timeout: u64) -> Result<(Vec<u8>, String), String> {
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut o = Vec::new();
        let mut e = String::new();
        if let Some(s) = stdout.as_mut() {
            let _ = s.read_to_end(&mut o);
        }
        if let Some(s) = stderr.as_mut() {
            let _ = s.read_to_string(&mut e);
        }
        let _ = tx.send((o, e));
    });
    match rx.recv_timeout(Duration::from_secs(timeout)) {
        Ok(r) => {
            let _ = child.wait();
            Ok(r)
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(format!("no answer within {timeout} s"))
        }
    }
}

// ── Kept sessions ───────────────────────────────────────────────────────────────
// A long-running process (the ears daemon) keeps `claude -p --input-format stream-json` sessions open:
// each request is one more turn, so it skips starting Claude Code (~0.5-1 s). A session is used for one
// system prompt + schema + login; it is replaced after MAX_TURNS turns or MAX_IDLE without use.

static KEEP: AtomicBool = AtomicBool::new(false);
static POOL: Mutex<Vec<Session>> = Mutex::new(Vec::new());
const MAX_TURNS: u32 = 12;
const MAX_IDLE: Duration = Duration::from_secs(20 * 60);

struct Session {
    child: Child,
    stdin: ChildStdin,
    lines: mpsc::Receiver<String>,
    key: String,
    turns: u32,
    last: Instant,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Keep sessions open from now on (only worth it in a long-running process).
pub fn keep_sessions() {
    KEEP.store(true, Ordering::Relaxed);
}

fn session_key(login: &str, model: &str, system: &str, schema: &Value, tools: bool) -> String {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (system, schema.to_string()).hash(&mut h);
    format!("{login}|{model}|{tools}|{:x}", h.finish())
}

fn spawn_session(
    cfg: &Config,
    login: &Login,
    model: &str,
    system: &str,
    schema: &Value,
    tools: bool,
) -> Result<Session, String> {
    let mut cmd = command(cfg, login, model, system, "stream-json", tools);
    cmd.args(["--input-format", "stream-json", "--verbose", "--json-schema", &schema.to_string()]);
    cmd.stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|e| format!("{}: {e}", cfg.claude.binary))?;
    let stdin = child.stdin.take().ok_or("claude: no stdin")?;
    let stdout = child.stdout.take().ok_or("claude: no stdout")?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    Ok(Session {
        child,
        stdin,
        lines: rx,
        key: session_key(&login.name, model, system, schema, tools),
        turns: 0,
        last: Instant::now(),
    })
}

/// One turn in a kept session: the result object, like `claude -p --output-format json` gives.
fn ask_session(s: &mut Session, user: &str, timeout: u64) -> Result<Value, String> {
    if matches!(s.child.try_wait(), Ok(Some(_))) {
        return Err("session ended".into());
    }
    let msg = json!({"type": "user", "message": {"role": "user", "content": user}});
    writeln!(s.stdin, "{msg}").and_then(|_| s.stdin.flush()).map_err(|e| format!("session: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(timeout);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let line = s.lines.recv_timeout(left).map_err(|_| "session: no answer".to_string())?;
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        if v.get("type").and_then(Value::as_str) == Some("result") {
            s.turns += 1;
            s.last = Instant::now();
            return Ok(v);
        }
    }
}

/// The best login that isn't known to be out.
fn first_login(cfg: &Config, model: &str) -> Option<Login> {
    ranked(cfg, model).into_iter().find(|l| !(l.left == Some(0.0) && l.detail == "hit a limit"))
}

/// Open a session ahead of the first request (the ears daemon, at start).
pub fn prewarm(cfg: &Config, model: &str, system: &str, schema: &Value, tools: bool) {
    let Some(m) = route(cfg, model) else { return };
    let Some(login) = first_login(cfg, m) else { return };
    match spawn_session(cfg, &login, m, system, schema, tools) {
        Ok(s) => {
            eprintln!("claude: kept session ready ({m} via {})", login.name);
            if let Ok(mut p) = POOL.lock() {
                p.push(s);
            }
        }
        Err(e) => eprintln!("claude: prewarm: {e}"),
    }
}

/// A turn in a kept session (opened if there is none). None: not kept, or the session failed (the
/// caller then runs a one-shot call, which also tries the other logins).
fn call_kept(cfg: &Config, model: &str, system: &str, user: &str, schema: &Value, tools: bool) -> Option<Value> {
    if !KEEP.load(Ordering::Relaxed) {
        return None;
    }
    let login = first_login(cfg, model)?;
    let key = session_key(&login.name, model, system, schema, tools);
    let t = Instant::now();
    let taken = POOL.lock().ok().and_then(|mut p| {
        p.retain(|s| s.last.elapsed() < MAX_IDLE && s.turns < MAX_TURNS);
        p.iter().position(|s| s.key == key).map(|i| p.swap_remove(i))
    });
    let mut s = match taken {
        Some(s) => s,
        None => spawn_session(cfg, &login, model, system, schema, tools).map_err(|e| eprintln!("claude: {e}")).ok()?,
    };
    match ask_session(&mut s, user, cfg.claude.timeout) {
        Ok(v) if !v.get("is_error").and_then(Value::as_bool).unwrap_or(false) => {
            eprintln!(
                "claude: {model} via {} in {} ms (kept session, turn {})",
                login.name,
                t.elapsed().as_millis(),
                s.turns
            );
            crate::llm::set_brain(format!("claude {model} ({})", login.name));
            if s.turns < MAX_TURNS {
                if let Ok(mut p) = POOL.lock() {
                    p.push(s);
                }
            } else {
                // its replacement starts now, not on the next request
                let (c, l, m, sy, sc) =
                    (cfg.clone(), login.clone(), model.to_string(), system.to_string(), schema.clone());
                std::thread::spawn(move || {
                    if let Ok(n) = spawn_session(&c, &l, &m, &sy, &sc, tools) {
                        if let Ok(mut p) = POOL.lock() {
                            p.push(n);
                        }
                    }
                });
            }
            Some(v)
        }
        Ok(v) => {
            let r = v.get("result").and_then(Value::as_str).unwrap_or("error");
            if looks_limited(r) {
                mark_limited(&login.name);
            }
            eprintln!("claude: kept session ({}): {}", login.name, r.chars().take(200).collect::<String>());
            None
        }
        Err(e) => {
            eprintln!("claude: kept session ({}): {e}", login.name);
            None
        }
    }
}

/// One `claude -p` call per login in order until one answers. Returns the parsed result object.
fn call(
    cfg: &Config,
    model: &str,
    system: &str,
    user: &str,
    schema: Option<&Value>,
    tools: bool,
) -> Result<Value, String> {
    if let Some(v) = schema.and_then(|s| call_kept(cfg, model, system, user, s, tools)) {
        return Ok(v);
    }
    let mut errors = Vec::new();
    for login in ranked(cfg, model) {
        if login.left == Some(0.0) && login.detail == "hit a limit" {
            errors.push(format!("{}: hit a limit", login.name));
            continue;
        }
        let t = Instant::now();
        let mut cmd = command(cfg, &login, model, system, "json", tools);
        if let Some(s) = schema {
            cmd.args(["--json-schema", &s.to_string()]);
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return Err(format!("{}: {e}", cfg.claude.binary)),
        };
        feed(&mut child, user);
        let (out, err) = match finish(child, cfg.claude.timeout) {
            Ok(r) => r,
            Err(e) => {
                errors.push(format!("{}: {e}", login.name));
                continue;
            }
        };
        let v: Value = match serde_json::from_slice(&out) {
            Ok(v) => v,
            Err(_) => {
                let text = String::from_utf8_lossy(&out);
                let short: String = format!("{} {}", text.trim(), err.trim()).chars().take(200).collect();
                if looks_limited(&short) {
                    mark_limited(&login.name);
                }
                errors.push(format!("{}: {short}", login.name));
                continue;
            }
        };
        let result = v.get("result").and_then(Value::as_str).unwrap_or("").to_string();
        if v.get("is_error").and_then(Value::as_bool).unwrap_or(false) {
            if looks_limited(&result) {
                mark_limited(&login.name);
            }
            errors.push(format!("{}: {}", login.name, result.chars().take(200).collect::<String>()));
            continue;
        }
        eprintln!("claude: {model} via {} in {} ms", login.name, t.elapsed().as_millis());
        crate::llm::set_brain(format!("claude {model} ({})", login.name));
        return Ok(v);
    }
    Err(format!("claude: {}", if errors.is_empty() { "no login".to_string() } else { errors.join("; ") }))
}

/// A reply constrained to `schema` (Claude Code's structured output).
pub fn chat_json(
    cfg: &Config,
    model: &str,
    system: &str,
    user: &str,
    schema: &Value,
    tools: bool,
) -> Result<Value, String> {
    let v = call(cfg, model, system, user, Some(schema), tools)?;
    if let Some(o) = v.get("structured_output").filter(|o| o.is_object()) {
        return Ok(o.clone());
    }
    let text = v.get("result").and_then(Value::as_str).unwrap_or("");
    crate::llm::extract_json(text).ok_or_else(|| {
        let short: String = text.chars().take(200).collect();
        format!("claude ({model}): reply is not JSON: {short:?}")
    })
}

/// Streams plain text: `on_text` gets each piece as it arrives and returns false to stop.
/// Fails over to the next login only while nothing has been streamed yet.
pub fn stream(
    cfg: &Config,
    model: &str,
    system: &str,
    user: &str,
    mut on_text: impl FnMut(&str) -> bool,
) -> Result<(), String> {
    let mut errors = Vec::new();
    for login in ranked(cfg, model) {
        if login.left == Some(0.0) && login.detail == "hit a limit" {
            continue;
        }
        let mut cmd = command(cfg, &login, model, system, "stream-json", false);
        cmd.args(["--verbose", "--include-partial-messages"]);
        let mut child = cmd.spawn().map_err(|e| format!("{}: {e}", cfg.claude.binary))?;
        feed(&mut child, user);
        let Some(stdout) = child.stdout.take() else { continue };
        let deadline = Instant::now() + Duration::from_secs(cfg.claude.timeout.max(180));
        let mut streamed = false;
        let mut failure: Option<String> = None;
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if Instant::now() > deadline {
                failure = Some("took too long".into());
                break;
            }
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            match v.get("type").and_then(Value::as_str) {
                Some("stream_event") => {
                    if v.pointer("/event/delta/type").and_then(Value::as_str) == Some("text_delta") {
                        if let Some(t) = v.pointer("/event/delta/text").and_then(Value::as_str) {
                            streamed = true;
                            if !on_text(t) {
                                let _ = child.kill();
                                let _ = child.wait();
                                return Ok(());
                            }
                        }
                    }
                }
                Some("result") if v.get("is_error").and_then(Value::as_bool).unwrap_or(false) => {
                    let r = v.get("result").and_then(Value::as_str).unwrap_or("error").to_string();
                    if looks_limited(&r) {
                        mark_limited(&login.name);
                    }
                    failure = Some(r);
                }
                _ => {}
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        match failure {
            None if streamed => {
                crate::llm::set_brain(format!("claude {model} ({})", login.name));
                return Ok(());
            }
            None => errors.push(format!("{}: no text", login.name)),
            Some(e) if streamed => return Err(format!("claude ({model}): {e}")),
            Some(e) => errors.push(format!("{}: {}", login.name, e.chars().take(200).collect::<String>())),
        }
    }
    Err(format!("claude: {}", if errors.is_empty() { "no login".to_string() } else { errors.join("; ") }))
}

/// `consensus usage`: every login and what it has left; first = the one MAGI uses next.
pub fn cmd_usage(cfg: &Config, speak: bool) -> i32 {
    if !cfg.claude.enabled {
        println!("Claude is off ([claude] enabled = false): everything runs on {}", cfg.endpoint.url);
        return 0;
    }
    // a fresh look, not the cache
    let _ = std::fs::remove_file(cache_path());
    let model = cfg.claude.model.as_str();
    let list = ranked(cfg, model);
    let mut words = Vec::new();
    for (i, l) in list.iter().enumerate() {
        let left = l.left.map(|x| format!("{x:.0}% left")).unwrap_or_else(|| "unknown".into());
        println!("{} {:<10} {left:<10} {}", if i == 0 { "→" } else { " " }, l.name, l.detail);
        words.push(match l.left {
            Some(x) => format!("{} has {x:.0} percent left", l.name),
            None => format!("{} is unknown", l.name),
        });
    }
    if speak {
        let first = list.first().map(|l| l.name.clone()).unwrap_or_default();
        let text = format!("{}. I'm using {first}.", words.join(", "));
        crate::out::speak_in(cfg, &text, "en");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fullest_limit_wins() {
        let v = json!({"limits": [
            {"kind": "session", "percent": 35},
            {"kind": "weekly_all", "percent": 23},
            {"kind": "weekly_scoped", "percent": 90, "scope": {"model": {"display_name": "Fable"}}}
        ]});
        assert_eq!(used_percent(&v, "sonnet").unwrap().0, 35.0);
        assert_eq!(used_percent(&v, "claude-fable-5-1").unwrap().0, 90.0);
        let old = json!({"five_hour": {"utilization": 10.0}, "seven_day": {"utilization": 100.0}});
        assert_eq!(used_percent(&old, "sonnet").unwrap(), (100.0, "week".to_string()));
        assert!(used_percent(&json!({}), "sonnet").is_none());
    }

    #[test]
    fn limit_messages() {
        assert!(looks_limited("You've hit your 5-hour limit · resets 10pm"));
        assert!(looks_limited("Claude AI usage limit reached|1733"));
        assert!(!looks_limited("Not logged in"));
    }

    #[test]
    fn routes_claude_models_only() {
        let mut c = config::parse(None).unwrap();
        c.claude.enabled = true;
        c.claude.model = "sonnet".into();
        assert_eq!(route(&c, "claude"), Some("sonnet"));
        assert_eq!(route(&c, "claude:opus"), Some("opus"));
        assert_eq!(route(&c, "fast"), None);
        c.claude.enabled = false;
        assert_eq!(route(&c, "claude"), None);
    }
}
