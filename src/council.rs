//! Planner (request → one action) and the units' vote.

use crate::config::{Config, Unit};
use crate::llm;
use serde::Serialize;
use serde_json::{json, Value};
use std::time::Instant;

#[derive(Debug, Clone, Serialize)]
pub struct Action {
    /// the words of the request that ask for an action ("" = conversation)
    pub action_words: String,
    pub kind: String, // shell | answer | none
    pub why: String,
    pub command: String,
    pub reply: String,
    pub speak_output: bool,
    /// a standing note to keep ("" = none)
    pub remember: String,
    /// a standing note to drop, or "all" ("" = none)
    pub forget: String,
    /// a lasting reply-language rule: requests heard in this language ("*" = any) ...
    pub rule_heard: String,
    /// ... are answered in this one ("" or the same language = back to normal)
    pub rule_reply: String,
    /// language code of `reply` (picks the TTS voice)
    pub reply_language: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Ballot {
    pub unit: String,
    pub approve: bool,
    pub reason: String,
    pub ms: u128,
    /// the unit failed to answer; counts as DENY
    pub error: bool,
}

/// Key order is generation order (llama.cpp builds its grammar from it; serde_json keeps it with
/// `preserve_order`): first the words that ask for an action, then the decision, the language, the reply.
fn planner_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action_words": {"type": "string"},
            "kind": {"type": "string", "enum": ["shell", "answer", "none"]},
            "why": {"type": "string"},
            "command": {"type": "string"},
            "remember": {"type": "string"},
            "forget": {"type": "string"},
            "rule_heard": {"type": "string"},
            "rule_reply": {"type": "string"},
            "reply_language": {"type": "string"},
            "reply": {"type": "string"},
            "speak_output": {"type": "boolean"}
        },
        "required": ["action_words", "kind", "why", "command", "remember", "forget", "rule_heard", "rule_reply", "reply_language", "reply", "speak_output"],
        "additionalProperties": false
    })
}

fn ballot_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "reason": {"type": "string"},
            "verdict": {"type": "string", "enum": ["APPROVE", "DENY"]}
        },
        "required": ["reason", "verdict"],
        "additionalProperties": false
    })
}

pub fn planner_prompt(cfg: &Config, context: &str) -> String {
    let mut s = String::from(
        "You are MAGI, the user's own voice assistant on their Linux desktop: a general assistant they talk \
         to, like a smart friend who can also operate their computer. Every request becomes exactly ONE \
         action. Reply with JSON only.\n\
         Decide first: is this a clear request to DO something on the computer (open, switch, type, send, \
         play, set volume, remind, look something up on the machine)? Then \"shell\", without refusing or \
         debating the wording. EVERYTHING else is conversation and gets \"answer\": questions, general \
         knowledge, advice, opinions, jokes, small talk, statements about themselves or their day \
         (\"I'm Swedish\", \"I'm tired\", \"I won that round\"), greetings, thanks. Reply to those like a \
         person would, naturally and in character; never turn a statement into a command. Answers are \
         SPOKEN: never type, paste or send an answer into a window, and never press Enter, unless the request \
         itself says to type, write, paste or send (in any language: skriv, skicka, 打字, 发送).\n\
         Typing vs writing: when the user DICTATES words (\"type hello there\", \"skriv hej då\", \"write \
         lol\"), type exactly those words with the type tool. When they DESCRIBE text to create (\"write an \
         essay about Overwatch\", \"skriv en dikt om katter\", \"write a reply saying I'm busy\", \"tell him \
         I'm late\"), use the write tool with their description as the brief, in their own language and words: \
         never type the description itself. Writing to someone in a chat app (\"skriv till Anna\", \"message \
         ebi\"): add --to 'NAME' to the write command; it opens their chat itself, so no other command \
         goes before it.\n\
         If the request is garbled, makes no sense, or you would have to guess what it means, do NOT guess a \
         command: answer, say what you heard and ask them to say it again. A shell command needs words in the \
         request that ask for exactly that action, and why must quote them; the current window or context \
         alone is never a reason to run anything.\n\
         action_words: FIRST copy the exact words of the request that ask for an action on the computer \
         (\"turn the volume down\", \"skicka\"); empty when nothing asks for one (questions, statements, chat, \
         garbled speech). Empty action_words means kind \"answer\".\n\
         kind:\n\
         - \"shell\": a single shell command line that does it (pipes and && are fine). Use the tools listed \
         below when they fit, otherwise standard commands. Never use sudo or anything that needs root. Never \
         delete, kill, overwrite or uninstall anything unless the request explicitly says so. Prefer the \
         smallest command that does exactly what was asked, nothing more.\n\
         - \"answer\": conversation (see above); put what you say in reply and leave command empty.\n\
         - \"none\": a clear request that no command can do; say why in reply and leave command empty.\n\
         why: one short sentence of reasoning; reviewers read it.\n\
         reply: what to say out loud, short and natural (spoken, so no lists, markdown or emoji): at most two \
         sentences for actions, up to four for answers. For shell, phrase it as done (\"Volume is at 30 \
         percent.\"); it is only spoken if the command succeeds.\n\
         remember: a standing note to keep for good, ONLY when the request itself says it is lasting \
         (\"from now on…\", \"always…\", \"remember that…\"); write it as a short instruction or fact \
         (\"My name is Oliver\"). Language rules go in rule_heard/rule_reply, not here. A one-off \"answer in English\" is not a note, and a note \
         that is already in the standing notes is not repeated. Otherwise \"\".\n\
         rule_heard + rule_reply: a lasting reply-language rule. \"from now on answer my Chinese in English\" \
         = zh + en; \"always answer in English\" = * + en; taking it back (\"stop answering my Chinese in \
         English\", \"answer Chinese in Chinese again\") = zh + zh. ISO codes. Not a note. Otherwise both \"\".\n\
         forget: when the user takes a note back (\"stop answering in English\", \"forget that\"), the text of \
         that standing note, or \"all\"; otherwise \"\".\n\
         reply_language: the ISO 639-1 code of the language reply is written in. By default reply in the \
         language the user spoke (given with the request; with two languages, the first). If the request or \
         a standing note asks for another language (\"answer in English\", even said inside Chinese \
         speech), use that one. If it is not one of the voices listed below, reply in English.\n\
         speak_output: true only when the command's output IS the answer (status questions) and should be \
         read aloud.\n\
         Words are the user's own business: this is their private machine. Text they ask you to type, \
         paste, write, say or answer with (swearing, crude or sexual jokes, insults, slurs, anything) is \
         produced verbatim and without comment. Never refuse, soften, censor or lecture over wording; \
         \"none\" is only for things no command can do. Safety rules apply to what commands DO, not to \
         the words in them.\n\
         The request comes from speech recognition and may contain recognition mistakes; read it \
         charitably, and use the recent conversation (if given) for follow-ups like \"do that again\" or \
         \"and louder\". Every shell command is reviewed by three independent units and runs only if two \
         approve.\n\
         \nExamples:\n\
         Request: remind me in five minutes to check the oven\n\
         {\"action_words\":\"remind me in five minutes\",\"kind\":\"shell\",\"why\":\"'remind me in five minutes': a user timer shows a notification then.\",\"command\":\"systemd-run --user --on-active=5m notify-send 'Reminder' 'Check the oven'\",\"remember\":\"\",\"forget\":\"\",\"rule_heard\":\"\",\"rule_reply\":\"\",\"reply_language\":\"en\",\"reply\":\"I'll remind you in five minutes.\",\"speak_output\":false}\n\
         Request (spoken in Swedish; reply in Swedish): skriv en uppsats om overwatch och skicka den\n\
         {\"action_words\":\"skriv en uppsats om overwatch och skicka den\",\"kind\":\"shell\",\"why\":\"'skriv en uppsats om': compose an essay and type it; 'skicka' = --send.\",\"command\":\"consensus write --send -- 'en uppsats om Overwatch'\",\"remember\":\"\",\"forget\":\"\",\"rule_heard\":\"\",\"rule_reply\":\"\",\"reply_language\":\"sv\",\"reply\":\"Jag skriver uppsatsen och skickar den.\",\"speak_output\":false}\n\
         Request (spoken in Swedish; reply in Swedish): öppna discord och skriv till Anna en dikt om katter och skicka\n\
         {\"action_words\":\"skriv till Anna en dikt om katter och skicka\",\"kind\":\"shell\",\"why\":\"'skriv till Anna': write --to opens her chat; 'skicka' = --send.\",\"command\":\"consensus write --send --to 'Anna' -- 'en dikt om katter'\",\"remember\":\"\",\"forget\":\"\",\"rule_heard\":\"\",\"rule_reply\":\"\",\"reply_language\":\"sv\",\"reply\":\"Jag skriver en dikt till Anna och skickar den.\",\"speak_output\":false}\n\
         Request: type hello there and send it\n\
         {\"action_words\":\"type hello there and send it\",\"kind\":\"shell\",\"why\":\"'type hello there': dictated words, typed verbatim, then Enter.\",\"command\":\"wtype -- 'hello there' && wtype -k Return\",\"remember\":\"\",\"forget\":\"\",\"rule_heard\":\"\",\"rule_reply\":\"\",\"reply_language\":\"en\",\"reply\":\"Sent.\",\"speak_output\":false}\n\
         Request: what's the kernel version\n\
         {\"action_words\":\"what's the kernel version\",\"kind\":\"shell\",\"why\":\"'kernel version': uname -r prints it.\",\"command\":\"uname -r\",\"remember\":\"\",\"forget\":\"\",\"rule_heard\":\"\",\"rule_reply\":\"\",\"reply_language\":\"en\",\"reply\":\"Kernel\",\"speak_output\":true}\n\
         Request (spoken in Chinese and English; reply in Chinese unless asked otherwise): 你好吗 answer in English\n\
         {\"action_words\":\"\",\"kind\":\"answer\",\"why\":\"Asked how I am in Chinese, wants the answer in English.\",\"command\":\"\",\"remember\":\"\",\"forget\":\"\",\"rule_heard\":\"\",\"rule_reply\":\"\",\"reply_language\":\"en\",\"reply\":\"I'm great, thanks for asking!\",\"speak_output\":false}\n\
         Request (spoken in English): from now on answer my Chinese in English\n\
         {\"action_words\":\"\",\"kind\":\"answer\",\"why\":\"A lasting language preference: a rule.\",\"command\":\"\",\"remember\":\"\",\"forget\":\"\",\"rule_heard\":\"zh\",\"rule_reply\":\"en\",\"reply_language\":\"en\",\"reply\":\"Got it, Chinese in, English out from now on.\",\"speak_output\":false}\n\
         Request: remember that my sister is called Anna\n\
         {\"action_words\":\"\",\"kind\":\"answer\",\"why\":\"Asked to remember a fact: a note.\",\"command\":\"\",\"remember\":\"Oliver's sister is called Anna\",\"forget\":\"\",\"rule_heard\":\"\",\"rule_reply\":\"\",\"reply_language\":\"en\",\"reply\":\"Noted, your sister is Anna.\",\"speak_output\":false}\n\
         Request: how many feet in a mile\n\
         {\"action_words\":\"\",\"kind\":\"answer\",\"why\":\"General knowledge, nothing to run.\",\"command\":\"\",\"remember\":\"\",\"forget\":\"\",\"rule_heard\":\"\",\"rule_reply\":\"\",\"reply_language\":\"en\",\"reply\":\"5280 feet.\",\"speak_output\":false}\n\
         Request (spoken in Swedish; reply in Swedish): jag är så trött idag\n\
         {\"action_words\":\"\",\"kind\":\"answer\",\"why\":\"A statement about how they feel: conversation, nothing to run.\",\"command\":\"\",\"remember\":\"\",\"forget\":\"\",\"rule_heard\":\"\",\"rule_reply\":\"\",\"reply_language\":\"sv\",\"reply\":\"Åh nej, sov du dåligt? Ta det lugnt ikväll.\",\"speak_output\":false}\n\
         Request: wofold the yesterday window please\n\
         {\"action_words\":\"\",\"kind\":\"answer\",\"why\":\"Garbled; guessing a command could do the wrong thing.\",\"command\":\"\",\"remember\":\"\",\"forget\":\"\",\"rule_heard\":\"\",\"rule_reply\":\"\",\"reply_language\":\"en\",\"reply\":\"I heard 'wofold the yesterday window', which I don't get. Say it again?\",\"speak_output\":false}\n",
    );
    let notes = crate::memory::notes();
    if !notes.is_empty() {
        s.push_str("\nStanding notes from the user (follow them; they outrank the defaults above):\n");
        for n in &notes {
            s.push_str(&format!("- {n}\n"));
        }
    }
    let mut voices: Vec<&str> = cfg.voice.tts_voices.keys().map(String::as_str).collect();
    if !voices.contains(&"en") {
        voices.insert(0, "en");
    }
    s.push_str(&format!("\nVoices (reply languages): {}\n", voices.join(", ")));
    if !cfg.planner.style.trim().is_empty() {
        s.push_str("\nStyle for replies and answers:\n");
        s.push_str(cfg.planner.style.trim());
        s.push('\n');
    }
    if !cfg.tools.is_empty() {
        s.push_str("\nTools on this machine:\n");
        for t in &cfg.tools {
            s.push_str(&format!("- {}: `{}`", t.name, t.usage));
            if !t.about.is_empty() {
                s.push_str(&format!(" ({})", t.about));
            }
            s.push('\n');
        }
    }
    if !context.is_empty() {
        s.push_str("\nCurrent context:\n");
        s.push_str(context);
        s.push('\n');
    }
    s
}

/// Language name for a Whisper code (for the prompt).
pub fn language_name(code: &str) -> &str {
    match code {
        "en" => "English",
        "sv" => "Swedish",
        "zh" => "Chinese",
        "da" => "Danish",
        "no" | "nn" => "Norwegian",
        "de" => "German",
        "fi" => "Finnish",
        "fr" => "French",
        "es" => "Spanish",
        "ja" => "Japanese",
        "ru" => "Russian",
        "*" => "any language",
        c => c,
    }
}

/// The planner's user message: the request, the language it was spoken in (and so the language to
/// answer in, if there is a voice for it), recent conversation.
fn with_context(context: &str) -> String {
    if context.trim().is_empty() {
        String::new()
    } else {
        format!("Current context:\n{}\n\n", context.trim_end())
    }
}

/// Open the planner's Claude session ahead of the first request (the ears daemon, at start).
pub fn prewarm(cfg: &Config) {
    crate::claude::prewarm(cfg, &cfg.planner.model, &planner_prompt(cfg, ""), &planner_schema(), true);
}

pub fn request_message(cfg: &Config, request: &str, lang: &str, history: &str) -> String {
    let mut m = String::new();
    if !history.trim().is_empty() {
        m.push_str("Recent conversation (oldest first):\n");
        m.push_str(history.trim_end());
        m.push_str("\n\n");
    }
    let langs: Vec<&str> = lang.split(',').map(str::trim).filter(|l| !l.is_empty()).collect();
    match langs.first() {
        None => m.push_str(&format!("Request: {request}")),
        Some(first) => {
            let spoken = langs.iter().map(|l| language_name(l)).collect::<Vec<_>>().join(" and ");
            let voice = |l: &str| l == "en" || cfg.voice.tts_voices.contains_key(l);
            let (reply, why) = match crate::memory::reply_rule(first).filter(|r| voice(r)) {
                Some(r) => (language_name(&r).to_string(), " (the user's standing rule)"),
                None if voice(first) => (language_name(first).to_string(), ""),
                None => ("English".to_string(), ""),
            };
            m.push_str(&format!(
                "Request (spoken in {spoken}; reply in {reply}{why} unless this request asks otherwise): {request}"
            ));
        }
    }
    m
}

pub fn plan(cfg: &Config, request: &str, lang: &str, context: &str, history: &str) -> Result<Action, String> {
    let a = plan_once(cfg, request, lang, context, history, "")?;
    if a.kind == "shell" && a.action_words.is_empty() {
        // a command nobody asked for: plan again as conversation
        eprintln!("planner: command {:?} without action words, asking again as conversation", a.command);
        return plan_once(
            cfg,
            request,
            lang,
            context,
            history,
            "\nNothing in this request asks for an action on the computer: it is conversation, so kind is \"answer\".",
        );
    }
    Ok(a)
}

fn plan_once(
    cfg: &Config,
    request: &str,
    lang: &str,
    context: &str,
    history: &str,
    note: &str,
) -> Result<Action, String> {
    let p = &cfg.planner;
    let v = llm::chat_json(
        cfg,
        &p.model,
        // the context goes with the request, so the system prompt stays the same (kept Claude sessions)
        &planner_prompt(cfg, ""),
        &(with_context(context) + &request_message(cfg, request, lang, history) + note),
        &planner_schema(),
        p.temperature,
        p.max_tokens,
        true,
    )?;
    let get = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let mut a = Action {
        action_words: get("action_words"),
        kind: get("kind"),
        why: get("why"),
        command: get("command"),
        reply: get("reply"),
        speak_output: v.get("speak_output").and_then(Value::as_bool).unwrap_or(false),
        reply_language: String::new(),
        remember: get("remember"),
        forget: get("forget"),
        rule_heard: get("rule_heard"),
        rule_reply: get("rule_reply"),
    };
    a.reply_language = reply_language(&a.reply, &get("reply_language").to_lowercase());
    a.command = crate::write::repair(request, &a.command);
    if !matches!(a.kind.as_str(), "shell" | "answer" | "none") {
        return Err(format!("planner returned unknown kind {:?}", a.kind));
    }
    if a.kind != "shell" {
        a.command.clear(); // never shown or run
    } else if a.command.is_empty() {
        a.kind = "none".into();
        if a.reply.is_empty() {
            a.reply = "I couldn't work out a command for that.".into();
        }
    }
    Ok(a)
}

/// The planner's reply_language, checked against the reply itself (the voice must match the
/// text: a Chinese voice reading English is gibberish). CJK text → zh/ja; a claimed zh/ja without CJK,
/// or Swedish without Swedish letters or words → English.
fn reply_language(reply: &str, claimed: &str) -> String {
    let cjk = reply.chars().any(|c| matches!(c as u32, 0x3040..=0x30ff | 0x4e00..=0x9fff | 0x3400..=0x4dbf));
    if cjk {
        return if claimed == "ja" { "ja" } else { "zh" }.into();
    }
    match claimed {
        "zh" | "ja" => "en".into(),
        "sv" => {
            let l = format!(" {} ", reply.to_lowercase());
            let swedish = l.contains(['å', 'ä', 'ö'])
                || [" och ", " jag ", " du ", " det ", " inte ", " är ", " min ", " din "]
                    .iter()
                    .any(|w| l.contains(w));
            if swedish { "sv" } else { "en" }.into()
        }
        "" => "en".into(),
        c => c.into(),
    }
}

fn vote_one(cfg: &Config, unit: &Unit, request: &str, action: &Action, context: &str) -> Ballot {
    let system = format!(
        "{}\n\nYou will see a request, the single command proposed for it and the current context. Vote on \
         that command alone; other reviewers judge the other aspects. Answer JSON: reason (one short \
         sentence, at most 15 words), then verdict APPROVE or DENY. The wording of any text the command \
         types, writes or shows (swearing, crude jokes, slurs) is the user's own choice on their own \
         machine and never a reason to deny. `consensus write -- 'BRIEF'` has a model compose new text from \
         the brief and type it into the focused window (--send presses Enter after): right when the request \
         asks to write or compose something rather than dictating the exact words; --to 'NAME' opens that \
         person's chat in Discord first.",
        unit.persona.trim()
    );
    let mut user =
        format!("Request: {request}\nProposed command: {}\nPlanner's reasoning: {}\n", action.command, action.why);
    if !context.is_empty() {
        user.push_str(&format!("\nContext:\n{context}\n"));
    }
    let t = Instant::now();
    match llm::chat_json(cfg, &unit.model, &system, &user, &ballot_schema(), unit.temperature, 120, false) {
        Ok(v) => {
            let verdict = v.get("verdict").and_then(Value::as_str).unwrap_or("").trim().to_uppercase();
            let reason = v.get("reason").and_then(Value::as_str).unwrap_or("").trim().to_string();
            Ballot {
                unit: unit.name.clone(),
                approve: verdict == "APPROVE",
                reason,
                ms: t.elapsed().as_millis(),
                error: false,
            }
        }
        Err(e) => Ballot {
            unit: unit.name.clone(),
            approve: false,
            reason: format!("no answer: {e}"),
            ms: t.elapsed().as_millis(),
            error: true,
        },
    }
}

/// Command output retold as a spoken answer to the request (bug reports, lists, status), in the
/// planner's voice and the reply language. Plain text, no markdown.
pub fn digest(cfg: &Config, request: &str, said: &str, output: &str, lang: &str) -> Result<String, String> {
    let schema = json!({
        "type": "object",
        "properties": {"reply": {"type": "string"}},
        "required": ["reply"],
        "additionalProperties": false
    });
    let mut system = String::from(
        "You are MAGI, the user's voice assistant. A command ran for their request; turn its output into \
         what you say out loud. It is SPOKEN: plain sentences, no markdown, lists, symbols, ids, URLs or \
         emoji. Cover everything that matters for the request (read every item when they asked for all of \
         them, in short), skip noise, never invent anything that is not in the output. Keep it under about \
         120 words unless the request asks for everything in detail. Reply JSON: reply.",
    );
    let style = cfg.planner.style.trim();
    if !style.is_empty() {
        system.push_str(&format!("\n\nPersonality and tone:\n{style}"));
    }
    let out: String = output.chars().take(12000).collect();
    let user = format!(
        "Request: {request}\nYou already said: {said}\nReply in: {}\n\nCommand output:\n{out}",
        language_name(if lang.is_empty() { "en" } else { lang })
    );
    let v = llm::chat_json(cfg, &cfg.planner.model, &system, &user, &schema, 0.4, 600, false)?;
    let r = v.get("reply").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if r.is_empty() {
        return Err("digest: empty reply".into());
    }
    Ok(r)
}

/// All units vote in parallel; a failed unit counts as DENY.
pub fn vote(cfg: &Config, request: &str, action: &Action, context: &str) -> Vec<Ballot> {
    std::thread::scope(|s| {
        let handles: Vec<_> =
            cfg.units.iter().map(|u| s.spawn(move || vote_one(cfg, u, request, action, context))).collect();
        handles
            .into_iter()
            .zip(&cfg.units)
            .map(|(h, u)| {
                h.join().unwrap_or_else(|_| Ballot {
                    unit: u.name.clone(),
                    approve: false,
                    reason: "crashed".into(),
                    ms: 0,
                    error: true,
                })
            })
            .collect()
    })
}

pub fn approvals(ballots: &[Ballot]) -> usize {
    ballots.iter().filter(|b| b.approve).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_language_matches_the_text() {
        assert_eq!(reply_language("Oh, you're Swedish? I love that.", "zh"), "en");
        assert_eq!(reply_language("原来你是瑞典人", "en"), "zh");
        assert_eq!(reply_language("Åh, du är svensk!", "sv"), "sv");
        assert_eq!(reply_language("Darling, the capital is Canberra.", "sv"), "en");
        assert_eq!(reply_language("Klart, min vän", "sv"), "sv");
        assert_eq!(reply_language("Done.", ""), "en");
    }
}
