//! consensus: three LLM units vote on every action; it runs only with enough approvals.

mod claude;
mod config;
mod council;
mod ears;
mod exec;
mod fast;
mod g2p;
mod hush;
mod llm;
mod memory;
mod mic;
mod out;
mod ptt;
mod rules;
mod voice;
mod write;

use config::Config;
use council::Action;
use out::{Card, Fmt};
use serde_json::json;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const HELP: &str = "\
consensus: a local assistant where three LLM units vote on every action

USAGE
  consensus ask [--dry-run] [--quiet] [--vote] [--lang CODE] TEXT...
                                                your own [[commands]] run at once; anything else
                                                is planned, voted on, and run if approved
  consensus ptt start|stop|toggle|cancel        push to talk (bind start on press, stop on release)
  consensus ears run|on|off|toggle|status       always-on listening for the wake word (run = daemon)
  consensus ears test FILE.wav                  where the wake word is heard in a 16 kHz mono WAV
  consensus ears debug on|off                   save every burst of speech (last 40) to tune the wake word
  consensus commands                            the fast phrases, as configured
  consensus repl [--dry-run] [--quiet]          type requests, one per line (keeps one Claude session open)
  consensus check COMMAND...                    hard rules only, no models
  consensus hear FILE.wav                       transcribe only (tests the speech endpoint)
  consensus write [--send] -- BRIEF             compose text (an essay, a reply...) and type it into the focused window; --stop ends it
  consensus hush                                cut MAGI off: stop her voice, drop what she is doing, stop a writer
  consensus log [N]                             last N decisions (default 10)
  consensus say [--sid N] [--lang en|zh] [--speed X]  speak stdin with the Kokoro voice ([speak])
  consensus tts serve                           keep the Kokoro voice loaded for `say` (a user service)
  consensus usage [--say]                       Claude logins and the usage each has left (first = used next)
  consensus mic on|off|toggle|status|watch      her voice in your microphone, so a call hears her too
  consensus forget [all]                        clear the conversation memory (all: standing notes too)
  consensus notes                               standing notes (from now on…, remember…)
  consensus config                              config path + effective settings

  --dry-run   vote but never run the command
  --quiet     no voice (the card still shows)
  --vote      skip the fast path: always plan and vote
  --lang      the language TEXT was spoken in (sv, zh, ...), as if it came from the microphone

Config: $XDG_CONFIG_HOME/magi-consensus/config.toml (MAGI_CONSENSUS_CONFIG overrides)
Log:    $XDG_STATE_HOME/magi-consensus/votes.jsonl";

fn now_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

#[derive(Clone)]
struct Opts {
    dry_run: bool,
    quiet: bool,
    source: &'static str,
    vote: bool,
    /// run the planner's command after the hard rules without a council vote (wake-word requests)
    skip_vote: bool,
    /// language the request was spoken in (Whisper's code; "" = typed or unknown)
    lang: String,
}

/// Every request goes here: your own phrases first, the council for everything else.
fn handle(cfg: &Config, request: &str, o: &Opts) -> i32 {
    if !o.vote {
        if let Some(steps) = fast::plan(cfg, request) {
            return run_fast(cfg, request, &steps, o);
        }
    }
    decide(cfg, request, o)
}

fn run_fast(cfg: &Config, request: &str, steps: &[fast::Step], o: &Opts) -> i32 {
    let f = Fmt(&cfg.notify);
    let t0 = Instant::now();
    println!("request : {request}");
    for s in steps {
        println!("fast    : {}  →  {}", s.phrase, cfg.commands[s.command].run);
    }
    let mut record = json!({"t": now_ms(), "source": o.source, "request": request, "dry_run": o.dry_run,
        "fast": steps.iter().map(|s| json!({"phrase": s.phrase, "run": cfg.commands[s.command].run})).collect::<Vec<_>>()});
    if o.dry_run {
        return 0;
    }
    let rep = fast::run(cfg, steps);
    memory::add(cfg, request, &format!("(did: {}) {}", rep.lines.join("; "), rep.speech.join(" ")));
    record["result"] = json!(if rep.ok { "fast" } else { "fast-failed" });
    record["lines"] = json!(rep.lines);
    record["ms"] = json!(t0.elapsed().as_millis());
    out::log(&record);
    let mut c = Card::new(if rep.ok { "done" } else { "failed" });
    c.lines.push(f.color("dim", &format!("“{request}”")));
    c.lines.extend(rep.lines.iter().map(|l| f.color(if l.starts_with('✓') { "approve" } else { "deny" }, l)));
    c.critical = !rep.ok;
    out::card_for(cfg, &c, if rep.ok { 2500 } else { cfg.notify.timeout_ms });
    for l in &rep.lines {
        println!("{l}");
    }
    if !o.quiet {
        if rep.speech.is_empty() {
            if !cfg.fast.done_sound.trim().is_empty() {
                let _ = std::process::Command::new("sh")
                    .args(["-c", &config::expand_cmd(&cfg.fast.done_sound)])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        } else {
            out::speak(cfg, &rep.speech.join(" "));
        }
    }
    if rep.ok {
        0
    } else {
        1
    }
}

fn cmd_ears(cfg: &Config, what: &str, rest: &[String]) -> i32 {
    let note = |t: &str| {
        let mut c = Card::new(t);
        c.lines.push(Fmt(&cfg.notify).color("dim", "always-on listening"));
        out::card_for(cfg, &c, 2500);
    };
    match what {
        "run" => {
            // a long-running process: keep Claude sessions open, the planner's ready before the first "MAGI"
            claude::keep_sessions();
            let c0 = cfg.clone();
            std::thread::spawn(move || council::prewarm(&c0));
            let c2 = cfg.clone();
            match ears::run(cfg, move |text: &str, lang: &str| {
                let o = Opts {
                    dry_run: false,
                    quiet: false,
                    source: "ears",
                    vote: false,
                    skip_vote: !c2.ears.vote,
                    lang: lang.to_string(),
                };
                handle(&c2, text, &o);
            }) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("ears: {e}");
                    1
                }
            }
        }
        "on" | "off" | "toggle" => {
            let pause = match what {
                "on" => false,
                "off" => true,
                _ => !ears::paused(),
            };
            match ears::set_paused(pause) {
                Ok(()) => {
                    note(if pause { "ears off" } else { "ears on" });
                    println!("{}", if pause { "paused" } else { "listening" });
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
        "status" => {
            println!("{}", if ears::paused() { "paused" } else { "listening" });
            0
        }
        "debug" => {
            let on = rest.first().map(String::as_str) != Some("off");
            let f = ears::debug_flag();
            let r = if on {
                std::fs::create_dir_all(f.parent().unwrap()).and_then(|_| std::fs::write(&f, ""))
            } else {
                std::fs::remove_file(&f)
                    .or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) })
            };
            match r {
                Ok(()) => {
                    println!("debug {}: {}", if on { "on" } else { "off" }, ears::debug_dir().display());
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
        "test" => {
            let Some(path) = rest.first() else {
                eprintln!("usage: consensus ears test FILE.wav");
                return 64;
            };
            let pcm = match std::fs::read(path).map_err(|e| e.to_string()).and_then(|b| ears::read_wav(&b)) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("{path}: {e}");
                    return 1;
                }
            };
            let dir = config::expand(&cfg.ears.model_dir);
            if let Ok(lines) = ears::keyword_lines(&dir, &cfg.ears.keywords) {
                for l in lines {
                    eprintln!("keyword: {l}");
                }
            }
            match ears::spot_file(cfg, &pcm) {
                Ok(hits) if hits.is_empty() => {
                    println!("no wake word heard");
                    1
                }
                Ok(hits) => {
                    for (t, k) in hits {
                        println!("{t:6.2} s  {k}");
                    }
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
        _ => {
            eprintln!("usage: consensus ears run|on|off|toggle|status|test FILE.wav|debug on|off");
            64
        }
    }
}

fn cmd_commands(cfg: &Config) -> i32 {
    for c in &cfg.commands {
        println!("{}", c.say.join("  ·  "));
        println!("    → {}", c.run);
    }
    if !cfg.apps.is_empty() {
        println!();
        for a in &cfg.apps {
            let aka = if a.aliases.is_empty() { String::new() } else { format!(" ({})", a.aliases.join(", ")) };
            println!("app {}{aka}", a.name);
        }
    }
    0
}

/// The whole pipeline for one request. Returns the process exit code.
fn decide(cfg: &Config, request: &str, o: &Opts) -> i32 {
    let f = Fmt(&cfg.notify);
    let t0 = Instant::now();
    let mut record = json!({"t": now_ms(), "source": o.source, "request": request, "dry_run": o.dry_run});
    // a newer "MAGI" (or the talk key) after this point cuts this request off: no command, no voice
    let started = hush::now();
    let cut_off = || hush::interrupted_since(started);
    let say_in = |text: &str, lang: &str| {
        if !o.quiet && !cut_off() {
            out::speak_in(cfg, text, lang);
        }
    };
    let say = |text: &str| say_in(text, "en");

    let mut thinking = Card::new("deliberating");
    thinking.lines.push(f.plain(&format!("“{request}”")));
    out::card(cfg, &thinking);

    let context = exec::context(cfg);
    let history = memory::recent(cfg);
    record["lang"] = json!(o.lang);
    let action: Action = match council::plan(cfg, request, &o.lang, &context, &history) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("planner: {e}");
            let mut c = Card::new("planner failed");
            c.lines.push(f.color("deny", &e));
            c.critical = true;
            out::card(cfg, &c);
            record["error"] = json!(format!("planner: {e}"));
            record["ms"] = json!(t0.elapsed().as_millis());
            out::log(&record);
            say("The planner failed.");
            return 1;
        }
    };
    record["action"] = json!(action);
    record["brain"] = json!(llm::last_brain());
    println!("request : {request}");
    println!("brain   : {}", llm::last_brain());
    if cut_off() {
        println!("INTERRUPTED: a newer request came in while planning");
        record["result"] = json!("interrupted");
        record["ms"] = json!(t0.elapsed().as_millis());
        out::log(&record);
        return 4;
    }
    let noted = if o.dry_run {
        vec![]
    } else {
        let mut n = memory::update_notes(cfg, request, &action.remember, &action.forget);
        n.extend(memory::update_language_rule(
            cfg,
            request,
            o.lang.split(',').next().unwrap_or(""),
            &action.rule_heard,
            &action.rule_reply,
        ));
        n
    };
    for n in &noted {
        println!("notes   : {n}");
    }
    if o.dry_run && !(action.remember.is_empty() && action.forget.is_empty()) {
        println!("notes   : would remember {:?} / forget {:?}", action.remember, action.forget);
    }

    if action.kind != "shell" {
        println!("{:<8}: {}", action.kind, action.reply);
        let mut c = Card::new(if action.kind == "answer" { "answer" } else { "no action" });
        c.lines.push(f.color("dim", &format!("“{request}”")));
        c.lines.push(f.plain(&action.reply));
        c.lines.extend(noted.iter().map(|n| f.color("accent", n)));
        out::card(cfg, &c);
        record["result"] = json!(action.kind);
        record["ms"] = json!(t0.elapsed().as_millis());
        out::log(&record);
        if !o.dry_run {
            memory::add(cfg, request, &action.reply);
        }
        say_in(&action.reply, &action.reply_language);
        return 0;
    }

    println!("command : {}", action.command);
    println!("why     : {}", action.why);

    // hard rules: no vote
    match rules::check(&cfg.rules, &action.command) {
        Ok(rules::Verdict::Pass) => {}
        Ok(rules::Verdict::Refuse(why)) | Err(why) => {
            println!("REFUSED : {why}");
            let mut c = Card::new("refused by rule");
            c.lines.push(f.command(&action.command));
            c.lines.push(f.bold("deny", &why));
            c.critical = true;
            out::card(cfg, &c);
            record["result"] = json!("refused");
            record["rule"] = json!(why);
            record["ms"] = json!(t0.elapsed().as_millis());
            out::log(&record);
            say("Refused. That breaks a hard rule.");
            return 3;
        }
    }

    let ballots = if o.skip_vote {
        Vec::new()
    } else {
        let mut voting = Card::new("voting");
        voting.lines.push(f.color("dim", &format!("“{request}”")));
        voting.lines.push(f.command(&action.command));
        out::card(cfg, &voting);
        council::vote(cfg, request, &action, &context)
    };
    let yes = council::approvals(&ballots);
    let n = ballots.len();
    let approved = o.skip_vote || yes >= cfg.vote.needed;
    record["voted"] = json!(!o.skip_vote);
    for b in &ballots {
        println!("{:<9} {:<7} {} ({} ms)", b.unit, if b.approve { "APPROVE" } else { "DENY" }, b.reason, b.ms);
    }
    record["votes"] = json!(ballots);
    record["approved"] = json!(approved);

    let mut c = Card::new(if o.skip_vote {
        "RUN (no vote)".to_string()
    } else if approved {
        format!("APPROVED {yes}/{n}")
    } else {
        format!("DENIED {yes}/{n}")
    });
    c.lines.push(f.command(&action.command));
    c.lines.extend(ballots.iter().map(|b| f.ballot(b)));

    if !approved {
        println!("DENIED  : {yes}/{n}");
        out::card(cfg, &c);
        record["result"] = json!("denied");
        record["ms"] = json!(t0.elapsed().as_millis());
        out::log(&record);
        let reason = ballots
            .iter()
            .find(|b| !b.approve && !b.error)
            .map(|b| format!("{} says: {}", title_case(&b.unit), b.reason))
            .unwrap_or_default();
        memory::add(cfg, request, &format!("(proposed `{}`, denied by the vote) {reason}", action.command));
        say(&format!("Denied, {yes} of {n}. {reason}"));
        return 2;
    }

    if o.dry_run {
        println!("APPROVED: {yes}/{n} (dry run, not run)");
        c.lines.push(f.color("dim", "dry run: not executed"));
        out::card(cfg, &c);
        record["result"] = json!("approved-dry-run");
        record["ms"] = json!(t0.elapsed().as_millis());
        out::log(&record);
        say(&format!("Approved, {yes} of {n}. Dry run, so nothing ran."));
        return 0;
    }

    // `consensus write` reads these to write in the user's own words and language
    std::env::set_var("CONSENSUS_REQUEST", request);
    std::env::set_var("CONSENSUS_LANG", &o.lang);
    if cut_off() {
        println!("INTERRUPTED: not run");
        record["result"] = json!("interrupted");
        record["ms"] = json!(t0.elapsed().as_millis());
        out::log(&record);
        return 4;
    }
    let res = exec::run(&cfg.run, &action.command, Duration::from_secs(cfg.run.timeout));
    let private = rules::is_private(&cfg.run.private, &action.command);
    println!("APPROVED: {yes}/{n} → exit {:?} in {} ms", res.code, res.ms);
    if !res.stdout.is_empty() {
        println!("{}", res.stdout);
    }
    if !res.stderr.is_empty() {
        eprintln!("{}", res.stderr);
    }
    let spoken = if res.ok() {
        let mut s = action.reply.clone();
        if action.speak_output && !res.stdout.is_empty() {
            let long = res.stdout.chars().count() > 160 || res.stdout.trim().lines().count() > 1;
            let told = if cfg.voice.digest_output && long && !private && !cut_off() {
                match council::digest(cfg, request, &action.reply, &res.stdout, &action.reply_language) {
                    Ok(t) => Some(t),
                    Err(e) => {
                        eprintln!("digest: {e}");
                        None
                    }
                }
            } else {
                None
            };
            s = match told {
                Some(t) => t,
                None => {
                    let outp: String = res.stdout.chars().take(cfg.voice.speak_output_chars).collect();
                    if s.is_empty() {
                        outp
                    } else {
                        format!("{s} {outp}")
                    }
                }
            };
        }
        if s.is_empty() {
            "Done.".to_string()
        } else {
            s
        }
    } else if res.timed_out {
        "That timed out.".to_string()
    } else {
        let first = res.stderr.lines().next().unwrap_or("").chars().take(120).collect::<String>();
        format!("That failed. {first}")
    };
    let tail = if res.ok() {
        let first = if private { "(private)" } else { res.stdout.lines().next().unwrap_or("") };
        if res.stdout.is_empty() {
            f.color("approve", "done")
        } else {
            f.color("dim", &format!("→ {}", first.chars().take(120).collect::<String>()))
        }
    } else {
        f.color("deny", &format!("failed (exit {:?}): {}", res.code, res.stderr.lines().next().unwrap_or("")))
    };
    c.lines.push(tail);
    c.critical = !res.ok();
    out::card(cfg, &c);
    record["result"] = json!(if res.ok() { "ran" } else { "failed" });
    record["run"] = json!(if private { res.redacted() } else { res.clone() });
    record["ms"] = json!(t0.elapsed().as_millis());
    out::log(&record);
    memory::add(cfg, request, &format!("(ran `{}`) {spoken}", action.command));
    say_in(&spoken, if res.ok() { &action.reply_language } else { "en" });
    code_of(&res)
}

fn code_of(r: &exec::Outcome) -> i32 {
    if r.ok() {
        0
    } else {
        4
    }
}

fn title_case(s: &str) -> String {
    let lower = s.to_lowercase();
    let mut c = lower.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

fn cmd_ptt(cfg: &Config, what: &str, o_pid: Option<&str>, o: &mut Opts) -> i32 {
    let f = Fmt(&cfg.notify);
    let stop = |o: &Opts| -> i32 {
        let Some(pid) = ptt::claim() else {
            return 0; // already stopped (release after a toggle-stop, or the watcher got it first)
        };
        let mut c = Card::new("transcribing…");
        c.lines.push(f.color("dim", "heard you, writing it down"));
        out::card(cfg, &c);
        match ptt::finish(cfg, pid) {
            Ok(Some(heard)) => {
                let o = Opts { lang: heard.langs.join(","), ..o.clone() };
                handle(cfg, &heard.text, &o)
            }
            Ok(None) => {
                let mut c = Card::new("heard nothing");
                c.lines.push(f.color("dim", "too quiet or empty: nothing to vote on"));
                out::card(cfg, &c);
                0
            }
            Err(e) => {
                let mut c = Card::new("speech failed");
                c.lines.push(f.color("deny", &e));
                c.critical = true;
                out::card(cfg, &c);
                eprintln!("{e}");
                1
            }
        }
    };
    o.source = "voice";
    match what {
        "start" | "toggle" if ptt::recording().is_some() => stop(o),
        "start" | "toggle" => match ptt::start(cfg) {
            Ok(()) => {
                let mut c = Card::new("listening…");
                c.lines.push(f.color("accent", "speak, then release"));
                out::card(cfg, &c);
                // recording runs on its own: load the speech model while they talk
                llm::warm_now(&cfg.endpoint);
                0
            }
            Err(e) => {
                eprintln!("{e}");
                1
            }
        },
        "stop" => stop(o),
        // started by `ptt start`: catches a lost key release and recordings that hit max_seconds
        "watch" => match o_pid.and_then(|p| p.parse::<u32>().ok()) {
            Some(pid) if ptt::watch(cfg, pid) => stop(o),
            Some(_) => 0,
            None => 64,
        },
        "cancel" => {
            ptt::cancel();
            0
        }
        _ => {
            eprintln!("usage: consensus ptt start|stop|toggle|cancel");
            64
        }
    }
}

fn cmd_log(n: usize) -> i32 {
    let path = config::state_dir().join("votes.jsonl");
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    for l in &lines[lines.len().saturating_sub(n)..] {
        let v: serde_json::Value = match serde_json::from_str(l) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let s = |p: &str| v.pointer(p).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let votes = v
            .get("votes")
            .and_then(|x| x.as_array())
            .map(|a| a.iter().map(|b| if b["approve"].as_bool() == Some(true) { "✓" } else { "✗" }).collect::<String>())
            .unwrap_or_default();
        println!(
            "{:<17} {:<4} {:<9} {}  {}",
            s("/result"),
            votes,
            s("/action/kind"),
            s("/request"),
            if s("/action/command").is_empty() { String::new() } else { format!("$ {}", s("/action/command")) }
        );
    }
    0
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(sub) = args.first().map(String::as_str) else {
        println!("{HELP}");
        std::process::exit(64);
    };
    if matches!(sub, "-h" | "--help" | "help") {
        println!("{HELP}");
        return;
    }
    if matches!(sub, "-V" | "--version") {
        println!("consensus {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let cfg = match config::load() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(78);
        }
    };
    let mut o =
        Opts { dry_run: false, quiet: false, source: "text", vote: false, skip_vote: false, lang: String::new() };
    let mut rest: Vec<String> = Vec::new();
    let mut it = args[1..].iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--lang" => o.lang = it.next().cloned().unwrap_or_default(),
            "--dry-run" | "-n" => o.dry_run = true,
            "--quiet" | "-q" => o.quiet = true,
            "--vote" => o.vote = true,
            _ => rest.push(a.clone()),
        }
    }
    let code = match sub {
        "ask" => {
            let text = rest.join(" ");
            if text.trim().is_empty() {
                eprintln!("usage: consensus ask TEXT...");
                64
            } else {
                handle(&cfg, text.trim(), &o)
            }
        }
        "ears" => cmd_ears(&cfg, rest.first().map(String::as_str).unwrap_or("status"), rest.get(1..).unwrap_or(&[])),
        "commands" => cmd_commands(&cfg),
        // one request per line on stdin, with the voice path's kept Claude session (typing to MAGI, tests)
        "repl" => {
            claude::keep_sessions();
            council::prewarm(&cfg);
            let o = Opts { source: "repl", ..o.clone() };
            for line in std::io::stdin().lines().map_while(Result::ok) {
                let t = line.trim();
                if !t.is_empty() {
                    handle(&cfg, t, &o);
                }
            }
            0
        }
        "forget" => {
            memory::clear();
            println!("conversation forgotten");
            if rest.first().is_some_and(|a| a == "all" || a == "notes") {
                memory::clear_notes();
                println!("standing notes forgotten");
            }
            0
        }
        "notes" => {
            for n in memory::notes() {
                println!("- {n}");
            }
            for (heard, reply) in memory::language_rules() {
                println!("- answer {} in {}", council::language_name(&heard), council::language_name(&reply));
            }
            0
        }
        "ptt" => {
            cmd_ptt(&cfg, rest.first().map(String::as_str).unwrap_or("toggle"), rest.get(1).map(String::as_str), &mut o)
        }
        "check" => match rules::check(&cfg.rules, &rest.join(" ")) {
            Ok(rules::Verdict::Pass) => {
                println!("pass (would go to the vote)");
                0
            }
            Ok(rules::Verdict::Refuse(w)) | Err(w) => {
                println!("refused: {w}");
                3
            }
        },
        "hear" => match rest.first().map(std::fs::read) {
            Some(Ok(wav)) => match llm::transcribe(&cfg.endpoint, &wav, &cfg.voice) {
                Ok(t) => {
                    println!("{} [{}]", t.text, if t.langs.is_empty() { "?".to_string() } else { t.langs.join(",") });
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            },
            Some(Err(e)) => {
                eprintln!("{e}");
                66
            }
            None => {
                eprintln!("usage: consensus hear FILE.wav");
                64
            }
        },
        "write" => write::cmd(&cfg, &rest),
        "hush" => {
            let voice = hush::interrupt();
            let writer = write::stop_running();
            println!(
                "{}",
                match (voice, writer) {
                    (false, false) => "interrupted (nothing was speaking or typing)",
                    (true, false) => "interrupted: voice cut off",
                    (false, true) => "interrupted: writer stopped",
                    (true, true) => "interrupted: voice cut off, writer stopped",
                }
            );
            0
        }
        "log" => cmd_log(rest.first().and_then(|n| n.parse().ok()).unwrap_or(10)),
        // `--lang` is taken by the parser above: hand it back (zh replies were read the English way)
        "say" => {
            let mut a = rest.clone();
            if !o.lang.is_empty() {
                a.extend(["--lang".to_string(), o.lang.clone()]);
            }
            voice::cmd_say(&cfg, &a)
        }
        "tts" => match rest.first().map(String::as_str) {
            Some("serve") => match voice::serve(&cfg) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("tts: {e}");
                    1
                }
            },
            _ => {
                eprintln!("usage: consensus tts serve");
                64
            }
        },
        "usage" => claude::cmd_usage(&cfg, rest.iter().any(|a| a == "--say")),
        "mic" => mic::cmd(&cfg, rest.first().map(String::as_str).unwrap_or("status"), o.quiet),
        "config" => {
            println!("# {}", config::config_path().display());
            println!(
                "claude {} ({} {}, {} logins, fallback {:?}) · mic {}",
                if cfg.claude.enabled { "on" } else { "off" },
                cfg.claude.model,
                cfg.claude.effort,
                cfg.claude.accounts.len().max(1),
                cfg.claude.fallback_model,
                if cfg.mic.from.is_empty() {
                    "off".to_string()
                } else {
                    format!("{} → {}", cfg.mic.from, cfg.mic.into)
                }
            );
            println!(
                "endpoint {} · planner {} · units {} · needed {}",
                cfg.endpoint.url,
                cfg.planner.model,
                cfg.units.iter().map(|u| format!("{}={}", u.name, u.model)).collect::<Vec<_>>().join(" "),
                cfg.vote.needed
            );
            println!(
                "tools {} · context commands {} · allowlist {} · tts {}",
                cfg.tools.len(),
                cfg.context.commands.len(),
                cfg.rules.allow.len(),
                if cfg.voice.tts.is_empty() { "off" } else { "on" }
            );
            0
        }
        _ => {
            eprintln!("unknown command {sub:?}\n\n{HELP}");
            64
        }
    };
    std::process::exit(code);
}
