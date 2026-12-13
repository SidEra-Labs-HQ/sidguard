//! `sidguard.toml`: which databases to hold in a draft, and which files to watch.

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
"#;
