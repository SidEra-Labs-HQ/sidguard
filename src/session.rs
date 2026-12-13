//! Sessions live in `.sidguard/sessions/<id>/` inside the workspace:
//! `meta.json` (what ran and its status), `events.jsonl` (the timeline),
//! `files.json` (the file snapshot) and `db/` (database drafts).

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const DIR: &str = ".sidguard";
/// Set for the agent's process so hooks can find the session.
pub const ENV_SESSION: &str = "SIDGUARD_SESSION";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Running,
    Pending,
    Applied,
    Discarded,
}

impl Status {
    pub fn word(self) -> &'static str {
        match self {
            Status::Running => "running",
            Status::Pending => "pending review",
            Status::Applied => "applied",
            Status::Discarded => "discarded",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Meta {
    pub id: String,
    pub command: Vec<String>,
    pub started: String,
    pub ended: Option<String>,
    pub exit_code: Option<i32>,
    pub status: Status,
    /// Git HEAD when the session started, if the workspace is a git repository.
    pub git_head_before: Option<String>,
    pub git_head_after: Option<String>,
    /// Postgres drafts are held by the `run` process; once it exits they are decided.
    #[serde(default)]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub at: String,
    /// "start", "exit", "tool", "sql", "file", "note"
    pub kind: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub data: serde_json::Value,
}

pub fn now() -> String {
    chrono::Local::now()
        .format("%Y-%m-%dT%H:%M:%S%.3f%:z")
        .to_string()
}

/// The workspace root: the nearest folder (from `start` upwards) that holds `.sidguard` or
/// `sidguard.toml`, else `start` itself.
pub fn find_root(start: &Path) -> PathBuf {
    let mut cur = Some(start);
    while let Some(d) = cur {
        if d.join(DIR).is_dir() || d.join(crate::config::FILE_NAME).is_file() {
            return d.to_path_buf();
        }
        cur = d.parent();
    }
    start.to_path_buf()
}

pub fn store_dir(root: &Path) -> PathBuf {
    root.join(DIR)
}

pub fn ensure_store(root: &Path) -> Result<PathBuf> {
    let d = store_dir(root);
    fs::create_dir_all(d.join("sessions")).with_context(|| format!("creating {}", d.display()))?;
    let gi = d.join(".gitignore");
    if !gi.exists() {
        // Keeps the whole folder out of git without touching the project's own .gitignore.
        fs::write(&gi, "*\n")?;
    }
    Ok(d)
}

#[derive(Clone)]
pub struct Session {
    pub dir: PathBuf,
    pub root: PathBuf,
    log: Arc<Mutex<()>>,
}

impl Session {
    pub fn create(root: &Path, command: &[String]) -> Result<(Session, Meta)> {
        let store = ensure_store(root)?;
        let mut rnd = [0u8; 2];
        getrandom::getrandom(&mut rnd).ok();
        let id = format!(
            "{}-{}",
            chrono::Local::now().format("%Y%m%d-%H%M%S%3f"),
            hex::encode(rnd)
        );
        let dir = store.join("sessions").join(&id);
        fs::create_dir_all(&dir)?;
        let meta = Meta {
            id,
            command: command.to_vec(),
            started: now(),
            ended: None,
            exit_code: None,
            status: Status::Running,
            git_head_before: git_head(root),
            git_head_after: None,
            notes: vec![],
        };
        let s = Session {
            dir,
            root: root.to_path_buf(),
            log: Arc::new(Mutex::new(())),
        };
        s.save_meta(&meta)?;
        Ok((s, meta))
    }

    pub fn open(root: &Path, id: Option<&str>) -> Result<(Session, Meta)> {
        let sessions = store_dir(root).join("sessions");
        let id = match id {
            Some(i) => resolve_id(&sessions, i)?,
            None => match list(root)?
                .into_iter()
                .find(|m| m.status == Status::Pending)
            {
                Some(m) => m.id,
                None => match list(root)?.into_iter().next() {
                    Some(m) => m.id,
                    None => bail!(
                        "no sessions yet in {}. Start one with `sidguard run -- <agent>`.",
                        root.display()
                    ),
                },
            },
        };
        let dir = sessions.join(&id);
        let s = Session {
            dir,
            root: root.to_path_buf(),
            log: Arc::new(Mutex::new(())),
        };
        let meta = s.load_meta()?;
        Ok((s, meta))
    }

    /// Open the session an agent's hook belongs to, from the session directory in the environment.
    pub fn from_env() -> Option<Session> {
        let dir = PathBuf::from(std::env::var_os(ENV_SESSION)?);
        if !dir.join("meta.json").is_file() {
            return None;
        }
        let root = dir.parent()?.parent()?.parent()?.to_path_buf();
        Some(Session {
            dir,
            root,
            log: Arc::new(Mutex::new(())),
        })
    }

    pub fn load_meta(&self) -> Result<Meta> {
        let p = self.dir.join("meta.json");
        let text = fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
        Ok(serde_json::from_str(&text)?)
    }

    pub fn save_meta(&self, m: &Meta) -> Result<()> {
        write_atomic(
            &self.dir.join("meta.json"),
            serde_json::to_string_pretty(m)?.as_bytes(),
        )
    }

    pub fn record(&self, kind: &str, summary: impl Into<String>, data: serde_json::Value) {
        let ev = Event {
            at: now(),
            kind: kind.into(),
            summary: summary.into(),
            data,
        };
        let line = match serde_json::to_string(&ev) {
            Ok(l) => l,
            Err(_) => return,
        };
        let _g = self.log.lock();
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("events.jsonl"))
        {
            let _ = writeln!(f, "{line}");
        }
    }

    pub fn events(&self) -> Vec<Event> {
        let text = fs::read_to_string(self.dir.join("events.jsonl")).unwrap_or_default();
        text.lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    pub fn db_dir(&self, name: &str) -> PathBuf {
        self.dir.join("db").join(name)
    }
}

fn resolve_id(sessions: &Path, prefix: &str) -> Result<String> {
    if sessions.join(prefix).join("meta.json").is_file() {
        return Ok(prefix.to_string());
    }
    let mut hits: Vec<String> = fs::read_dir(sessions)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with(prefix) || n.ends_with(prefix))
                .collect()
        })
        .unwrap_or_default();
    match hits.len() {
        1 => Ok(hits.remove(0)),
        0 => bail!("no session matches `{prefix}`. See `sidguard sessions`."),
        _ => bail!(
            "`{prefix}` matches {} sessions; give more of the id.",
            hits.len()
        ),
    }
}

/// All sessions, newest first.
pub fn list(root: &Path) -> Result<Vec<Meta>> {
    let sessions = store_dir(root).join("sessions");
    let mut out = vec![];
    if let Ok(rd) = fs::read_dir(&sessions) {
        for e in rd.flatten() {
            if let Ok(t) = fs::read_to_string(e.path().join("meta.json")) {
                if let Ok(m) = serde_json::from_str::<Meta>(&t) {
                    out.push(m);
                }
            }
        }
    }
    out.sort_by(|a, b| b.id.cmp(&a.id));
    Ok(out)
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path).or_else(|_| {
        // Windows refuses to rename over a file another process has open; fall back to a plain write.
        fs::write(path, bytes)?;
        let _ = fs::remove_file(&tmp);
        Ok::<_, std::io::Error>(())
    })?;
    Ok(())
}

pub fn git_head(root: &Path) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(root)
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Commits made between two heads, oldest first, as "abc1234 subject".
pub fn git_commits(root: &Path, from: &str, to: &str) -> Vec<String> {
    let out = std::process::Command::new("git")
        .args([
            "log",
            "--reverse",
            "--format=%h %s",
            &format!("{from}..{to}"),
        ])
        .current_dir(root)
        .stderr(std::process::Stdio::null())
        .output();
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(String::from)
            .collect(),
        _ => vec![],
    }
}
