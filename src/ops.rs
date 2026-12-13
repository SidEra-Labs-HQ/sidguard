//! Building the review for a session, and applying or discarding it.

use crate::config::Config;
use crate::diff::{DbDiff, Review};
use crate::files;
use crate::session::{self, Meta, Session, Status};
use crate::sqlite;
use anyhow::{bail, Context, Result};
use std::path::PathBuf;

pub fn drafts(s: &Session) -> Vec<sqlite::Draft> {
    std::fs::read_to_string(s.dir.join("sqlite.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

pub fn save_drafts(s: &Session, d: &[sqlite::Draft]) -> Result<()> {
    session::write_atomic(
        &s.dir.join("sqlite.json"),
        serde_json::to_string_pretty(d)?.as_bytes(),
    )
}

/// Database files are reviewed as databases, not as files.
pub fn skip_paths(root: &std::path::Path, cfg: &Config) -> Vec<PathBuf> {
    let mut v = vec![];
    for d in &cfg.databases {
        if let Some(p) = &d.path {
            let p = root.join(p);
            for suffix in ["", "-wal", "-shm", "-journal"] {
                v.push(PathBuf::from(format!("{}{suffix}", p.display())));
            }
        }
    }
    v
}

/// Gather everything the session changed. `pg` holds reviews from live Postgres drafts.
pub fn build(s: &Session, meta: &Meta, cfg: &Config, pg: Vec<DbDiff>) -> Result<Review> {
    let mut r = Review {
        id: meta.id.clone(),
        command: meta.command.clone(),
        status: meta.status.word().into(),
        started: meta.started.clone(),
        ended: meta.ended.clone(),
        exit_code: meta.exit_code,
        notes: meta.notes.clone(),
        ..Default::default()
    };
    let manifest = s.dir.join("files.json");
    if cfg.files.watch && manifest.exists() {
        let before = files::load_manifest(&manifest)?;
        r.files = files::diff(&s.root, &cfg.files, &before, &skip_paths(&s.root, cfg))?;
    }
    for d in drafts(s) {
        r.databases
            .push(sqlite::review(&d).with_context(|| format!("reviewing database `{}`", d.name))?);
    }
    r.databases.extend(pg);
    if let (Some(a), Some(b)) = (&meta.git_head_before, &meta.git_head_after) {
        if a != b {
            r.commits = session::git_commits(&s.root, a, b);
        }
    }
    let events = s.events();
    r.tool_calls = events.iter().filter(|e| e.kind == "tool").count();
    r.refused = events
        .iter()
        .filter(|e| e.kind == "deny")
        .map(|e| e.summary.clone())
        .collect();
    r.held = crate::gateway::load_held(s);
    for h in r.held.iter_mut() {
        h.headers.clear();
        h.body_b64.clear();
    }
    r.spend = crate::gateway::load_spend(s);
    r.hosts = crate::gateway::load_hosts(s)
        .into_iter()
        .map(|(h, st)| (h, st.connections, st.refused))
        .collect();
    Ok(r)
}

pub fn save_review(s: &Session, r: &Review) -> Result<()> {
    session::write_atomic(
        &s.dir.join("review.json"),
        serde_json::to_string_pretty(r)?.as_bytes(),
    )
}

pub fn load_review(s: &Session) -> Result<Review> {
    let t = std::fs::read_to_string(s.dir.join("review.json"))
        .context("this session has no review yet (is it still running?)")?;
    Ok(serde_json::from_str(&t)?)
}

fn check_pending(meta: &Meta) -> Result<()> {
    match meta.status {
        Status::Pending => Ok(()),
        Status::Running => bail!("session {} is still running", meta.id),
        other => bail!("session {} was already {}", meta.id, other.word()),
    }
}

/// Keep the session's changes: copy SQLite drafts over the real files. (Postgres drafts are
/// committed by `run` itself, and files are already in place.)
pub fn apply(s: &Session, meta: &mut Meta, force: bool) -> Result<Vec<String>> {
    check_pending(meta)?;
    let mut done = vec![];
    let ds = drafts(s);
    // Check every draft first, so a refusal doesn't leave half the session applied.
    if !force {
        for d in &ds {
            if d.draft.is_some() && d.original.exists() {
                let moved = sqlite::diff(&d.base, &d.original)?;
                if !moved.is_empty() {
                    bail!(
                        "{} changed outside the session since it started ({}). Nothing was applied. Use --force to overwrite those changes.",
                        d.original.display(),
                        moved.short()
                    );
                }
            }
        }
    }
    for d in &ds {
        sqlite::apply(d, true)?;
        done.push(format!(
            "{}: {}",
            d.name,
            if d.draft.is_some() {
                "draft copied to the real database"
            } else {
                "kept (written in place)"
            }
        ));
    }
    // Outside calls go last: they can't be taken back.
    for line in crate::gateway::send_held(s)? {
        done.push(format!("held call {line}"));
    }
    meta.status = Status::Applied;
    s.save_meta(meta)?;
    s.record("note", "session applied", serde_json::Value::Null);
    Ok(done)
}

/// Throw the session's changes away: restore files, drop SQLite drafts (or restore in-place files).
pub fn discard(s: &Session, meta: &mut Meta, review: &Review) -> Result<Vec<String>> {
    check_pending(meta)?;
    let mut problems = files::restore(&s.root, &review.files);
    for d in drafts(s) {
        if let Err(e) = sqlite::discard(&d) {
            problems.push(format!("{}: {e:#}", d.name));
        }
    }
    match crate::gateway::drop_held(s) {
        Ok(0) => {}
        Ok(n) => s.record(
            "note",
            format!("{n} held call{} dropped", if n == 1 { "" } else { "s" }),
            serde_json::Value::Null,
        ),
        Err(e) => problems.push(format!("held calls: {e:#}")),
    }
    meta.status = Status::Discarded;
    s.save_meta(meta)?;
    s.record("note", "session discarded", serde_json::Value::Null);
    Ok(problems)
}
