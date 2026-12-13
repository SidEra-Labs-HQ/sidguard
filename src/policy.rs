//! Rules: what an agent may do, checked on SQL, shell commands, file edits, tool names, outside
//! calls and network hosts. The first rule that matches decides. "ask" questions wait for an
//! answer from the dashboard or `sidguard allow` / `sidguard deny`, through files in the session.

use crate::session::Session;
use anyhow::{bail, Context, Result};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum On {
    Sql,
    Command,
    File,
    Tool,
    Http,
    Host,
}

impl On {
    pub fn word(self) -> &'static str {
        match self {
            On::Sql => "sql",
            On::Command => "command",
            On::File => "file",
            On::Tool => "tool",
            On::Http => "http",
            On::Host => "host",
        }
    }
    pub fn parse(s: &str) -> Option<On> {
        Some(match s {
            "sql" => On::Sql,
            "command" => On::Command,
            "file" => On::File,
            "tool" => On::Tool,
            "http" => On::Http,
            "host" => On::Host,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Allow,
    Deny,
    Ask,
    Hold,
}

impl Action {
    pub fn word(self) -> &'static str {
        match self {
            Action::Allow => "allow",
            Action::Deny => "deny",
            Action::Ask => "ask",
            Action::Hold => "hold",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub on: On,
    /// Pattern where `*` matches anything and `?` one character. Case doesn't matter.
    #[serde(rename = "match")]
    pub pattern: Option<String>,
    pub regex: Option<String>,
    #[serde(rename = "do")]
    pub action: Action,
    pub why: Option<String>,
    /// Where the rule came from (filled in when loading).
    #[serde(skip_deserializing, default)]
    pub source: String,
}

impl Rule {
    pub fn check(&self) -> Result<()> {
        match (&self.pattern, &self.regex) {
            (None, None) => bail!("a rule on `{}` needs `match` or `regex`", self.on.word()),
            (Some(_), Some(_)) => bail!("a rule can't have both `match` and `regex`"),
            _ => {}
        }
        if self.action == Action::Hold && self.on != On::Http {
            bail!(
                "`do = \"hold\"` only works on outside calls (`on = \"http\"`), not `{}`",
                self.on.word()
            );
        }
        self.compile().map(|_| ())
    }

    fn compile(&self) -> Result<Regex> {
        let src = match (&self.pattern, &self.regex) {
            (Some(g), _) => glob_to_regex(g),
            (_, Some(r)) => r.clone(),
            _ => unreachable!("checked"),
        };
        RegexBuilder::new(&src)
            .case_insensitive(true)
            .build()
            .with_context(|| format!("bad pattern in rule on `{}`", self.on.word()))
    }

    pub fn describe(&self) -> String {
        let pat = self
            .pattern
            .clone()
            .or_else(|| self.regex.as_ref().map(|r| format!("regex {r}")))
            .unwrap_or_default();
        format!("{} {} \"{}\"", self.action.word(), self.on.word(), pat)
    }
}

fn glob_to_regex(g: &str) -> String {
    let mut r = String::from("^");
    for c in g.trim().chars() {
        match c {
            '*' => r.push_str(".*"),
            '?' => r.push('.'),
            c if c.is_whitespace() => r.push_str(r"\s+"),
            c => r.push_str(&regex::escape(&c.to_string())),
        }
    }
    r.push('$');
    r.replace(r"\s+\s+", r"\s+")
}

/// What a rule said about something.
#[derive(Debug, Clone)]
pub struct Verdict {
    pub action: Action,
    pub why: String,
}

#[derive(Debug, Clone)]
pub struct Policy {
    rules: Vec<(Rule, Regex)>,
    pub ask_timeout: Duration,
}

/// The rules file shared by every project: `$SIDGUARD_RULES`, else `~/.sidguard/rules.toml`.
pub fn shared_rules_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("SIDGUARD_RULES") {
        return Some(PathBuf::from(p));
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(Path::new(&home).join(".sidguard").join("rules.toml"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RulesFile {
    #[serde(default, rename = "rule")]
    rules: Vec<Rule>,
}

impl Policy {
    /// Project rules first, then the shared ones.
    pub fn load(root: &Path, project: &[Rule], ask_timeout_secs: u64) -> Result<Policy> {
        let mut all: Vec<Rule> = project
            .iter()
            .cloned()
            .map(|mut r| {
                r.source = crate::config::FILE_NAME.into();
                r
            })
            .collect();
        if let Some(p) = shared_rules_path() {
            if p.is_file() {
                let text = std::fs::read_to_string(&p)?;
                let f: RulesFile =
                    toml::from_str(&text).with_context(|| format!("in {}", p.display()))?;
                for mut r in f.rules {
                    r.check().with_context(|| format!("in {}", p.display()))?;
                    r.source = p.display().to_string();
                    all.push(r);
                }
            }
        }
        let _ = root;
        Ok(Policy {
            rules: all
                .into_iter()
                .map(|r| {
                    let re = r.compile()?;
                    Ok((r, re))
                })
                .collect::<Result<_>>()?,
            ask_timeout: Duration::from_secs(ask_timeout_secs.max(1)),
        })
    }

    pub fn rules(&self) -> impl Iterator<Item = &Rule> {
        self.rules.iter().map(|(r, _)| r)
    }

    /// The first rule that matches `text` (or, for commands, any part of a chained command).
    pub fn check(&self, on: On, text: &str) -> Option<Verdict> {
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let pieces = pieces(on, &text);
        for (r, re) in &self.rules {
            if r.on == on && pieces.iter().any(|p| re.is_match(p)) {
                return Some(Verdict {
                    action: r.action,
                    why: r
                        .why
                        .clone()
                        .unwrap_or_else(|| format!("rule: {}", r.describe())),
                });
            }
        }
        None
    }
}

/// Commands are also checked piece by piece, so `cd x && git push --force` matches
/// `git push --force*`.
fn pieces(on: On, text: &str) -> Vec<String> {
    let mut v = vec![text.to_string()];
    if on == On::Command {
        let re = Regex::new(r"&&|\|\||;|\||\n").expect("valid");
        for p in re.split(text) {
            let p = p.trim();
            if !p.is_empty() && p != text {
                v.push(p.to_string());
            }
        }
    }
    v
}

/// One question waiting for a human.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Question {
    pub n: u32,
    pub at: String,
    pub on: On,
    pub text: String,
    pub why: String,
    /// Unix seconds after which the question counts as "no".
    pub deadline: u64,
    #[serde(default)]
    pub answer: Option<String>,
}

static NEXT_QUESTION: AtomicU32 = AtomicU32::new(1);

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn qdir(s: &Session) -> PathBuf {
    s.dir.join("questions")
}

/// Ask a human and wait. Returns true if they allowed it before the deadline.
pub fn ask(s: &Session, on: On, text: &str, why: &str, timeout: Duration) -> bool {
    let dir = qdir(s);
    if std::fs::create_dir_all(&dir).is_err() {
        return false;
    }
    let n = NEXT_QUESTION.fetch_add(1, Ordering::SeqCst);
    let mut q = Question {
        n,
        at: crate::session::now(),
        on,
        text: text.chars().take(2000).collect(),
        why: why.to_string(),
        deadline: unix_now() + timeout.as_secs(),
        answer: None,
    };
    let file = dir.join(format!("{n}.json"));
    if crate::session::write_atomic(
        &file,
        serde_json::to_string(&q).unwrap_or_default().as_bytes(),
    )
    .is_err()
    {
        return false;
    }
    s.record(
        "ask",
        format!("question {n}: {} {}", on.word(), short(text)),
        serde_json::json!({ "n": n, "why": why }),
    );
    let answer_file = dir.join(format!("{n}.answer"));
    let end = Instant::now() + timeout;
    let answer = loop {
        if let Ok(a) = std::fs::read_to_string(&answer_file) {
            break a.trim().to_string();
        }
        if Instant::now() > end {
            break "timeout".to_string();
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let ok = answer == "allow";
    q.answer = Some(answer.clone());
    let _ = crate::session::write_atomic(
        &file,
        serde_json::to_string(&q).unwrap_or_default().as_bytes(),
    );
    let said = match answer.as_str() {
        "allow" => "allowed",
        "timeout" => "nobody answered in time, so it was refused",
        _ => "refused",
    };
    s.record(
        if ok { "note" } else { "deny" },
        format!("question {n}: {said}"),
        serde_json::json!({ "n": n }),
    );
    ok
}

/// Questions of a session, oldest first.
pub fn questions(s: &Session) -> Vec<Question> {
    let mut v: Vec<Question> = std::fs::read_dir(qdir(s))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .filter_map(|t| serde_json::from_str(&t).ok())
        .collect();
    v.sort_by_key(|q| q.n);
    v
}

/// Questions still waiting for an answer.
pub fn open_questions(s: &Session) -> Vec<Question> {
    let now = unix_now();
    questions(s)
        .into_iter()
        .filter(|q| q.answer.is_none() && q.deadline >= now)
        .filter(|q| !qdir(s).join(format!("{}.answer", q.n)).exists())
        .collect()
}

pub fn answer(s: &Session, n: u32, allow: bool) -> Result<()> {
    let q = questions(s)
        .into_iter()
        .find(|q| q.n == n)
        .with_context(|| format!("there's no question {n} in session"))?;
    if q.answer.is_some() {
        bail!("question {n} was already answered");
    }
    std::fs::write(
        qdir(s).join(format!("{n}.answer")),
        if allow { "allow" } else { "deny" },
    )?;
    Ok(())
}

pub fn short(t: &str) -> String {
    let t: String = t.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.chars().count() > 120 {
        format!("{}…", t.chars().take(119).collect::<String>())
    } else {
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(on: On, pat: &str, action: Action) -> Rule {
        Rule {
            on,
            pattern: Some(pat.into()),
            regex: None,
            action,
            why: None,
            source: String::new(),
        }
    }

    #[test]
    fn first_match_wins_and_commands_split() {
        let p = Policy {
            rules: [
                rule(On::Http, "POST api.stripe.com/v1/customers*", Action::Allow),
                rule(On::Http, "POST api.stripe.com/*", Action::Hold),
                rule(On::Command, "git push*--force*", Action::Deny),
                rule(On::Sql, "drop table *", Action::Ask),
                rule(On::Host, "*.prod.example.com", Action::Deny),
            ]
            .into_iter()
            .map(|r| {
                let re = r.compile().unwrap();
                (r, re)
            })
            .collect(),
            ask_timeout: Duration::from_secs(1),
        };
        let a = |on, t| p.check(on, t).map(|v| v.action);
        assert_eq!(
            a(On::Http, "POST api.stripe.com/v1/customers"),
            Some(Action::Allow)
        );
        assert_eq!(
            a(On::Http, "POST api.stripe.com/v1/charges"),
            Some(Action::Hold)
        );
        assert_eq!(a(On::Http, "GET api.stripe.com/v1/charges"), None);
        assert_eq!(
            a(On::Command, "cd app && git push origin main --force"),
            Some(Action::Deny)
        );
        assert_eq!(a(On::Command, "git push origin main"), None);
        assert_eq!(a(On::Sql, "DROP   TABLE\n users"), Some(Action::Ask));
        assert_eq!(a(On::Host, "db.prod.example.com"), Some(Action::Deny));
        assert_eq!(a(On::Host, "prod.example.com.evil.io"), None);
    }

    #[test]
    fn hold_only_for_http() {
        assert!(rule(On::Sql, "x", Action::Hold).check().is_err());
        assert!(rule(On::Http, "x", Action::Hold).check().is_ok());
    }
}
