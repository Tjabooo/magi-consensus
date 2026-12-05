//! English text → Kokoro phonemes, without dropping words. sherpa-onnx's Kokoro skips every word that
//! is missing from its lexicon ("handsome's", "PC", "Rockstar", "gets"...), so English is turned into
//! phonemes here and handed over ready-made. Words in the lexicon are looked up; the rest are built from
//! it: possessives and -s/-ed/-ing endings, acronyms letter by letter, compounds from known parts, and as
//! a last resort the word spelled out.

use std::collections::{HashMap, HashSet};
use std::path::Path;

pub struct Lexicon {
    words: HashMap<String, String>,
    tokens: HashSet<char>,
}

/// Punctuation Kokoro has tokens for (kept as pauses and intonation).
const PUNCT: &[char] = &[',', '.', '!', '?', ';', ':', '—', '…'];

impl Lexicon {
    /// `lexicon-us-en.txt` ("word p h o n e s") and `tokens.txt` ("symbol id") from a Kokoro model folder.
    pub fn load(dir: &Path) -> Result<Self, String> {
        let read =
            |n: &str| std::fs::read_to_string(dir.join(n)).map_err(|e| format!("{}: {e}", dir.join(n).display()));
        let mut words = HashMap::new();
        for line in read("lexicon-us-en.txt")?.lines() {
            let mut it = line.split(' ');
            if let Some(w) = it.next().filter(|w| !w.is_empty()) {
                let p: String = it.collect();
                if !p.is_empty() {
                    words.entry(w.to_lowercase()).or_insert(p);
                }
            }
        }
        // tokens.txt: "<symbol> <id>"; the space token's line starts with a space
        let tokens = read("tokens.txt")?.lines().filter_map(|l| l.chars().next()).collect();
        Ok(Self { words, tokens })
    }

    #[cfg(test)]
    pub fn from_pairs(pairs: &[(&str, &str)]) -> Self {
        let words = pairs.iter().map(|(w, p)| (w.to_string(), p.replace(' ', ""))).collect();
        let mut tokens: HashSet<char> = pairs.iter().flat_map(|(_, p)| p.chars()).collect();
        tokens.extend(PUNCT.iter().copied());
        tokens.extend(" ɪzsdtŋ".chars());
        Self { words, tokens }
    }

    fn get(&self, w: &str) -> Option<String> {
        self.words.get(w).cloned()
    }

    /// Phonemes of one word as it appears in text (any case, maybe with an apostrophe).
    pub fn word(&self, raw: &str) -> String {
        let w = raw.replace('’', "'").trim_matches('\'').to_lowercase();
        if w.is_empty() {
            return String::new();
        }
        if let Some(p) = self.get(&w) {
            // a short all-caps word is an acronym unless the lexicon's word is itself short ("US" stays "us")
            if !(is_acronym(raw) && raw.len() >= 2 && !matches!(w.as_str(), "us" | "it" | "ok" | "no" | "hi")) {
                return p;
            }
        }
        if is_acronym(raw) {
            return self.spell(&w);
        }
        // possessive / "is": handsome's, james'
        if let Some(base) = w.strip_suffix("'s") {
            let p = self.known(base);
            return format!("{p}{}", s_ending(&p));
        }
        if let Some(base) = w.strip_suffix('\'') {
            return self.known(base);
        }
        // -s / -es / -ed / -ing on a known word
        for (suffix, add) in [("ies", None), ("es", None), ("s", None), ("ed", None), ("ing", Some("ɪŋ"))] {
            if let Some(stem) = w.strip_suffix(suffix).filter(|s| s.len() >= 2) {
                let stems: Vec<String> = match suffix {
                    "ies" => vec![format!("{stem}y")],
                    "ed" => vec![stem.to_string(), format!("{stem}e")],
                    "ing" => vec![stem.to_string(), format!("{stem}e")],
                    _ => vec![stem.to_string()],
                };
                for s in stems {
                    if let Some(p) = self.get(&s) {
                        return match (suffix, add) {
                            (_, Some(a)) => format!("{p}{a}"),
                            ("ed", _) => format!("{p}{}", ed_ending(&p)),
                            _ => format!("{p}{}", s_ending(&p)),
                        };
                    }
                }
            }
        }
        self.known(&w)
    }

    /// A word from known parts (rock+star, x+box), else spelled out.
    fn known(&self, w: &str) -> String {
        if let Some(p) = self.get(w) {
            return p;
        }
        let plain: String = w.chars().map(fold).filter(|c| c.is_ascii_alphanumeric()).collect();
        if let Some(p) = self.get(&plain) {
            return p;
        }
        self.compound(&plain).unwrap_or_else(|| self.spell(&plain))
    }

    /// Fewest known parts that make up `w` (one-letter parts too: the "x" in "xbox").
    fn compound(&self, w: &str) -> Option<String> {
        let c: Vec<char> = w.chars().collect();
        let n = c.len();
        if !(4..=24).contains(&n) {
            return None;
        }
        // best[i] = (parts, phonemes) for the first i chars
        let mut best: Vec<Option<(usize, String)>> = vec![None; n + 1];
        best[0] = Some((0, String::new()));
        for i in 0..n {
            let Some((k, p)) = best[i].clone() else { continue };
            for j in (i + 1)..=n {
                let part: String = c[i..j].iter().collect();
                if let Some(q) = self.get(&part) {
                    if best[j].as_ref().is_none_or(|(bk, _)| k + 1 < *bk) {
                        best[j] = Some((k + 1, format!("{p}{q}")));
                    }
                }
            }
        }
        best[n].clone().filter(|(k, _)| *k <= 3).map(|(_, p)| p)
    }

    /// Letter by letter ("pc" → "pee see").
    fn spell(&self, w: &str) -> String {
        w.chars().map(fold).filter_map(|ch| self.get(&ch.to_string())).collect::<Vec<_>>().join(" ")
    }

    /// Kokoro phoneme sentences (Unicode codepoints) for English text; digits should already be words.
    pub fn sentences(&self, text: &str) -> Vec<Vec<i32>> {
        let mut out: Vec<Vec<i32>> = Vec::new();
        let mut cur = String::new();
        let mut word = String::new();
        let flush_word = |word: &mut String, cur: &mut String| {
            if !word.is_empty() {
                let p = self.word(word);
                if !p.is_empty() {
                    if !cur.is_empty() && !cur.ends_with(' ') {
                        cur.push(' ');
                    }
                    cur.push_str(&p);
                }
                word.clear();
            }
        };
        let push_sentence = |cur: &mut String, out: &mut Vec<Vec<i32>>| {
            let s: Vec<i32> =
                cur.trim().chars().filter(|c| self.tokens.contains(c) || *c == ' ').map(|c| c as i32).collect();
            if s.iter().any(|c| !PUNCT.contains(&char::from_u32(*c as u32).unwrap_or(' ')) && *c != ' ' as i32) {
                out.push(s);
            }
            cur.clear();
        };
        let chars: Vec<char> = text.chars().collect();
        for (i, &ch) in chars.iter().enumerate() {
            let next_is_letter = chars.get(i + 1).is_some_and(|c| c.is_alphanumeric());
            if ch.is_alphanumeric() || ((ch == '\'' || ch == '’') && !word.is_empty() && next_is_letter) {
                word.push(ch);
            } else if (ch == '\'' || ch == '’') && !word.is_empty() && word.ends_with('s') {
                word.push(ch); // "james'"
            } else {
                flush_word(&mut word, &mut cur);
                let p = match ch {
                    '-' | '–' if next_is_letter => None, // hyphenated words: just a word break
                    '—' | '–' => Some('—'),
                    _ if PUNCT.contains(&ch) => Some(ch),
                    _ => None,
                };
                if let Some(p) = p {
                    while cur.ends_with(' ') {
                        cur.pop();
                    }
                    cur.push(p);
                    cur.push(' ');
                    if matches!(p, '.' | '!' | '?') && !chars.get(i + 1).is_some_and(|c| matches!(c, '.' | '!' | '?')) {
                        push_sentence(&mut cur, &mut out);
                    }
                } else if !cur.ends_with(' ') && !cur.is_empty() {
                    cur.push(' ');
                }
            }
        }
        flush_word(&mut word, &mut cur);
        push_sentence(&mut cur, &mut out);
        out
    }
}

fn is_acronym(raw: &str) -> bool {
    let letters: Vec<char> = raw.chars().filter(|c| c.is_alphabetic()).collect();
    (2..=6).contains(&letters.len()) && letters.iter().all(|c| c.is_uppercase())
}

/// ä → a, é → e... (names from other languages, read the English way rather than skipped)
fn fold(c: char) -> char {
    match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => 'a',
        'è' | 'é' | 'ê' | 'ë' => 'e',
        'ì' | 'í' | 'î' | 'ï' => 'i',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' => 'o',
        'ù' | 'ú' | 'û' | 'ü' => 'u',
        'ç' => 'c',
        'ñ' => 'n',
        'ý' | 'ÿ' => 'y',
        c => c,
    }
}

/// The sound of an added "s": /ɪz/ after hissing sounds, /s/ after voiceless ones, /z/ otherwise.
fn s_ending(p: &str) -> &'static str {
    match p.chars().last() {
        Some('s' | 'z' | 'ʃ' | 'ʒ' | 'ʧ' | 'ʤ') => "ɪz",
        Some('p' | 't' | 'k' | 'f' | 'θ') => "s",
        _ => "z",
    }
}

fn ed_ending(p: &str) -> &'static str {
    match p.chars().last() {
        Some('t' | 'd') => "ɪd",
        Some('p' | 'k' | 'f' | 's' | 'ʃ' | 'ʧ' | 'θ') => "t",
        _ => "d",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lex() -> Lexicon {
        Lexicon::from_pairs(&[
            ("handsome", "h ˈ æ n s ə m"),
            ("get", "ɡ ɛ t"),
            ("rock", "ɹ ˈ ɑ k"),
            ("star", "s t ˈ ɑ ɹ"),
            ("x", "ˈ ɛ k s"),
            ("box", "b ˈ ɑ k s"),
            ("p", "p ˈ i"),
            ("c", "s ˈ i"),
            ("my", "m ˈ I"),
            ("love", "l ˈ ʌ v"),
            ("is", "ɪ z"),
            ("us", "ˈ ʌ s"),
        ])
    }

    #[test]
    fn missing_words_are_built_not_dropped() {
        let l = lex();
        assert_eq!(l.word("handsome's"), "hˈænsəmz");
        assert_eq!(l.word("gets"), "ɡɛts");
        assert_eq!(l.word("Rockstar"), "ɹˈɑkstˈɑɹ");
        assert_eq!(l.word("Xbox"), "ˈɛksbˈɑks");
        assert_eq!(l.word("PC"), "pˈi sˈi");
        assert_eq!(l.word("US"), "ˈʌs");
    }

    #[test]
    fn sentences_keep_punctuation_and_split() {
        let l = lex();
        let s = l.sentences("My love is \"handsome\". Rockstar!");
        assert_eq!(s.len(), 2);
        let first: String = s[0].iter().map(|c| char::from_u32(*c as u32).unwrap()).collect();
        assert_eq!(first, "mˈI lˈʌv ɪz hˈænsəm.");
        let second: String = s[1].iter().map(|c| char::from_u32(*c as u32).unwrap()).collect();
        assert_eq!(second, "ɹˈɑkstˈɑɹ!");
    }
}
