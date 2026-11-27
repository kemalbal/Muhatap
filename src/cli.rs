//! The command line for coding agents (Claude Code, Codex) and scripts: `muhatap <verb> ...`.
//!
//! One verb table drives both the parser and `muhatap help`. Data verbs work on the files, so they run while the app
//! is closed; `call` and `status` talk to the running app through the control socket (see `control`). Every verb
//! takes `--json`. Exit codes are in [`crate::leads::exit`].

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::PathBuf;

use serde_json::{Value, json};

use crate::config::Config;
use crate::leads::{
    CallFix, ContactSummary, Detail, LeadsError, ListFilter, ManualCall, Patch, Resolved, Response, StatusInfo, exit,
    looks_like_number, whatsapp_url,
};
use crate::leads::{Leads, Request};
use crate::paths::Paths;
use crate::skill;

type Result<T, E = LeadsError> = std::result::Result<T, E>;

/// One option of a verb. `value` is the placeholder shown in help; `None` marks a switch.
#[derive(Debug)]
pub struct Opt {
    pub name: &'static str,
    pub value: Option<&'static str>,
    pub about: &'static str,
}

#[derive(Debug)]
pub struct Verb {
    pub name: &'static str,
    /// Positional arguments as shown in help.
    pub args: &'static str,
    pub about: &'static str,
    pub options: &'static [Opt],
    pub min_args: usize,
    pub max_args: usize,
}

const fn val(name: &'static str, value: &'static str, about: &'static str) -> Opt {
    Opt { name, value: Some(value), about }
}

const fn switch(name: &'static str, about: &'static str) -> Opt {
    Opt { name, value: None, about }
}

/// The verbs. Parser and help are both generated from this table.
pub const VERBS: &[Verb] = &[
    Verb {
        name: "list",
        args: "",
        about: "List contacts.",
        options: &[
            val("status", "S", "Only contacts with this status."),
            switch("due", "Only contacts due today by the follow-up rules, in work order."),
            val(
                "section",
                "S",
                "Only one section, in work order: awaiting, promised, followup, stale, onhold, scheduled, not_due, \
                 closed, nonumber (no usable number) or all.",
            ),
            val("search", "TEXT", "Text in any column or part of a number."),
        ],
        min_args: 0,
        max_args: 0,
    },
    Verb {
        name: "find",
        args: "<name|number|id>",
        about: "Resolve a query to one contact, several (exit 3) or none (exit 2).",
        options: &[],
        min_args: 1,
        max_args: 1,
    },
    Verb {
        name: "show",
        args: "<contact>",
        about: "All columns, recent calls, notes and archive folders of a contact.",
        options: &[],
        min_args: 1,
        max_args: 1,
    },
    Verb {
        name: "calls",
        args: "<contact>",
        about: "Call history of a contact, newest first.",
        options: &[val("limit", "N", "Number of calls (default 20).")],
        min_args: 1,
        max_args: 1,
    },
    Verb {
        name: "transcript",
        args: "<contact>",
        about: "Print a call's transcript (the newest one unless --date is given).",
        options: &[
            switch("last", "The newest call (the default)."),
            val("date", "YYYY-MM-DD", "The newest call of that day."),
            switch("live", "The live text instead of the after-call transcript."),
        ],
        min_args: 1,
        max_args: 1,
    },
    Verb {
        name: "set",
        args: "<contact>",
        about: "Change status, next step and/or next-step date. Nothing else can be changed.",
        options: &[
            val("status", "S", "New status."),
            val("next-step", "TEXT", "New next step (\"\" clears it)."),
            val("next-date", "YYYY-MM-DD", "Next-step date (\"\" clears it)."),
        ],
        min_args: 1,
        max_args: 1,
    },
    Verb {
        name: "note",
        args: "<contact> TEXT",
        about: "Append a note about a contact (notes.csv).",
        options: &[],
        min_args: 2,
        max_args: usize::MAX,
    },
    Verb {
        name: "log",
        args: "<contact>",
        about: "Log a call, message or meeting the user made by hand (calls.csv). Reached unless --not-reached.",
        options: &[
            switch("not-reached", "The other side was not reached (no answer, message not answered)."),
            val("outcome", "O", "Outcome; a profile outcome applies its effect (status, date required, opt-out)."),
            val("note", "T", "Note about the call."),
            val(
                "next-date",
                "YYYY-MM-DD",
                "Next call; also sets the next-step date. Required by some outcomes (exit 5).",
            ),
            val("status", "S", "New status (only when it differs); default: the outcome's effect."),
            val("channel", "C", "How: phone (default), whatsapp or in-person."),
        ],
        min_args: 1,
        max_args: 1,
    },
    Verb {
        name: "fix",
        args: "<contact>",
        about: "Correct a logged call, or remove one logged by mistake. The contact's latest call unless --time.",
        options: &[
            val("time", "YYYY-MM-DD HH:MM", "The call to correct, by its time as `show` lists it."),
            switch("reached", "The other side was reached (calls logged by hand only)."),
            switch("not-reached", "The other side was not reached (calls logged by hand only)."),
            val("outcome", "O", "New outcome; \"\" clears it."),
            val("note", "T", "New note; \"\" clears it."),
            val("next-date", "YYYY-MM-DD", "New next-call date; \"\" clears it. The next-step date follows it."),
            switch("delete", "Remove the record (not a call with a recording or transcript)."),
        ],
        min_args: 1,
        max_args: 1,
    },
    Verb {
        name: "add",
        args: "<number>",
        about: "Add a contact (source \"Muhatap CLI\"). An existing number is left alone.",
        options: &[
            val("name", "N", "Name."),
            val("interest", "I", "Interest."),
            val("note", "T", "Note stored in the notes column."),
        ],
        min_args: 1,
        max_args: 1,
    },
    Verb {
        name: "whatsapp",
        args: "<contact|number>",
        about: "Open a WhatsApp chat on this computer.",
        options: &[val("text", "T", "Message text to prefill.")],
        min_args: 1,
        max_args: 1,
    },
    Verb {
        name: "call",
        args: "<contact>",
        about: "Dial through the phone (needs the running app; refused during a call or when the phone is away).",
        options: &[],
        min_args: 1,
        max_args: 1,
    },
    Verb {
        name: "status",
        args: "",
        about: "App, phone, engine and active card (needs the running app).",
        options: &[],
        min_args: 0,
        max_args: 0,
    },
    Verb {
        name: "statuses",
        args: "",
        about: "Valid statuses with counts: the profile's list in order, then others found in the file.",
        options: &[],
        min_args: 0,
        max_args: 0,
    },
    Verb {
        name: "skill",
        args: "",
        about: "Print the agent skill (SKILL.md). Writes nothing; install it from Settings > Agents.",
        options: &[],
        min_args: 0,
        max_args: 0,
    },
    Verb { name: "help", args: "[verb]", about: "This reference.", options: &[], min_args: 0, max_args: 1 },
];

/// Whether the first command-line argument is a CLI verb (so `main` runs the CLI instead of the app).
pub fn is_verb(arg: &str) -> bool {
    matches!(arg, "--help" | "-h") || VERBS.iter().any(|v| v.name == arg)
}

/// The full reference, generated from [`VERBS`].
pub fn help_text(only: Option<&str>) -> String {
    let mut out = String::new();
    if only.is_none() {
        out.push_str(
            "muhatap <verb> [arguments] [--json]\n\n\
             Command line for the Muhatap contact list and call archive. Every verb accepts --json.\n\
             A <contact> is an id, a phone number or part of a name (Turkish letters fold: i = İ = ı = I).\n\
             Several matches are never guessed: the verb exits 3 and lists the candidates.\n\n",
        );
    }
    for v in VERBS.iter().filter(|v| only.is_none_or(|o| o == v.name)) {
        let mut head = format!("muhatap {}", v.name);
        if !v.args.is_empty() {
            head.push(' ');
            head.push_str(v.args);
        }
        for o in v.options {
            match o.value {
                Some(p) => head.push_str(&format!(" [--{} {p}]", o.name)),
                None => head.push_str(&format!(" [--{}]", o.name)),
            }
        }
        out.push_str(&format!("{head}\n    {}\n", v.about));
        for o in v.options {
            out.push_str(&format!("      --{:<10} {}\n", o.name, o.about));
        }
    }
    if only.is_none() {
        out.push_str(
            "\nExit codes: 0 done, 1 error or bad usage, 2 not found, 3 ambiguous, 4 app not running, 5 refused.\n\
             Install the agent skill from the app: Settings > Agents.\n",
        );
    }
    out
}

/// A parsed command line.
#[derive(Debug)]
pub struct Parsed {
    pub verb: &'static Verb,
    pub json: bool,
    pub args: Vec<String>,
    values: HashMap<&'static str, String>,
    switches: HashSet<&'static str>,
}

impl Parsed {
    pub fn value(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    pub fn has(&self, name: &str) -> bool {
        self.switches.contains(name)
    }
}

/// Parses `args` (without the program name). `--name value`, `--name=value` and a bare `--` (everything after it is
/// positional) are understood.
pub fn parse(args: &[String]) -> std::result::Result<Parsed, String> {
    let Some(first) = args.first() else { return Err("no verb given; run `muhatap help`".into()) };
    let name = if matches!(first.as_str(), "--help" | "-h") { "help" } else { first.as_str() };
    let verb =
        VERBS.iter().find(|v| v.name == name).ok_or_else(|| format!("unknown verb {name:?}; run `muhatap help`"))?;
    let mut parsed = Parsed { verb, json: false, args: Vec::new(), values: HashMap::new(), switches: HashSet::new() };
    let mut rest = args[1..].iter();
    let mut literal = false;
    while let Some(arg) = rest.next() {
        let flag = (!literal && arg.starts_with("--") && arg.len() > 2).then(|| &arg[2..]);
        let Some(flag) = flag else {
            if arg == "--" && !literal {
                literal = true;
            } else {
                parsed.args.push(arg.clone());
            }
            continue;
        };
        let (key, inline) = match flag.split_once('=') {
            Some((k, v)) => (k, Some(v.to_string())),
            None => (flag, None),
        };
        if key == "json" {
            parsed.json = true;
            continue;
        }
        let opt = verb
            .options
            .iter()
            .find(|o| o.name == key)
            .ok_or_else(|| format!("{}: unknown option --{key}", verb.name))?;
        if opt.value.is_some() {
            let value = match inline {
                Some(v) => v,
                None => rest.next().cloned().ok_or_else(|| format!("{}: --{key} needs a value", verb.name))?,
            };
            parsed.values.insert(opt.name, value);
        } else if inline.is_some() {
            return Err(format!("{}: --{key} takes no value", verb.name));
        } else {
            parsed.switches.insert(opt.name);
        }
    }
    if parsed.args.len() < verb.min_args || parsed.args.len() > verb.max_args {
        let usage = format!("muhatap {} {}", verb.name, verb.args);
        return Err(format!("wrong number of arguments; usage: {}", usage.trim()));
    }
    Ok(parsed)
}

/// What the CLI needs from its surroundings; tests substitute fakes.
pub struct Env<'a> {
    pub paths: &'a Paths,
    /// Opens a URL with the OS handler.
    pub opener: &'a dyn Fn(&str) -> anyhow::Result<()>,
    /// The executable path written into the skill text.
    pub exe: PathBuf,
}

/// The result of a verb: the JSON form, the human form and the exit code.
struct Reply {
    json: Value,
    text: String,
    code: i32,
    /// A line for stderr (the verb worked, but part of it did not).
    warning: Option<String>,
}

impl Reply {
    fn new(json: Value, text: impl Into<String>) -> Self {
        Self { json, text: text.into(), code: exit::OK, warning: None }
    }
}

/// Runs the CLI and returns the process exit code. Output goes to `out`; errors to `err` (and, with `--json`, a
/// JSON object to `out`).
pub fn run(args: &[String], env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let parsed = match parse(args) {
        Ok(p) => p,
        Err(msg) => {
            let json = args.iter().any(|a| a == "--json");
            return report(json, &LeadsError::Other(anyhow::anyhow!(msg)), out, err);
        }
    };
    match dispatch(&parsed, env) {
        Ok(reply) => {
            let shown = if parsed.json {
                serde_json::to_string_pretty(&reply.json).unwrap_or_default()
            } else {
                reply.text.trim_end().to_string()
            };
            if !shown.is_empty() {
                let _ = writeln!(out, "{shown}");
            }
            let _ = out.flush();
            if let Some(w) = &reply.warning {
                let _ = writeln!(err, "{w}");
            }
            reply.code
        }
        Err(e) => report(parsed.json, &e, out, err),
    }
}

fn report(json: bool, e: &LeadsError, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let code = e.code();
    if json {
        let mut obj = json!({ "ok": false, "code": code, "error": e.to_string() });
        if let LeadsError::Ambiguous { candidates, .. } = e {
            obj["candidates"] = json!(candidates);
        }
        let _ = writeln!(out, "{}", serde_json::to_string_pretty(&obj).unwrap_or_default());
    } else {
        let _ = writeln!(err, "error: {e}");
        if let LeadsError::Ambiguous { candidates, .. } = e {
            for c in candidates {
                let _ = writeln!(err, "  {}", one_line(c));
            }
        }
    }
    let _ = out.flush();
    code
}

fn load_config(env: &Env) -> Result<Config> {
    Config::load(&env.paths.config_file).map_err(LeadsError::Other)
}

fn open_leads(env: &Env) -> Result<Leads> {
    Leads::open(&load_config(env)?, env.paths)
}

fn dispatch(p: &Parsed, env: &Env) -> Result<Reply> {
    match p.verb.name {
        "help" => {
            let only = p.args.first().map(String::as_str);
            if let Some(o) = only
                && !VERBS.iter().any(|v| v.name == o)
            {
                return Err(LeadsError::NotFound(format!("no verb {o:?}")));
            }
            let text = help_text(only);
            Ok(Reply::new(json!({ "help": text }), text))
        }
        "skill" => {
            let text = skill::render(&env.exe);
            Ok(Reply::new(json!({ "skill": text }), text))
        }
        "status" => status(env),
        "call" => call(p, env),
        _ => data_verb(p, env),
    }
}

fn data_verb(p: &Parsed, env: &Env) -> Result<Reply> {
    let mut leads = open_leads(env)?;
    let query = p.args.first().map_or("", String::as_str);
    match p.verb.name {
        "list" => {
            let filter = ListFilter {
                status: p.value("status").map(str::to_string),
                search: p.value("search").map(str::to_string),
                due: p.has("due"),
                section: p.value("section").map(str::to_string),
            };
            let items = leads.list_items(&filter)?;
            let text = if items.is_empty() {
                "No contacts.".to_string()
            } else {
                items.iter().map(|i| format!("{}  ({})", one_line(&i.contact), i.reason)).collect::<Vec<_>>().join("\n")
            };
            Ok(Reply::new(json!(items), text))
        }
        "find" => {
            let resolved = leads.resolve(query);
            let (code, text) = match &resolved {
                Resolved::One { contact } => (exit::OK, one_line(contact)),
                Resolved::Many { contacts } => {
                    let lines: Vec<String> = contacts.iter().map(one_line).collect();
                    (exit::AMBIGUOUS, format!("{} contacts match:\n{}", contacts.len(), lines.join("\n")))
                }
                Resolved::None => (exit::NOT_FOUND, format!("no contact matches {query:?}")),
            };
            Ok(Reply { json: json!(resolved), text, code, warning: None })
        }
        "show" => {
            let c = leads.resolve_one(query)?.clone();
            let d = leads.detail(&c)?;
            let text = detail_text(&d, leads.ui_language());
            Ok(Reply::new(json!(d), text))
        }
        "calls" => {
            let limit = match p.value("limit") {
                Some(n) => {
                    n.parse::<usize>().map_err(|_| LeadsError::Other(anyhow::anyhow!("--limit needs a number")))?
                }
                None => 20,
            };
            let c = leads.resolve_one(query)?.clone();
            let calls = leads.calls_of(&c, limit)?;
            let text = if calls.is_empty() {
                "No calls.".to_string()
            } else {
                calls.iter().map(call_line).collect::<Vec<_>>().join("\n")
            };
            Ok(Reply::new(json!(calls), text))
        }
        "transcript" => {
            let c = leads.resolve_one(query)?.clone();
            let t = leads.transcript(&c, p.value("date"), p.has("live"))?;
            let text = t.text.clone();
            Ok(Reply::new(json!(t), text))
        }
        "set" => {
            let c = leads.resolve_one(query)?.clone();
            let patch = Patch {
                status: p.value("status").map(str::to_string),
                next_step: p.value("next-step").map(str::to_string),
                next_step_date: p.value("next-date").map(str::to_string),
                interest: None,
            };
            let s = leads.update(&c, &patch)?;
            Ok(Reply::new(json!(s), format!("Updated: {}", one_line(&s))))
        }
        "note" => {
            let c = leads.resolve_one(query)?.clone();
            let text = p.args[1..].join(" ");
            let n = leads.add_note(&c, &text)?;
            Ok(Reply::new(json!(n), format!("Note saved for {} ({}).", n.name, n.number)))
        }
        "log" => {
            let c = leads.resolve_one(query)?.clone();
            let call = ManualCall {
                reached: !p.has("not-reached"),
                outcome: p.value("outcome").unwrap_or("").to_string(),
                note: p.value("note").unwrap_or("").to_string(),
                next_call: p.value("next-date").unwrap_or("").to_string(),
                status: p.value("status").unwrap_or("").to_string(),
                channel: p.value("channel").unwrap_or("").to_string(),
            };
            let logged = leads.log_call(&c, &call)?;
            let r = &logged.record;
            let text = format!("Call logged for {} ({}): {}", r.name, r.number, call_line(r));
            // The call is recorded either way, so the exit code stays 0 (a retry would duplicate it); the contact
            // problem goes to stderr and into the JSON.
            let mut json = json!(r);
            json["contact_error"] = json!(logged.contact_error);
            let warning = logged.contact_error.as_ref().map(|e| format!("warning: call logged, but {e}"));
            Ok(Reply { json, text, code: exit::OK, warning })
        }
        "fix" => {
            let c = leads.resolve_one(query)?.clone();
            let calls = leads.calls_of(&c, 500)?;
            let old = match p.value("time").map(str::trim) {
                Some(t) => calls.iter().find(|r| r.time == t).ok_or_else(|| {
                    LeadsError::NotFound(format!("no call at {t:?} for this contact; `show` lists its calls"))
                })?,
                None => calls.first().ok_or_else(|| LeadsError::NotFound("this contact has no logged calls".into()))?,
            }
            .clone();
            let reached = match (p.has("reached"), p.has("not-reached")) {
                (true, true) => {
                    return Err(LeadsError::Other(anyhow::anyhow!("give --reached or --not-reached, not both")));
                }
                (true, false) => Some(true),
                (false, true) => Some(false),
                (false, false) => None,
            };
            let fix = CallFix {
                reached,
                outcome: p.value("outcome").map(String::from),
                note: p.value("note").map(String::from),
                next_call: p.value("next-date").map(String::from),
                delete: p.has("delete"),
            };
            let fixed = leads.fix_call(&c, &old, &fix)?;
            let text = match &fixed.record {
                Some(r) => format!("Corrected the call of {} for {}: {}", r.time, r.name, call_line(r)),
                None => format!(
                    "Removed the call of {} for {}. The contact's status and next-step date were not changed.",
                    old.time, old.name
                ),
            };
            let warning = fixed.contact_error.as_ref().map(|e| format!("warning: call corrected, but {e}"));
            Ok(Reply { json: json!(fixed), text, code: exit::OK, warning })
        }
        "add" => {
            let a = leads.add(
                query,
                p.value("name").unwrap_or(""),
                p.value("interest").unwrap_or(""),
                p.value("note").unwrap_or(""),
            )?;
            let text = if a.created {
                format!("Added: {}", one_line(&a.contact))
            } else {
                format!("Already in the contacts, left unchanged: {}", one_line(&a.contact))
            };
            Ok(Reply::new(json!(a), text))
        }
        "whatsapp" => {
            let text = p.value("text");
            let (url, who) = match leads.resolve_one(query) {
                Ok(c) => (leads.whatsapp_url(c, text)?, leads.resolve_summary(query)?.name),
                Err(LeadsError::NotFound(_)) if looks_like_number(query) => {
                    (whatsapp_url(query, leads.default_country_code(), text)?, query.trim().to_string())
                }
                Err(e) => return Err(e),
            };
            (env.opener)(&url).map_err(|e| LeadsError::Other(e.context("opening WhatsApp")))?;
            Ok(Reply::new(json!({ "opened": true, "url": url }), format!("Opened WhatsApp for {who}.")))
        }
        "statuses" => {
            let counts = leads.statuses();
            let rows: Vec<Value> = counts
                .iter()
                .map(|(s, n)| json!({ "status": s, "count": n, "in_profile": leads.is_profile_status(s) }))
                .collect();
            let text = if counts.is_empty() {
                "No statuses: the status column is not mapped, or the profile has none and none are in use.".to_string()
            } else {
                let line = |(s, n): &(String, usize)| {
                    let mark = if leads.is_profile_status(s) { "" } else { "  [in the file, not in the profile]" };
                    format!("{s} ({n}){mark}")
                };
                counts.iter().map(line).collect::<Vec<_>>().join("\n")
            };
            Ok(Reply::new(json!(rows), text))
        }
        other => Err(LeadsError::Other(anyhow::anyhow!("verb {other} is not implemented"))),
    }
}

/// Sends a request to the running app. `NotRunning` becomes exit code 4.
fn remote(env: &Env, req: &Request) -> Result<Response> {
    crate::control::send(&env.paths.control_file, req).map_err(|e| match e {
        crate::control::ClientError::NotRunning => LeadsError::AppNotRunning(
            "the Muhatap app is not running; start it first (it owns the phone connection)".into(),
        ),
        crate::control::ClientError::Io(msg) => LeadsError::Other(anyhow::anyhow!("talking to the Muhatap app: {msg}")),
    })
}

/// Turns a failed control response into the error with the matching exit code.
fn response_error(r: &Response) -> LeadsError {
    match r.code {
        exit::NOT_FOUND => LeadsError::NotFound(r.message.clone()),
        exit::REFUSED => LeadsError::Refused(r.message.clone()),
        exit::APP_NOT_RUNNING => LeadsError::AppNotRunning(r.message.clone()),
        _ => LeadsError::Other(anyhow::anyhow!("{}", r.message)),
    }
}

fn status(env: &Env) -> Result<Reply> {
    let r = remote(env, &Request::Status)?;
    if !r.ok {
        return Err(response_error(&r));
    }
    let s: StatusInfo = serde_json::from_value(r.data.clone()).map_err(|e| LeadsError::Other(e.into()))?;
    let phone = match (s.phone_state.as_str(), s.phone.as_deref()) {
        ("not_configured", _) => "not configured".to_string(),
        ("off", _) => "off (used without a phone; dial from the phone yourself)".to_string(),
        (state, Some(p)) => format!("{state} ({p})"),
        (state, None) => state.to_string(),
    };
    let card = s.card.as_ref().map_or_else(|| "none".to_string(), |c| format!("{} ({})", c.number, c.phase));
    let text = format!(
        "Muhatap {} (pid {})\nphone: {phone}\nengine: {}\nactive card: {card}\ncontacts: {}\ndial mode: {}",
        s.version, s.pid, s.engine, s.contacts, s.dial_mode
    );
    Ok(Reply::new(r.data, text))
}

fn call(p: &Parsed, env: &Env) -> Result<Reply> {
    let leads = open_leads(env)?;
    let c = leads.resolve_summary(&p.args[0])?;
    let r = remote(env, &Request::Call { number: c.phone.clone() })?;
    if !r.ok {
        return Err(response_error(&r));
    }
    let mode = r.data.get("mode").and_then(Value::as_str).unwrap_or("dial").to_string();
    let how = if mode == "call" { "Calling" } else { "Opened the dialler for" };
    Ok(Reply::new(
        json!({ "ok": true, "contact": c, "mode": mode }),
        format!("{how} {} ({}). {}", c.name, c.phone, r.message).trim().to_string(),
    ))
}

// ---- human formatting ------------------------------------------------------------------------------------------

fn one_line(c: &ContactSummary) -> String {
    let mut line = String::new();
    if !c.id.is_empty() {
        line.push_str(&format!("{}  ", c.id));
    }
    line.push_str(&format!("{}  {}", c.name, c.phone));
    if !c.status.is_empty() {
        line.push_str(&format!("  [{}]", c.status));
    }
    match (c.next_step.is_empty(), c.next_step_date.is_empty()) {
        (false, false) => line.push_str(&format!("  next: {} ({})", c.next_step, c.next_step_date)),
        (false, true) => line.push_str(&format!("  next: {}", c.next_step)),
        (true, false) => line.push_str(&format!("  next on {}", c.next_step_date)),
        (true, true) => {}
    }
    line
}

fn call_line(r: &crate::store::CallRecord) -> String {
    let dir = match r.direction {
        crate::store::Direction::Incoming => "in",
        crate::store::Direction::Outgoing => "out",
    };
    let dur = r.duration_sec.map_or(String::new(), |s| format!(" {}:{:02}", s / 60, s % 60));
    let mut line = format!("{} {dir}{dur}", r.time);
    if !r.channel.trim().is_empty() {
        line.push_str(&format!(" [{}]", r.channel.trim()));
    }
    for part in [&r.outcome, &r.note] {
        if !part.is_empty() {
            line.push_str(&format!("  {}", part.replace('\n', " ")));
        }
    }
    if !r.next_call.is_empty() {
        line.push_str(&format!("  (next call {})", r.next_call));
    }
    line
}

fn detail_text(d: &Detail, lang: crate::config::UiLanguage) -> String {
    let f = &d.followup;
    let today = chrono::Local::now().date_naive();
    let due = if f.due_today { ", due today" } else { "" };
    let mut out = vec![
        one_line(&d.contact),
        String::new(),
        format!("Follow-up: {}{due} — {}", f.section.as_str(), f.reason_text(lang)),
    ];
    if let Some(date) = f.next_date {
        out.push(format!("  next: {}", date.format("%Y-%m-%d")));
    }
    out.push(format!("  tries since the last two-way contact: {}", f.attempts));
    match &f.last_contact {
        Some(last) => {
            out.push(format!("  last contact: {} ({})", last.text(lang, today), last.at.format("%Y-%m-%d %H:%M")))
        }
        None => out.push("  last contact: none".to_string()),
    }
    out.push(String::new());
    out.push("Fields:".to_string());
    out.extend(d.fields.iter().map(|(k, v)| format!("  {k}: {}", v.replace('\n', " "))));
    out.push(String::new());
    out.push(format!("Calls ({}):", d.calls.len()));
    out.extend(d.calls.iter().map(|c| format!("  {}", call_line(c))));
    out.push(format!("Notes ({}):", d.notes.len()));
    out.extend(d.notes.iter().map(|n| format!("  {} [{}] {}", n.time, n.source, n.note.replace('\n', " "))));
    out.push(format!("Archive ({}):", d.archives.len()));
    for a in &d.archives {
        let files: Vec<&str> = [
            a.transcript.as_ref().map(|_| "transcript"),
            a.live.as_ref().map(|_| "live"),
            a.summary.as_ref().map(|_| "summary"),
            a.audio.as_ref().map(|_| "audio"),
        ]
        .into_iter()
        .flatten()
        .collect();
        out.push(format!("  {} {} [{}] {}", a.start, a.state, files.join(","), a.folder));
    }
    out.join("\n")
}

/// Opens a URL with the OS handler, without a console window and without shell parsing of `&`.
/// Whether a program handles `<scheme>:` links on this computer: on Windows the `HKEY_CLASSES_ROOT\<scheme>` key
/// with a "URL Protocol" value, which an installed WhatsApp registers for `whatsapp:`. [`open_url`] cannot tell, as
/// Windows answers a link nothing handles with a dialog of its own. Elsewhere it is assumed.
pub fn has_url_handler(scheme: &str) -> bool {
    #[cfg(windows)]
    {
        use winreg::RegKey;
        use winreg::enums::HKEY_CLASSES_ROOT;
        RegKey::predef(HKEY_CLASSES_ROOT).open_subkey(scheme).is_ok_and(|k| k.get_raw_value("URL Protocol").is_ok())
    }
    #[cfg(not(windows))]
    {
        let _ = scheme;
        true
    }
}

pub fn open_url(url: &str) -> anyhow::Result<()> {
    #[cfg(windows)]
    let mut cmd = {
        let mut c = std::process::Command::new("rundll32.exe");
        c.args(["url.dll,FileProtocolHandler", url]);
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(url);
        c
    };
    #[cfg(not(any(windows, target_os = "macos")))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url);
        c
    };
    crate::hide_console(&mut cmd);
    cmd.spawn().map_err(|e| anyhow::anyhow!("starting the OS URL handler: {e}"))?;
    Ok(())
}

/// Release builds have the `windows` subsystem, so a console shell gives them no usable stdout. Pipes and files are
/// inherited and keep working; when a standard handle is missing, attach to the parent's console and point the
/// handle at it.
#[cfg(windows)]
pub fn attach_console() {
    use std::os::windows::io::IntoRawHandle;

    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };
    let missing = |id| {
        // SAFETY: GetStdHandle only reads the process's standard handle table.
        let h = unsafe { GetStdHandle(id) };
        h.is_null() || h == INVALID_HANDLE_VALUE
    };
    let (no_out, no_err) = (missing(STD_OUTPUT_HANDLE), missing(STD_ERROR_HANDLE));
    if !(no_out || no_err) {
        return;
    }
    // SAFETY: plain Win32 calls; the opened console handle is leaked on purpose (it lives as long as the process).
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return;
        }
    }
    let Ok(conout) = std::fs::OpenOptions::new().read(true).write(true).open("CONOUT$") else { return };
    let handle = conout.into_raw_handle();
    // SAFETY: `handle` is a valid console output handle owned by the process from here on.
    unsafe {
        if no_out {
            SetStdHandle(STD_OUTPUT_HANDLE, handle);
        }
        if no_err {
            SetStdHandle(STD_ERROR_HANDLE, handle);
        }
    }
}

#[cfg(not(windows))]
pub fn attach_console() {}

/// The whole CLI entry point used by `main`: console, paths, run, exit code.
pub fn main_with(args: &[String]) -> i32 {
    attach_console();
    let paths = match Paths::detect() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e:#}");
            return exit::ERROR;
        }
    };
    let env = Env { paths: &paths, opener: &open_url, exe: skill::current_exe() };
    let (mut out, mut err) = (std::io::stdout().lock(), std::io::stderr().lock());
    run(args, &env, &mut out, &mut err)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| (*x).to_string()).collect()
    }

    #[test]
    fn parses_options_switches_and_literals() {
        let p = parse(&s(&["set", "A1", "--status", "talked", "--next-date=2026-12-01", "--json"])).unwrap();
        assert_eq!(p.verb.name, "set");
        assert!(p.json);
        assert_eq!(p.args, ["A1"]);
        assert_eq!(p.value("status"), Some("talked"));
        assert_eq!(p.value("next-date"), Some("2026-12-01"));
        let p = parse(&s(&["list", "--due", "--search", "ali"])).unwrap();
        assert!(p.has("due") && !p.json);
        let p = parse(&s(&["note", "A1", "called", "back", "--", "--not-a-flag"])).unwrap();
        assert_eq!(p.args, ["A1", "called", "back", "--not-a-flag"]);
        assert_eq!(parse(&s(&["--help"])).unwrap().verb.name, "help");
    }

    #[test]
    fn rejects_bad_command_lines() {
        for bad in [
            vec![],
            vec!["frobnicate"],
            vec!["list", "--bogus"],
            vec!["list", "extra"],
            vec!["find"],
            vec!["set", "A1", "--status"],
            vec!["list", "--due=yes"],
            vec!["note", "A1"],
        ] {
            assert!(parse(&s(&bad)).is_err(), "{bad:?}");
        }
        assert!(is_verb("list") && is_verb("--help") && !is_verb("--demo") && !is_verb("--minimized"));
    }

    #[test]
    fn help_lists_every_verb_and_option() {
        let h = help_text(None);
        for v in VERBS {
            assert!(h.contains(&format!("muhatap {}", v.name)), "{}", v.name);
            for o in v.options {
                assert!(h.contains(&format!("--{}", o.name)));
            }
        }
        assert!(h.contains("Settings > Agents"));
        assert!(!VERBS.iter().any(|v| v.name == "install-skill"));
        assert!(help_text(Some("find")).starts_with("muhatap find"));
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        paths: Paths,
        opened: std::cell::RefCell<Vec<String>>,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().join("cfg"), dir.path().join("local"));
        paths.ensure().unwrap();
        std::fs::write(
            &paths.config_file,
            "[contacts]\nid = \"id\"\nnext_step_date = \"next_step_date\"\n[profile]\nstatuses = []\n",
        )
        .unwrap();
        std::fs::write(
            paths.default_data_dir.join("contacts.csv"),
            "id,phone,name,status,next_step,next_step_date,notes,interest,source\n\
             A001,+905321110001,Ibrahim Yilmaz,new,call back,2026-01-02,,2+1,\n\
             A002,+905322220002,Ayse Demir,talked,,,,,\n\
             A003,+905333330003,Ayse Kaya,new,,,,,\n",
        )
        .unwrap();
        Fixture { _dir: dir, paths, opened: Default::default() }
    }

    fn run_cli(f: &Fixture, args: &[&str]) -> (i32, String, String) {
        let opener = |u: &str| -> anyhow::Result<()> {
            f.opened.borrow_mut().push(u.to_string());
            Ok(())
        };
        let env = Env { paths: &f.paths, opener: &opener, exe: PathBuf::from("C:/x/muhatap.exe") };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(&s(args), &env, &mut out, &mut err);
        (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
    }

    #[test]
    fn exit_codes_and_output() {
        let f = fixture();
        let (code, out, _) = run_cli(&f, &["find", "ibrahim", "--json"]);
        assert_eq!(code, exit::OK);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["match"], "one");
        assert_eq!(v["contact"]["id"], "A001");

        let (code, out, _) = run_cli(&f, &["find", "ayse"]);
        assert_eq!(code, exit::AMBIGUOUS);
        assert!(out.contains("A002") && out.contains("A003"));
        assert_eq!(run_cli(&f, &["find", "nobody"]).0, exit::NOT_FOUND);

        let (code, out, err) = run_cli(&f, &["show", "ayse", "--json"]);
        assert_eq!((code, err.as_str()), (exit::AMBIGUOUS, ""));
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["ok"], false);
        assert_eq!(v["candidates"].as_array().unwrap().len(), 2);

        let (code, _, err) = run_cli(&f, &["show", "ayse"]);
        assert_eq!(code, exit::AMBIGUOUS);
        assert!(err.contains("A002") && err.contains("A003"));
        assert_eq!(run_cli(&f, &["show", "nobody"]).0, exit::NOT_FOUND);
        assert_eq!(run_cli(&f, &["list", "--bogus"]).0, exit::ERROR);
        assert_eq!(run_cli(&f, &["set", "A001"]).0, exit::ERROR);
    }

    #[test]
    fn data_verbs_end_to_end() {
        let f = fixture();
        // Due by the rules, in work order: A001's date has passed; A002 and A003 were never reached, so the daily
        // quota brings them up.
        let (code, out, _) = run_cli(&f, &["list", "--due", "--json"]);
        assert_eq!(code, 0);
        let v: Value = serde_json::from_str(&out).unwrap();
        let rows = v.as_array().unwrap();
        assert_eq!(rows.len(), 3, "{out}");
        assert_eq!((rows[0]["id"].as_str(), rows[0]["section"].as_str()), (Some("A001"), Some("promised")));
        assert_eq!((rows[0]["key"].as_str(), rows[0]["due"].as_str()), (Some("id:A001"), Some("2026-01-02")));
        assert!(rows[0]["reason"].as_str().is_some_and(|r| !r.is_empty()) && rows[0]["last_contact"].is_null());
        assert_eq!((rows[1]["section"].as_str(), rows[1]["quota"].as_bool()), (Some("stale"), Some(true)));
        let (code, out, _) = run_cli(&f, &["list", "--section", "promised"]);
        assert!(code == 0 && out.contains("A001") && !out.contains("A002"), "{out}");
        assert_eq!(run_cli(&f, &["list", "--section", "later"]).0, exit::ERROR);

        let (code, out, _) = run_cli(&f, &["set", "A002", "--status", "visit", "--next-date", "2026-12-24"]);
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("[visit]") && out.contains("2026-12-24"));
        assert_eq!(run_cli(&f, &["set", "A002", "--next-date", "tomorrow"]).0, exit::ERROR);

        assert_eq!(run_cli(&f, &["note", "A001", "asked", "about", "price"]).0, 0);

        let args = ["log", "A001", "--not-reached", "--outcome", "no answer", "--next-date", "2026-12-02", "--json"];
        let (code, out, _) = run_cli(&f, &args);
        assert_eq!(code, 0, "{out}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["reached"], false);
        assert_eq!((v["outcome"].as_str(), v["direction"].as_str()), (Some("no answer"), Some("outgoing")));
        let (_, out, _) = run_cli(&f, &["show", "A001"]);
        assert!(out.contains("no answer") && out.contains("2026-12-02"), "{out}");
        assert_eq!(run_cli(&f, &["log", "A001", "--next-date", "soon"]).0, exit::ERROR);
        assert_eq!(run_cli(&f, &["log", "ayse"]).0, exit::AMBIGUOUS);
        let (code, out, _) = run_cli(&f, &["log", "A002", "--note", "left a message"]);
        assert_eq!(code, 0, "{out}");
        let (_, out, _) = run_cli(&f, &["show", "A001"]);
        assert!(out.contains("asked about price"), "{out}");
        assert!(out.contains("Follow-up: "), "{out}");
        // An outcome that needs a date is refused without one, before anything is logged.
        let (code, _, err) = run_cli(&f, &["log", "A003", "--outcome", "Sonra ara"]);
        assert_eq!(code, exit::REFUSED);
        assert!(err.contains("--next-date"), "{err}");
        let (code, out, _) =
            run_cli(&f, &["log", "A003", "--channel", "whatsapp", "--note", "sent the plan", "--json"]);
        assert_eq!(code, 0, "{out}");
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["channel"], "whatsapp");
        assert_eq!(run_cli(&f, &["log", "A003", "--channel", "fax"]).0, exit::ERROR);
        let (_, out, _) = run_cli(&f, &["show", "A003"]);
        assert!(out.contains(" out [whatsapp]  sent the plan"), "{out}");

        let (code, out, _) = run_cli(&f, &["add", "0544 444 00 04", "--name", "Mehmet", "--json"]);
        assert_eq!(code, 0);
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["created"], true);

        let (code, out, _) = run_cli(&f, &["whatsapp", "A001", "--text", "Hi there"]);
        assert_eq!(code, 0, "{out}");
        assert_eq!(f.opened.borrow().as_slice(), ["whatsapp://send?phone=905321110001&text=Hi%20there"]);
        assert_eq!(run_cli(&f, &["whatsapp", "0555 000 00 00"]).0, 0);
        assert_eq!(run_cli(&f, &["whatsapp", "nobody"]).0, exit::NOT_FOUND);

        let (_, out, _) = run_cli(&f, &["statuses"]);
        assert!(out.contains("new (2)"));
        let (code, out, _) = run_cli(&f, &["transcript", "A001"]);
        assert_eq!(code, exit::NOT_FOUND, "{out}");
        let (code, out, _) = run_cli(&f, &["skill"]);
        assert_eq!(code, 0);
        assert!(out.contains("\"C:/x/muhatap.exe\""));
    }

    #[test]
    fn fix_corrects_the_latest_call_or_removes_it() {
        let f = fixture();
        assert_eq!(run_cli(&f, &["log", "A003", "--outcome", "wrong", "--next-date", "2026-12-01"]).0, 0);
        let (code, out, err) =
            run_cli(&f, &["fix", "A003", "--outcome", "Sonra ara", "--next-date", "2026-12-04", "--json"]);
        assert_eq!((code, err.as_str()), (0, ""), "{out}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["record"]["outcome"], "Sonra ara");
        let time = v["record"]["time"].as_str().unwrap().to_string();
        let (_, out, _) = run_cli(&f, &["show", "A003"]);
        assert!(out.contains("2026-12-04") && !out.contains("wrong"), "{out}");

        assert_eq!(run_cli(&f, &["fix", "A003", "--time", "1999-01-01 00:00", "--note", "x"]).0, exit::NOT_FOUND);
        assert_eq!(run_cli(&f, &["fix", "A003", "--reached", "--not-reached"]).0, exit::ERROR);
        assert_eq!(run_cli(&f, &["fix", "A003"]).0, exit::ERROR, "nothing to change");
        let (code, out, _) = run_cli(&f, &["fix", "A003", "--time", &time, "--delete"]);
        assert!(code == 0 && out.contains("Removed"), "{out}");
        assert_eq!(run_cli(&f, &["fix", "A003", "--delete"]).0, exit::NOT_FOUND, "no calls left");
    }

    #[test]
    fn log_sets_the_status_and_reports_contact_errors() {
        let f = fixture();
        let (code, out, err) =
            run_cli(&f, &["log", "A003", "--status", "visit", "--next-date", "2026-12-02", "--json"]);
        assert_eq!((code, err.as_str()), (0, ""), "{out}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!((v["outcome"].as_str(), v["contact_error"].is_null()), (Some(""), true));
        let (_, out, _) = run_cli(&f, &["show", "A003"]);
        assert!(out.contains("visit") && out.contains("2026-12-02"), "{out}");

        // A key from the JSON names one contact exactly; a stale one is not found.
        let (code, out, _) = run_cli(&f, &["log", "tel:+905322220002", "--status", "talked"]);
        assert_eq!(code, 0, "{out}");
        assert_eq!(run_cli(&f, &["show", "id:A001"]).0, 0);
        assert_eq!(run_cli(&f, &["show", "id:A999"]).0, exit::NOT_FOUND);
        assert_eq!(run_cli(&f, &["show", "row:7:+905550000000"]).0, exit::NOT_FOUND);

        // The date column is not mapped here: the call is recorded, the exit code stays 0, the problem is reported.
        std::fs::write(&f.paths.config_file, "[contacts]\nid = \"id\"\n").unwrap();
        let (code, out, err) = run_cli(&f, &["log", "A001", "--next-date", "2026-12-02", "--json"]);
        assert_eq!(code, 0, "{out}");
        assert!(err.starts_with("warning: call logged, but the next-step date column is not mapped"), "{err}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert!(v["contact_error"].as_str().unwrap().contains("not mapped"), "{out}");
        let (_, out, _) = run_cli(&f, &["calls", "A001"]);
        assert!(out.contains("2026-12-02"), "{out}");
        // Nothing to warn about without a date.
        assert_eq!(run_cli(&f, &["log", "A001"]).2, "");
    }

    #[test]
    fn call_and_status_need_the_app() {
        let f = fixture();
        assert_eq!(run_cli(&f, &["status"]).0, exit::APP_NOT_RUNNING);
        let (code, _, err) = run_cli(&f, &["call", "A001"]);
        assert_eq!(code, exit::APP_NOT_RUNNING);
        assert!(err.contains("not running"));
        // The contact is resolved before the app is asked.
        assert_eq!(run_cli(&f, &["call", "ayse"]).0, exit::AMBIGUOUS);
        assert_eq!(run_cli(&f, &["call", "nobody"]).0, exit::NOT_FOUND);
    }

    #[test]
    fn data_verbs_need_no_phone_tools_engine_or_models() {
        // A bare MUHATAP_HOME-style layout: only the contacts file exists. No tools, engine, models or logs folder.
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().to_path_buf(), dir.path().to_path_buf());
        std::fs::create_dir_all(&paths.default_data_dir).unwrap();
        std::fs::write(paths.default_data_dir.join("contacts.csv"), "phone,name,status\n+905321110001,Ali Veli,new\n")
            .unwrap();
        let f = Fixture { _dir: dir, paths, opened: Default::default() };
        let (code, out, _) = run_cli(&f, &["list", "--json"]);
        assert_eq!(code, 0);
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap()[0]["name"], "Ali Veli");
        assert_eq!(run_cli(&f, &["note", "ali", "met at the office"]).0, 0);
        assert_eq!(run_cli(&f, &["whatsapp", "ali"]).0, 0);
        assert_eq!(run_cli(&f, &["help"]).0, 0);
        assert_eq!(run_cli(&f, &["skill"]).0, 0);
        for dir in ["tools", "engine", "models", "logs"] {
            assert!(!f.paths.tools_dir.parent().unwrap().join(dir).exists(), "{dir} must not be created by the CLI");
        }
        // The phone verbs say so plainly instead of reaching for anything else.
        assert_eq!(run_cli(&f, &["call", "ali"]).0, exit::APP_NOT_RUNNING);
    }
}
