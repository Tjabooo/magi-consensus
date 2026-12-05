//! OpenAI-compatible client: chat completions with a JSON schema, and Whisper transcription.

use crate::config::{Config, Endpoint};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;

fn agent(timeout: u64) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(timeout)))
        .http_status_as_error(false)
        .build()
        .into()
}

fn url(ep: &Endpoint, path: &str) -> String {
    format!("{}{}", ep.url.trim_end_matches('/'), path)
}

fn finish(resp: Result<ureq::http::Response<ureq::Body>, ureq::Error>, what: &str) -> Result<Value, String> {
    let mut resp = resp.map_err(|e| format!("{what}: {e}"))?;
    let status = resp.status().as_u16();
    let text = resp.body_mut().read_to_string().map_err(|e| format!("{what}: reading reply: {e}"))?;
    if !(200..300).contains(&status) {
        let short: String = text.chars().take(300).collect();
        return Err(format!("{what}: HTTP {status}: {short}"));
    }
    serde_json::from_str(&text).map_err(|e| format!("{what}: bad JSON reply: {e}"))
}

/// First `{...}` object in a model reply (tolerates code fences and stray text).
pub fn extract_json(text: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(text.trim()) {
        if v.is_object() {
            return Some(v);
        }
    }
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    serde_json::from_str(&text[start..=end]).ok().filter(Value::is_object)
}

static BRAIN: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// Who answered the last chat call: "claude sonnet (claude-3)", "local fast (fallback)", ...
pub fn last_brain() -> String {
    BRAIN.lock().map(|b| b.clone()).unwrap_or_default()
}

pub fn set_brain(b: String) {
    if let Ok(mut g) = BRAIN.lock() {
        *g = b;
    }
}

/// One chat call constrained to `schema`. Claude models ("claude", "claude:opus") go through
/// `claude -p`; when no login answers, `[claude] fallback_model` on the local endpoint takes over.
#[allow(clippy::too_many_arguments)]
pub fn chat_json(
    cfg: &Config,
    model: &str,
    system: &str,
    user: &str,
    schema: &Value,
    temperature: f64,
    max_tokens: u32,
    tools: bool,
) -> Result<Value, String> {
    if let Some(m) = crate::claude::route(cfg, model) {
        match crate::claude::chat_json(cfg, m, system, user, schema, tools) {
            Ok(v) => return Ok(v),
            Err(e) if cfg.claude.fallback_model.is_empty() => return Err(e),
            Err(e) => {
                eprintln!("{e}; falling back to the local model {:?}", cfg.claude.fallback_model);
                let fb = &cfg.claude.fallback_model;
                let v = local_chat_json(&cfg.endpoint, fb, system, user, schema, temperature, max_tokens)?;
                set_brain(format!("local {fb} (fallback)"));
                return Ok(v);
            }
        }
    }
    let v = local_chat_json(&cfg.endpoint, model, system, user, schema, temperature, max_tokens)?;
    set_brain(format!("local {model}"));
    Ok(v)
}

/// One chat call to the OpenAI-compatible endpoint, constrained to `schema`.
pub fn local_chat_json(
    ep: &Endpoint,
    model: &str,
    system: &str,
    user: &str,
    schema: &Value,
    temperature: f64,
    max_tokens: u32,
) -> Result<Value, String> {
    let mut body = json!({
        "model": model,
        "messages": [{"role": "system", "content": system}, {"role": "user", "content": user}],
        "temperature": temperature,
        "max_tokens": max_tokens,
        "response_format": {"type": "json_schema", "json_schema": {"name": "reply", "strict": true, "schema": schema}},
    });
    for (k, v) in &ep.extra {
        body[k] = serde_json::to_value(v).map_err(|e| e.to_string())?;
    }
    let mut req = agent(ep.timeout).post(url(ep, "/v1/chat/completions"));
    if !ep.api_key.is_empty() {
        req = req.header("Authorization", &format!("Bearer {}", ep.api_key));
    }
    let out = finish(req.send_json(&body), &format!("chat ({model})"))?;
    let content = out.pointer("/choices/0/message/content").and_then(Value::as_str).unwrap_or("");
    extract_json(content).ok_or_else(|| {
        let short: String = content.chars().take(200).collect();
        format!("chat ({model}): reply is not JSON: {short:?}")
    })
}

/// Ask the server to load the speech model now (`endpoint.warm_path`), in the background: the
/// load overlaps with the user still talking. Errors are only logged.
pub fn warm(ep: &Endpoint) {
    if ep.warm_path.is_empty() {
        return;
    }
    let ep = ep.clone();
    std::thread::spawn(move || warm_now(&ep));
}

/// `warm`, waiting for the answer (for short-lived processes such as `ptt start`).
pub fn warm_now(ep: &Endpoint) {
    if ep.warm_path.is_empty() {
        return;
    }
    {
        let t = std::time::Instant::now();
        let body = if ep.warm_body.trim().is_empty() { "{}".to_string() } else { ep.warm_body.clone() };
        let mut req = agent(ep.timeout).post(url(ep, &ep.warm_path)).header("Content-Type", "application/json");
        if !ep.api_key.is_empty() {
            req = req.header("Authorization", &format!("Bearer {}", ep.api_key));
        }
        match req.send(body.as_bytes()) {
            Ok(r) if r.status().is_success() => eprintln!("warm: speech model ready in {} ms", t.elapsed().as_millis()),
            Ok(r) => eprintln!("warm: HTTP {}", r.status().as_u16()),
            Err(e) => eprintln!("warm: {e}"),
        }
    }
}

/// What Whisper heard: the text and the language it was in (ISO code, "" if the server doesn't say).
#[derive(Debug, Clone, Default)]
pub struct Heard {
    pub text: String,
    pub lang: String,
    /// every language heard, most likely first (a second one counts from 15 %: mixed speech)
    pub langs: Vec<String>,
}

/// A second language at least this likely means the speech mixed two languages.
const SECOND_LANGUAGE: f64 = 0.15;

/// Transcribe a WAV. `language` empty = auto-detect; a detected language that is a key of `remap`
/// is transcribed again as the value (Swedish heard as Danish/Norwegian → "sv").
pub fn transcribe(ep: &Endpoint, wav: &[u8], voice: &crate::config::Voice) -> Result<Heard, String> {
    let (language, prompt, remap) = (voice.language.as_str(), voice.prompt.as_str(), &voice.language_remap);
    let v = transcribe_once(ep, wav, language, prompt)?;
    let mut heard = heard_from(&v, language);
    if language.is_empty() {
        let top = remap.get(&heard.lang).filter(|t| !t.is_empty()).unwrap_or(&heard.lang).clone();
        if let Some(best) = allowed_instead(&v, &top, &voice.languages, remap) {
            // e.g. Swedish with an English "MAGI" in front, heard as French
            eprintln!(
                "heard {:?} as {}, not one of {:?}: transcribing again as {best}",
                heard.text, heard.lang, voice.languages
            );
            let again_v = transcribe_once(ep, wav, &best, prompt)?;
            let mut again = heard_from(&again_v, &best);
            again.langs = vec![best];
            return Ok(again);
        }
        if let Some(to) = remap.get(&heard.lang).filter(|to| !to.is_empty() && **to != heard.lang) {
            eprintln!("heard {:?} as {}, transcribing again as {to}", heard.text, heard.lang);
            let v = transcribe_once(ep, wav, to, prompt)?;
            let mut again = heard_from(&v, to);
            again.langs = heard.langs.clone();
            heard = again;
        }
        // the remap applies to every language heard ("da,en" → "sv,en")
        let mut langs: Vec<String> = Vec::new();
        for l in heard.langs.iter().map(|l| remap.get(l).filter(|t| !t.is_empty()).unwrap_or(l)) {
            if !langs.contains(l) {
                langs.push(l.clone());
            }
        }
        heard.langs = langs;
    }
    Ok(heard)
}

/// When the detected language (after remap) isn't one the user speaks, the likeliest one they do speak
/// (remapped languages add to it: da + no count for sv). None = keep what was heard.
fn allowed_instead(v: &Value, top: &str, allowed: &[String], remap: &BTreeMap<String, String>) -> Option<String> {
    if allowed.is_empty() || allowed.iter().any(|a| a == top) {
        return None;
    }
    let probs = v.get("language_probabilities").and_then(Value::as_object)?;
    let mut score: BTreeMap<&str, f64> = BTreeMap::new();
    for (k, p) in probs {
        let k = remap.get(k).filter(|t| !t.is_empty()).map(String::as_str).unwrap_or(k.as_str());
        if allowed.iter().any(|a| a == k) {
            *score.entry(k).or_default() += p.as_f64().unwrap_or(0.0);
        }
    }
    score.into_iter().max_by(|a, b| a.1.total_cmp(&b.1)).map(|(k, _)| k.to_string())
}

fn heard_from(v: &Value, language: &str) -> Heard {
    let text = joined_text(v);
    let mut langs = detected_all(v);
    let lang = if !language.is_empty() { language.to_string() } else { langs.first().cloned().unwrap_or_default() };
    langs.retain(|l| *l != lang);
    if !lang.is_empty() {
        langs.insert(0, lang.clone());
    }
    langs.truncate(2);
    Heard { text, lang, langs }
}

/// The transcript. whisper.cpp's `text` puts a newline between segments, and a segment can end
/// mid-word ("sk\nicka" for "skicka"); the segments themselves carry their leading spaces, so
/// joining them as they are gives the right words. Without segments: `text`, newlines → spaces.
fn joined_text(v: &Value) -> String {
    if let Some(segs) = v.get("segments").and_then(Value::as_array).filter(|s| !s.is_empty()) {
        let t: String = segs.iter().filter_map(|s| s.get("text").and_then(Value::as_str)).collect();
        if !t.trim().is_empty() {
            return t.split_whitespace().collect::<Vec<_>>().join(" ");
        }
    }
    let t = v.get("text").and_then(Value::as_str).unwrap_or("");
    t.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Languages of a verbose_json reply, most likely first: the top one, plus a second one when it is
/// at least SECOND_LANGUAGE likely (whisper.cpp: language_probabilities).
fn detected_all(v: &Value) -> Vec<String> {
    if let Some(p) = v.get("language_probabilities").and_then(Value::as_object) {
        let mut ps: Vec<(&String, f64)> = p.iter().filter_map(|(k, x)| x.as_f64().map(|x| (k, x))).collect();
        ps.sort_by(|a, b| b.1.total_cmp(&a.1));
        return ps
            .iter()
            .enumerate()
            .filter(|(i, (_, x))| *i == 0 || (*i == 1 && *x >= SECOND_LANGUAGE))
            .map(|(_, (k, _))| (*k).clone())
            .collect();
    }
    let d = detected(v);
    if d.is_empty() {
        vec![]
    } else {
        vec![d]
    }
}

/// The most likely language code of a verbose_json reply (whisper.cpp: language_probabilities).
fn detected(v: &Value) -> String {
    if let Some(p) = v.get("language_probabilities").and_then(Value::as_object) {
        if let Some((k, _)) =
            p.iter().filter_map(|(k, x)| x.as_f64().map(|x| (k, x))).max_by(|a, b| a.1.total_cmp(&b.1))
        {
            return k.clone();
        }
    }
    // OpenAI-style servers give only a language name
    match v.get("language").and_then(Value::as_str).unwrap_or("").to_lowercase().as_str() {
        "english" | "en" => "en",
        "swedish" | "sv" => "sv",
        "danish" | "da" => "da",
        "norwegian" | "no" => "no",
        "nynorsk" | "nn" => "nn",
        "chinese" | "zh" => "zh",
        "german" | "de" => "de",
        _ => "",
    }
    .to_string()
}

fn transcribe_once(ep: &Endpoint, wav: &[u8], language: &str, prompt: &str) -> Result<Value, String> {
    let boundary = format!("magiconsensus{:x}", std::process::id());
    let mut body = Vec::with_capacity(wav.len() + 1024);
    let mut field = |k: &str, v: &str| {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes(),
        );
    };
    field("model", &ep.transcribe_model);
    field("response_format", "verbose_json");
    if !language.is_empty() {
        field("language", language);
    }
    if !prompt.is_empty() {
        field("prompt", prompt);
    }
    body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n").as_bytes());
    body.extend_from_slice(wav);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let mut req = agent(ep.timeout)
        .post(url(ep, "/v1/audio/transcriptions"))
        .header("Content-Type", &format!("multipart/form-data; boundary={boundary}"));
    if !ep.api_key.is_empty() {
        req = req.header("Authorization", &format!("Bearer {}", ep.api_key));
    }
    finish(req.send(&body[..]), "transcribe")
}

#[cfg(test)]
mod tests {
    #[test]
    fn segments_join_without_splitting_words() {
        let v = serde_json::json!({"text": "Maggi, skriv och sk\nicka.", "segments": [{"text": " Maggi, skriv och sk"}, {"text": "icka."}]});
        assert_eq!(super::joined_text(&v), "Maggi, skriv och skicka.");
        let v = serde_json::json!({"text": "one\ntwo"});
        assert_eq!(super::joined_text(&v), "one two");
    }

    use super::*;

    #[test]
    fn extracts_json_from_noise() {
        assert_eq!(extract_json("```json\n{\"a\":1}\n```").unwrap()["a"], 1);
        assert_eq!(extract_json("{\"a\":2}").unwrap()["a"], 2);
        assert!(extract_json("no json here").is_none());
    }

    #[test]
    fn outside_languages_go_to_the_likeliest_allowed() {
        let remap: BTreeMap<String, String> =
            [("da".to_string(), "sv".to_string()), ("no".to_string(), "sv".to_string())].into();
        let allowed = vec!["en".to_string(), "sv".to_string(), "zh".to_string()];
        let v = json!({"language_probabilities": {"fr": 0.4, "en": 0.2, "da": 0.15, "no": 0.15, "sv": 0.05}});
        assert_eq!(allowed_instead(&v, "fr", &allowed, &remap), Some("sv".to_string()));
        assert_eq!(allowed_instead(&v, "sv", &allowed, &remap), None);
        assert_eq!(allowed_instead(&v, "fr", &[], &remap), None);
    }

    #[test]
    fn detected_language() {
        let v = json!({"language": "swedish", "language_probabilities": {"sv": 0.3, "da": 0.6, "no": 0.1}});
        assert_eq!(detected(&v), "da");
        assert_eq!(detected(&json!({"language": "Swedish"})), "sv");
        assert_eq!(detected(&json!({})), "");
        assert_eq!(heard_from(&v, "sv").lang, "sv");
        assert_eq!(heard_from(&v, "").langs, vec!["da", "sv"]);
        let mixed = json!({"language_probabilities": {"zh": 0.69, "en": 0.30, "ja": 0.01}});
        assert_eq!(heard_from(&mixed, "").langs, vec!["zh", "en"]);
        let one = json!({"language_probabilities": {"sv": 0.88, "no": 0.05}});
        assert_eq!(heard_from(&one, "").langs, vec!["sv"]);
        assert_eq!(heard_from(&mixed, "sv").langs, vec!["sv", "zh"]);
    }
}
