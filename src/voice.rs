//! Her own voice, kept loaded: `consensus tts serve` holds a Kokoro model (sherpa-onnx, CPU) in memory and
//! speaks on a Unix socket; `consensus say` sends it the text from stdin and plays what comes back,
//! sentence by sentence, as it is made. Without the server, `say` loads the model itself (about 1 s slower).
//! Config: `[speak]`. Voice ids (kokoro-multi-lang-v1_0): af_nicole 6, af_heart 3, zf_xiaoxiao 47.

use crate::config::{self, Config};
use serde_json::{json, Value};
use sherpa_onnx::{GenerationConfig, OfflineTts, OfflineTtsConfig, OfflineTtsKokoroModelConfig, OfflineTtsModelConfig};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use crate::g2p::Lexicon;

fn socket(cfg: &Config) -> PathBuf {
    if cfg.speak.socket.is_empty() {
        config::state_dir().join("tts.sock")
    } else {
        config::expand(&cfg.speak.socket)
    }
}

/// The Kokoro engine: English + Chinese lexicons and the Chinese number/date rules. (A second engine with
/// other lexicons in the same process ends up with the first one's, so one engine does both.) English
/// digits are spelled out before they get here, so the Chinese rules only ever see Chinese text.
fn engine(cfg: &Config) -> Result<OfflineTts, String> {
    let dir = config::expand(&cfg.speak.model_dir);
    let f = |name: &str| dir.join(name).display().to_string();
    if !dir.join("model.int8.onnx").is_file() && !dir.join("model.onnx").is_file() {
        return Err(format!("no Kokoro model in {}", dir.display()));
    }
    let model = if dir.join("model.int8.onnx").is_file() { f("model.int8.onnx") } else { f("model.onnx") };
    let lexicon = format!("{},{}", f("lexicon-us-en.txt"), f("lexicon-zh.txt"));
    let rule_fsts = Some(format!("{},{},{}", f("date-zh.fst"), f("phone-zh.fst"), f("number-zh.fst")));
    let c = OfflineTtsConfig {
        model: OfflineTtsModelConfig {
            kokoro: OfflineTtsKokoroModelConfig {
                model: Some(model),
                voices: Some(f("voices.bin")),
                tokens: Some(f("tokens.txt")),
                lexicon: Some(lexicon),
                ..Default::default()
            },
            num_threads: cfg.speak.threads.max(1),
            debug: false,
            provider: Some("cpu".into()),
            vits: Default::default(),
            matcha: Default::default(),
            kitten: Default::default(),
            zipvoice: Default::default(),
            pocket: Default::default(),
            supertonic: Default::default(),
        },
        rule_fsts,
        max_num_sentences: 1, // one sentence at a time: the first plays while the rest are made
        ..Default::default()
    };
    OfflineTts::create(&c).ok_or_else(|| format!("could not load Kokoro from {}", dir.display()))
}

const ONES: [&str; 20] = [
    "zero",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "ten",
    "eleven",
    "twelve",
    "thirteen",
    "fourteen",
    "fifteen",
    "sixteen",
    "seventeen",
    "eighteen",
    "nineteen",
];
const TENS: [&str; 10] = ["", "", "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety"];

/// An integer in words ("2026" → "two thousand twenty six").
fn words(n: u64) -> String {
    match n {
        0..=19 => ONES[n as usize].to_string(),
        20..=99 => match n % 10 {
            0 => TENS[(n / 10) as usize].to_string(),
            r => format!("{} {}", TENS[(n / 10) as usize], ONES[r as usize]),
        },
        100..=999 => match n % 100 {
            0 => format!("{} hundred", ONES[(n / 100) as usize]),
            r => format!("{} hundred {}", ONES[(n / 100) as usize], words(r)),
        },
        _ => {
            for (size, name) in [
                (1_000_000_000_000u64, "trillion"),
                (1_000_000_000, "billion"),
                (1_000_000, "million"),
                (1_000, "thousand"),
            ] {
                if n >= size {
                    return match n % size {
                        0 => format!("{} {name}", words(n / size)),
                        r => format!("{} {name} {}", words(n / size), words(r)),
                    };
                }
            }
            n.to_string()
        }
    }
}

fn digit_word(c: char) -> &'static str {
    ONES[c.to_digit(10).unwrap_or(0) as usize]
}

/// Kokoro skips digits it has no word for, so English text gets its numbers spelled out
/// ("30%" → "thirty percent", "2.5" → "two point five", "1,200" → "one thousand two hundred").
pub fn spell_numbers(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 16);
    let mut i = 0;
    while i < chars.len() {
        if !chars[i].is_ascii_digit() {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let mut int = String::new();
        loop {
            match chars.get(i) {
                Some(c) if c.is_ascii_digit() => int.push(*c),
                // a thousands comma: exactly three digits follow
                Some(',')
                    if chars.get(i + 1..i + 4).is_some_and(|d| d.iter().all(char::is_ascii_digit))
                        && !chars.get(i + 4).is_some_and(char::is_ascii_digit) => {}
                _ => break,
            }
            i += 1;
        }
        let mut spoken = match int.parse::<u64>() {
            Ok(n) if int.len() <= 13 => words(n),
            _ => int.chars().map(digit_word).collect::<Vec<_>>().join(" "),
        };
        if chars.get(i) == Some(&'.') && chars.get(i + 1).is_some_and(char::is_ascii_digit) {
            i += 1;
            let mut frac = Vec::new();
            while let Some(c) = chars.get(i).filter(|c| c.is_ascii_digit()) {
                frac.push(digit_word(*c));
                i += 1;
            }
            spoken = format!("{spoken} point {}", frac.join(" "));
        }
        if chars.get(i) == Some(&'%') {
            spoken.push_str(" percent");
            i += 1;
        }
        // keep the number apart from letters on either side ("30GB" → "thirty GB")
        if out.chars().last().is_some_and(char::is_alphabetic) {
            out.push(' ');
        }
        out.push_str(&spoken);
        if chars.get(i).is_some_and(|c| c.is_alphabetic()) {
            out.push(' ');
        }
    }
    out
}

fn to_s16(samples: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for s in samples {
        out.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
    }
    out
}

/// Chinese text split into runs Kokoro can say: (run, is_latin). Kokoro's mixed-language path keeps only
/// the English words of a sentence that has both ("你又在练Bing Chilling了" came out as "Bing Chilling"),
/// so Latin words (with the spaces and apostrophes between them) become runs of their own.
fn mixed_runs(text: &str) -> Vec<(String, bool)> {
    let chars: Vec<char> = text.chars().collect();
    let mut runs: Vec<(String, bool)> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let latin = chars[i].is_ascii_alphabetic();
        let start = i;
        if latin {
            // letters, plus spaces/'/- that sit between two letters ("Bing Chilling", "don't")
            while i < chars.len()
                && (chars[i].is_ascii_alphabetic()
                    || (matches!(chars[i], ' ' | '\'' | '-')
                        && chars.get(i + 1).is_some_and(|c| c.is_ascii_alphabetic() || *c == ' ')
                        && chars[start..i].iter().any(char::is_ascii_alphabetic)))
            {
                i += 1;
            }
        } else {
            while i < chars.len() && !chars[i].is_ascii_alphabetic() {
                i += 1;
            }
        }
        let run: String = chars[start..i].iter().collect();
        // a run of only spaces/punctuation says nothing: glue it to the previous run
        if !latin && !run.chars().any(char::is_alphanumeric) {
            if let Some(last) = runs.last_mut() {
                if !last.1 {
                    last.0.push_str(&run);
                }
            }
            continue;
        }
        runs.push((run.trim().to_string(), latin));
    }
    runs.retain(|(r, _)| !r.is_empty());
    runs
}

/// Speak `text` into `out` as 16-bit mono PCM, sentence by sentence. Stops when `out` stops taking it.
/// The library keeps the callback after the call, so the writer sits behind a shared slot that is
/// emptied (closing the socket or pipe) when generation ends. `zh`: Chinese text, spoken run by run
/// (see `mixed_runs`) so English words in it don't swallow the Chinese.
fn generate(
    tts: &OfflineTts,
    text: &str,
    sid: i32,
    speed: f32,
    out: impl Write + Send + 'static,
    lex: Option<&Lexicon>,
    zh: bool,
) {
    let slot: Arc<Mutex<Option<Box<dyn Write + Send>>>> = Arc::new(Mutex::new(Some(Box::new(out))));
    let runs = if zh { mixed_runs(text) } else { vec![(text.to_string(), true)] };
    for (run, latin) in runs {
        if slot.lock().map(|g| g.is_none()).unwrap_or(true) {
            break; // the listener went away (hush)
        }
        let run = if latin && zh { spell_numbers(&run) } else { run };
        // English: our own phonemes (sherpa would skip every word missing from its lexicon)
        let phoneme_codepoints = if latin { lex.map(|l| l.sentences(&run)).filter(|s| !s.is_empty()) } else { None };
        let gc = GenerationConfig {
            sid,
            speed: if speed > 0.0 { speed } else { 1.0 },
            phoneme_codepoints,
            ..Default::default()
        };
        let shared = Arc::clone(&slot);
        let cb = move |samples: &[f32], _progress: f32| -> bool {
            let mut g = match shared.lock() {
                Ok(g) => g,
                Err(_) => return false,
            };
            let ok = g.as_mut().is_some_and(|w| w.write_all(&to_s16(samples)).and_then(|_| w.flush()).is_ok());
            if !ok {
                g.take();
            }
            ok
        };
        let _ = tts.generate_with_config(&run, &gc, Some(cb));
    }
    // drop the writer: EOF for the player / client
    let taken = slot.lock().map(|mut g| g.take());
    drop(taken);
}

/// `consensus tts serve`: keep the model loaded and answer `say` requests on the socket.
pub fn serve(cfg: &Config) -> Result<(), String> {
    let path = socket(cfg);
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    let _ = std::fs::remove_file(&path);
    let t = std::time::Instant::now();
    let tts = engine(cfg)?;
    let lex = Lexicon::load(&config::expand(&cfg.speak.model_dir))
        .map_err(|e| eprintln!("tts: {e} (English words missing from the lexicon will be skipped)"))
        .ok();
    let rate = tts.sample_rate();
    eprintln!("tts: Kokoro loaded in {} ms ({rate} Hz, {} threads)", t.elapsed().as_millis(), cfg.speak.threads);
    let listener = UnixListener::bind(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    for conn in listener.incoming() {
        let Ok(mut stream) = conn else { continue };
        let mut line = String::new();
        if BufReader::new(&stream).read_line(&mut line).is_err() {
            continue;
        }
        let req: Value = serde_json::from_str(&line).unwrap_or_default();
        let text = req["text"].as_str().unwrap_or("").to_string();
        let sid = req["sid"].as_i64().unwrap_or(cfg.speak.sid as i64) as i32;
        let speed = req["speed"].as_f64().unwrap_or(cfg.speak.speed) as f32;
        let zh = req["lang"].as_str() == Some("zh");
        let text = if zh { text } else { spell_numbers(&text) };
        if stream.write_all(&rate.to_le_bytes()).is_err() || text.trim().is_empty() {
            continue;
        }
        let t = std::time::Instant::now();
        let Ok(w) = stream.try_clone() else { continue };
        generate(&tts, &text, sid, speed, w, lex.as_ref(), zh);
        eprintln!("tts: {} chars in {} ms", text.chars().count(), t.elapsed().as_millis());
    }
    Ok(())
}

/// The player for 16-bit mono PCM at `rate` (`[speak] play`, `{rate}` filled in).
fn player(cfg: &Config, rate: i32) -> Result<std::process::Child, String> {
    let cmd = config::expand_cmd(&cfg.speak.play.replace("{rate}", &rate.to_string()));
    Command::new("sh").args(["-c", &cmd]).stdin(Stdio::piped()).spawn().map_err(|e| format!("player: {e}"))
}

/// `consensus say [--sid N] [--lang en|zh] [--speed X] [--out FILE.raw]`: text on stdin, spoken.
pub fn cmd_say(cfg: &Config, args: &[String]) -> i32 {
    let mut sid = cfg.speak.sid;
    let mut lang = "en".to_string();
    let mut speed = cfg.speak.speed;
    let mut out: Option<PathBuf> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--sid" => sid = it.next().and_then(|v| v.parse().ok()).unwrap_or(sid),
            "--lang" => lang = it.next().cloned().unwrap_or(lang),
            "--speed" => speed = it.next().and_then(|v| v.parse().ok()).unwrap_or(speed),
            "--out" => out = it.next().map(PathBuf::from),
            _ => {}
        }
    }
    let mut text = String::new();
    let _ = std::io::stdin().read_to_string(&mut text);
    if text.trim().is_empty() {
        return 0;
    }
    // the server, when it runs
    if let Ok(mut s) = UnixStream::connect(socket(cfg)) {
        let req = json!({"text": text, "sid": sid, "lang": lang, "speed": speed});
        if s.write_all(format!("{req}\n").as_bytes()).is_ok() {
            let mut rate = [0u8; 4];
            if s.read_exact(&mut rate).is_ok() {
                return play_from(cfg, i32::from_le_bytes(rate), &mut s, out);
            }
        }
    }
    // no server: load the model here
    eprintln!("say: no tts server at {}, loading Kokoro here", socket(cfg).display());
    let text = if lang == "zh" { text } else { spell_numbers(&text) };
    let lex = Lexicon::load(&config::expand(&cfg.speak.model_dir)).ok();
    let tts = match engine(cfg) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("say: {e}");
            return 1;
        }
    };
    let rate = tts.sample_rate();
    match out {
        Some(p) => match std::fs::File::create(&p) {
            Ok(f) => {
                generate(&tts, &text, sid, speed as f32, f, lex.as_ref(), lang == "zh");
                0
            }
            Err(e) => {
                eprintln!("say: {}: {e}", p.display());
                1
            }
        },
        None => match player(cfg, rate) {
            Ok(mut child) => {
                if let Some(si) = child.stdin.take() {
                    generate(&tts, &text, sid, speed as f32, si, lex.as_ref(), lang == "zh");
                }
                let _ = child.wait();
                0
            }
            Err(e) => {
                eprintln!("say: {e}");
                1
            }
        },
    }
}

fn play_from(cfg: &Config, rate: i32, s: &mut UnixStream, out: Option<PathBuf>) -> i32 {
    if let Some(p) = out {
        return match std::fs::File::create(&p).and_then(|mut f| std::io::copy(s, &mut f)) {
            Ok(_) => 0,
            Err(e) => {
                eprintln!("say: {}: {e}", p.display());
                1
            }
        };
    }
    match player(cfg, rate) {
        Ok(mut child) => {
            if let Some(mut si) = child.stdin.take() {
                let _ = std::io::copy(s, &mut si);
            }
            let _ = child.wait();
            0
        }
        Err(e) => {
            eprintln!("say: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn mixed_runs_split_latin_out_of_chinese() {
        let r = super::mixed_runs("早上好，亲爱的！你又在练Bing Chilling了，好吗？");
        assert_eq!(
            r,
            vec![
                ("早上好，亲爱的！你又在练".to_string(), false),
                ("Bing Chilling".to_string(), true),
                ("了，好吗？".to_string(), false)
            ]
        );
        assert_eq!(super::mixed_runs("你好"), vec![("你好".to_string(), false)]);
        assert_eq!(
            super::mixed_runs("I don't know 好"),
            vec![("I don't know".to_string(), true), ("好".to_string(), false)]
        );
    }

    #[test]
    fn numbers_are_spelled_out() {
        use super::spell_numbers as s;
        assert_eq!(s("Volume is at 30%."), "Volume is at thirty percent.");
        assert_eq!(s("I have 2 cats and 1,200 dollars"), "I have two cats and one thousand two hundred dollars");
        assert_eq!(s("2.5 GB, year 2026, 30GB"), "two point five GB, year two thousand twenty six, thirty GB");
        assert_eq!(s("no digits"), "no digits");
        assert_eq!(s("100 and 7, 8"), "one hundred and seven, eight");
    }

    #[test]
    fn pcm_is_clamped_little_endian() {
        assert_eq!(super::to_s16(&[0.0, 1.0, -2.0]), vec![0, 0, 0xff, 0x7f, 0x01, 0x80]);
    }
}
