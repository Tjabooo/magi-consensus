//! Her voice in your microphone: while on, the output ports of `[mic] from` (a copy of the TTS sink) are
//! linked into the input ports of `[mic] into` (the source your call app records), so the people in the
//! call hear her too. WirePlumber won't link a stream into a virtual source on its own, so this keeps the
//! links itself (`watch`, also run by the ears daemon): after a PipeWire or Easy Effects restart they
//! come back within `check_s` seconds.

use crate::config::{self, Config};
use std::collections::BTreeSet;
use std::process::Command;
use std::time::Duration;

fn state_path() -> std::path::PathBuf {
    config::state_dir().join("mic.json")
}

pub fn is_on(cfg: &Config) -> bool {
    std::fs::read_to_string(state_path())
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.get("on").and_then(serde_json::Value::as_bool))
        .unwrap_or(cfg.mic.default_on)
}

fn set_on(on: bool) {
    let p = state_path();
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(p, serde_json::json!({ "on": on }).to_string());
}

fn pw_link(args: &[&str]) -> Result<String, String> {
    let out = Command::new("pw-link").args(args).output().map_err(|e| format!("pw-link: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// Ports of `node` from a `pw-link -o` / `-i` listing.
pub fn ports_of(listing: &str, node: &str) -> Vec<String> {
    let prefix = format!("{node}:");
    listing.lines().map(str::trim).filter(|l| l.starts_with(&prefix)).map(str::to_string).collect()
}

/// (output port, input port) pairs from a `pw-link -l` listing.
pub fn links_in(listing: &str) -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    let mut port = String::new();
    for l in listing.lines() {
        let t = l.trim();
        if let Some(to) = t.strip_prefix("|->") {
            out.insert((port.clone(), to.trim().to_string()));
        } else if let Some(from) = t.strip_prefix("|<-") {
            out.insert((from.trim().to_string(), port.clone()));
        } else if !t.is_empty() {
            port = t.to_string();
        }
    }
    out
}

fn channel(port: &str) -> &str {
    port.rsplit_once('_').map(|(_, c)| c).unwrap_or(port)
}

/// Which output goes into which input: same channel (FL → FL), or everything into a single input.
pub fn pairs(outs: &[String], ins: &[String]) -> Vec<(String, String)> {
    let mut v = Vec::new();
    for o in outs {
        let to = if ins.len() == 1 { ins.first() } else { ins.iter().find(|i| channel(i) == channel(o)) };
        if let Some(i) = to {
            v.push((o.clone(), i.clone()));
        }
    }
    v
}

/// Makes the links match `on`. Returns how many links changed; Err when a node is missing.
pub fn apply(cfg: &Config, on: bool) -> Result<usize, String> {
    let m = &cfg.mic;
    if m.from.is_empty() || m.into.is_empty() {
        return Err("[mic] from/into are not set".into());
    }
    let outs = ports_of(&pw_link(&["-o"])?, &m.from);
    let ins = ports_of(&pw_link(&["-i"])?, &m.into);
    let existing = links_in(&pw_link(&["-l"])?);
    let mut changed = 0;
    if on {
        if outs.is_empty() {
            return Err(format!("no output ports on {:?} (is its PipeWire module running?)", m.from));
        }
        if ins.is_empty() {
            return Err(format!("no input ports on {:?}", m.into));
        }
        for (o, i) in pairs(&outs, &ins) {
            if !existing.contains(&(o.clone(), i.clone())) {
                pw_link(&[&o, &i])?;
                changed += 1;
            }
        }
    } else {
        for (o, i) in existing.iter().filter(|(o, i)| outs.contains(o) && ins.contains(i)) {
            pw_link(&["-d", o, i])?;
            changed += 1;
        }
    }
    Ok(changed)
}

/// Keeps the links as switched (`consensus mic watch`, and a thread in the ears daemon).
pub fn keep(cfg: &Config) {
    if cfg.mic.from.is_empty() {
        return;
    }
    let mut last_err = String::new();
    loop {
        match apply(cfg, is_on(cfg)) {
            Ok(n) if n > 0 => {
                eprintln!("mic: {n} link(s) {}", if is_on(cfg) { "made" } else { "removed" });
                last_err.clear();
            }
            Ok(_) => last_err.clear(),
            Err(e) if e != last_err => {
                eprintln!("mic: {e}");
                last_err = e;
            }
            Err(_) => {}
        }
        std::thread::sleep(Duration::from_secs(cfg.mic.check_s.max(1)));
    }
}

pub fn cmd(cfg: &Config, what: &str, quiet: bool) -> i32 {
    if cfg.mic.from.is_empty() {
        eprintln!("[mic] is not set up (from/into in the config)");
        return 78;
    }
    let say = |t: &str| {
        if !quiet {
            crate::out::speak_in(cfg, t, "en");
        }
    };
    let switch = |on: bool| -> i32 {
        set_on(on);
        match apply(cfg, on) {
            Ok(_) => {
                println!("mic {}", if on { "on: they hear her" } else { "off: only you hear her" });
                say(if on {
                    "I'm on your mic now, everyone can hear me."
                } else {
                    "Off your mic. Only you can hear me now."
                });
                0
            }
            Err(e) => {
                eprintln!("mic: {e}");
                1
            }
        }
    };
    match what {
        "on" => switch(true),
        "off" => switch(false),
        "toggle" => switch(!is_on(cfg)),
        "status" => {
            let linked = pw_link(&["-l"]).map(|l| {
                let outs = ports_of(&pw_link(&["-o"]).unwrap_or_default(), &cfg.mic.from);
                links_in(&l)
                    .iter()
                    .filter(|(o, i)| outs.contains(o) && i.starts_with(&format!("{}:", cfg.mic.into)))
                    .count()
            });
            println!(
                "mic {} ({} → {}, {} link(s) now)",
                if is_on(cfg) { "on" } else { "off" },
                cfg.mic.from,
                cfg.mic.into,
                linked.map(|n| n.to_string()).unwrap_or_else(|e| format!("? {e}"))
            );
            0
        }
        "watch" => {
            keep(cfg);
            0
        }
        _ => {
            eprintln!("usage: consensus mic on|off|toggle|status|watch");
            64
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_pw_link_listings() {
        let l = "magi_voice_mic:output_FL\n  |-> easyeffects_source:input_FL\nmagi_voice_mic:output_FR\n\
                 easyeffects_source:input_FL\n  |<- ee_sie_output_level:output_FL\n  |<- magi_voice_mic:output_FL\n";
        let links = links_in(l);
        assert!(links.contains(&("magi_voice_mic:output_FL".into(), "easyeffects_source:input_FL".into())));
        assert!(links.contains(&("ee_sie_output_level:output_FL".into(), "easyeffects_source:input_FL".into())));
        assert_eq!(links.len(), 2);
        let o = "magi_voice_mic:output_FL\nmagi_voice_mic:output_FR\nother:output_FL\n";
        assert_eq!(ports_of(o, "magi_voice_mic").len(), 2);
    }

    #[test]
    fn pairs_by_channel_or_into_mono() {
        let outs = vec!["v:output_FL".to_string(), "v:output_FR".to_string()];
        let stereo = vec!["m:input_FR".to_string(), "m:input_FL".to_string()];
        assert_eq!(
            pairs(&outs, &stereo),
            vec![("v:output_FL".into(), "m:input_FL".into()), ("v:output_FR".into(), "m:input_FR".into())]
        );
        let mono = vec!["m:input_MONO".to_string()];
        assert_eq!(pairs(&outs, &mono).len(), 2);
    }
}
