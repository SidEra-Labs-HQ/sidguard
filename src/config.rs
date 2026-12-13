//! `sidguard.toml`: which databases to hold in a draft, which files to watch, which outside
//! services to route through SidGuard, rules, and the spending limit.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

pub const FILE_NAME: &str = "sidguard.toml";

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default, rename = "database")]
    pub databases: Vec<Database>,
    #[serde(default)]
    pub files: Files,
    #[serde(default, rename = "service")]
    pub services: Vec<Service>,
    #[serde(default, rename = "rule")]
    pub rules: Vec<crate::policy::Rule>,
    #[serde(default)]
    pub budget: Budget,
    #[serde(default)]
    pub network: Network,
    #[serde(default)]
    pub dashboard: Dashboard,
}

/// An outside HTTP service (payments, email, an AI provider...) the agent reaches through a
/// local SidGuard proxy, so its calls are recorded and can be held, refused or counted.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    pub name: String,
    /// The real base URL, e.g. https://api.stripe.com
    pub url: String,
    /// Environment variable the agent reads for the base URL, e.g. STRIPE_API_BASE.
    pub env: String,
    /// How to write the value of `env`. `{url}` is the proxy's address, e.g. "{url}/v1".
    pub env_value: Option<String>,
    /// Count tokens and spending for an AI provider: "anthropic" or "openai".
    pub ai: Option<Ai>,
    /// Which calls wait for the session to be applied when no rule decides: "none" (default),
    /// "writes" (POST, PUT, PATCH, DELETE) or "all".
    #[serde(default)]
    pub hold: Hold,
    /// What the agent gets back for a held call.
    #[serde(default = "default_held_status")]
    pub held_status: u16,
    pub held_body: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Ai {
    Anthropic,
    Openai,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Hold {
    #[default]
    None,
    Writes,
    All,
}

fn default_held_status() -> u16 {
    202
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    /// US dollars per million tokens.
    pub input: f64,
    pub output: f64,
    pub cache_write: Option<f64>,
    pub cache_read: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    /// Stop AI calls once the session has spent this many US dollars.
    pub max_usd: Option<f64>,
    /// Note on the timeline when this share of the limit is used.
    #[serde(default = "default_warn")]
    pub warn_at: f64,
    /// Prices for models SidGuard doesn't know, keyed by model name (or its start).
    #[serde(default)]
    pub prices: std::collections::BTreeMap<String, Price>,
}

impl Default for Budget {
    fn default() -> Self {
        Budget {
            max_usd: None,
            warn_at: default_warn(),
            prices: Default::default(),
        }
    }
}

fn default_warn() -> f64 {
    0.8
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Network {
    /// Set HTTP_PROXY / HTTPS_PROXY for the agent, so every host it contacts is recorded and
    /// `host` rules apply. Only programs that honour those variables are covered.
    #[serde(default)]
    pub proxy: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dashboard {
    /// Serve the live dashboard while an agent runs.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Open it in the browser when the session starts.
    #[serde(default)]
    pub open: bool,
    /// How long a question waits for an answer before it counts as "no".
    #[serde(default = "default_ask_timeout")]
    pub ask_timeout_secs: u64,
}

impl Default for Dashboard {
    fn default() -> Self {
        Dashboard {
            enabled: true,
            open: false,
            ask_timeout_secs: default_ask_timeout(),
        }
    }
}

fn default_ask_timeout() -> u64 {
    300
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Database {
    /// Short name shown in the review, e.g. "app".
    pub name: String,
    pub kind: Kind,
    /// SQLite: path to the database file, relative to the workspace.
    pub path: Option<PathBuf>,
    /// Postgres: connection URL of the real database.
    pub url: Option<String>,
    /// Environment variable the agent reads to find the database, e.g. DATABASE_URL.
    /// SQLite without `env` is guarded in place: the file is snapshotted and restored on discard.
    pub env: Option<String>,
    /// How to write the value of `env`. `{path}` is the draft file, `{url}` the proxy URL.
    pub env_value: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Sqlite,
    Postgres,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Files {
    /// Watch workspace files (respecting .gitignore). On by default.
    #[serde(default = "yes")]
    pub watch: bool,
    /// Files at the workspace root that are watched even when .gitignore skips them.
    #[serde(default = "default_always")]
    pub always: Vec<String>,
    /// Skip files larger than this many megabytes.
    #[serde(default = "default_max_mb")]
    pub max_file_mb: u64,
}

impl Default for Files {
    fn default() -> Self {
        Files {
            watch: true,
            always: default_always(),
            max_file_mb: default_max_mb(),
        }
    }
}

fn yes() -> bool {
    true
}
fn default_always() -> Vec<String> {
    vec![
        ".env".into(),
        ".env.local".into(),
        ".env.development".into(),
        ".env.production".into(),
    ]
}
fn default_max_mb() -> u64 {
    20
}

impl Config {
    pub fn load(root: &Path) -> Result<Config> {
        let p = root.join(FILE_NAME);
        if !p.exists() {
            return Ok(Config::default());
        }
        let text =
            std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
        let cfg: Config = toml::from_str(&text).with_context(|| format!("in {}", p.display()))?;
        cfg.check()?;
        Ok(cfg)
    }

    fn check(&self) -> Result<()> {
        let mut names = std::collections::HashSet::new();
        for s in &self.services {
            if !names.insert(s.name.as_str()) {
                bail!("service name `{}` is used twice in {FILE_NAME}", s.name);
            }
            let u = url::Url::parse(&s.url)
                .with_context(|| format!("service `{}`: `url` is not a valid URL", s.name))?;
            if !matches!(u.scheme(), "http" | "https") || u.host_str().is_none() {
                bail!("service `{}`: `url` must be an http(s) address", s.name);
            }
        }
        for r in &self.rules {
            r.check()?;
        }
        if let Some(m) = self.budget.max_usd {
            if m <= 0.0 {
                bail!("budget.max_usd must be more than 0");
            }
        }
        let mut seen = std::collections::HashSet::new();
        for d in &self.databases {
            if !seen.insert(d.name.as_str()) {
                bail!("database name `{}` is used twice in {FILE_NAME}", d.name);
            }
            if d.name.is_empty()
                || !d
                    .name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                bail!(
                    "database name `{}` may only use letters, digits, - and _",
                    d.name
                );
            }
            match d.kind {
                Kind::Sqlite if d.path.is_none() => bail!("database `{}`: SQLite needs `path`", d.name),
                Kind::Postgres if d.url.is_none() => bail!("database `{}`: Postgres needs `url`", d.name),
                Kind::Postgres if d.env.is_none() => bail!(
                    "database `{}`: Postgres needs `env`, the variable your agent reads to connect (e.g. DATABASE_URL)",
                    d.name
                ),
                _ => {}
            }
        }
        Ok(())
    }
}

pub const TEMPLATE: &str = r#"# SidGuard settings for this workspace. Docs: https://github.com/SidEra-Labs-HQ/sidguard

# Each database listed here is held in a draft while an agent runs.
# Nothing reaches the real database until you apply the session.

# [[database]]
# name = "app"
# kind = "sqlite"
# path = "data/app.db"
# # With `env`, the agent gets a private draft copy through this variable.
# # Without it, the file is guarded in place: copied at the start and put back if you discard.
# env = "DATABASE_PATH"
# # env_value = "sqlite:///{path}"   # if your app wants a URL rather than a bare path

# [[database]]
# name = "main"
# kind = "postgres"
# url = "postgres://postgres:postgres@localhost:5432/app"   # the real (development) database
# env = "DATABASE_URL"   # SidGuard points this at its local proxy while the agent runs

[files]
watch = true                     # record file changes and restore them on discard
always = [".env", ".env.local"]  # watched even if .gitignore skips them
max_file_mb = 20

# Outside services the agent calls. SidGuard points `env` at a local proxy, records every call,
# and holds the ones you choose until you apply the session. Held calls are sent on apply.
# [[service]]
# name = "stripe"
# url = "https://api.stripe.com"
# env = "STRIPE_API_BASE"
# hold = "writes"        # POST/PUT/PATCH/DELETE wait for apply ("none", "writes" or "all")

# AI providers: calls through these count towards the spending limit below.
# [[service]]
# name = "anthropic"
# url = "https://api.anthropic.com"
# env = "ANTHROPIC_BASE_URL"
# ai = "anthropic"

# [[service]]
# name = "openai"
# url = "https://api.openai.com"
# env = "OPENAI_BASE_URL"
# env_value = "{url}/v1"
# ai = "openai"

[budget]
# max_usd = 5.00         # AI calls are refused once the session has spent this much

[network]
proxy = false            # set HTTP(S)_PROXY so every host the agent contacts is recorded

[dashboard]
enabled = true           # live dashboard while the agent runs; answers "ask" rules
open = false             # open it in the browser when the session starts
ask_timeout_secs = 300   # unanswered questions count as "no"

# Rules. The first rule that matches decides: allow, deny, ask, or hold (outside calls only).
# `on` is what the rule looks at: sql, command, file, tool, http or host.
# `match` is a pattern where * matches anything (case doesn't matter); `regex` also works.
# Rules in ~/.sidguard/rules.toml (or the file in SIDGUARD_RULES) apply to every project.

[[rule]]
on = "sql"
match = "drop database *"
do = "deny"
why = "Dropping a whole database needs a human."

[[rule]]
on = "command"
match = "git push*--force*"
do = "ask"

# [[rule]]
# on = "host"
# match = "*.prod.example.com"
# do = "deny"
# why = "Agents never talk to production."
"#;
