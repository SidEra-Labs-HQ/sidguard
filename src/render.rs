//! Plain-text reports, also used to fill the review screen's panes.

use crate::diff::{DbDiff, Review};
use crate::files;
use std::fmt::Write;
use std::path::Path;

/// Rows shown per kind of change per table.
const SHOW_ROWS: u64 = 4;

pub fn report(root: &Path, r: &Review) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "Session {} ({})", r.id, r.status);
    let _ = writeln!(o, "  command: {}", r.command.join(" "));
    if let Some(c) = r.exit_code {
        let _ = writeln!(o, "  exit code: {c}");
    }
    for h in r.headline() {
        let _ = writeln!(o, "  {h}");
    }
    if !r.files.is_empty() {
        let _ = writeln!(o, "\n{}", files_pane(root, r, false));
    }
    for db in &r.databases {
        let _ = writeln!(o, "\n{}", db_pane(db));
    }
    if !r.commits.is_empty() {
        let _ = writeln!(
            o,
            "\nCommits made during the session (discard does not undo these):"
        );
        for c in &r.commits {
            let _ = writeln!(o, "  {c}");
        }
    }
    for n in &r.notes {
        let _ = writeln!(o, "\nnote: {n}");
    }
    o
}

pub fn overview(r: &Review) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "Command    {}", r.command.join(" "));
    let _ = writeln!(
        o,
        "Started    {}",
        r.started.get(..19).unwrap_or(&r.started).replace('T', " ")
    );
    if let Some(e) = &r.ended {
        let _ = writeln!(
            o,
            "Ended      {}",
            e.get(..19).unwrap_or(e).replace('T', " ")
        );
    }
    if let Some(c) = r.exit_code {
        let _ = writeln!(o, "Exit code  {c}");
    }
    if r.tool_calls > 0 {
        let _ = writeln!(o, "Tool calls {}", r.tool_calls);
    }
    let _ = writeln!(o, "\nThis session would change:\n");
    for h in r.headline() {
        let _ = writeln!(o, "  • {h}");
    }
    if !r.commits.is_empty() {
        let _ = writeln!(o, "\nCommits (discard does not undo these):");
        for c in &r.commits {
            let _ = writeln!(o, "  {c}");
        }
    }
    for n in &r.notes {
        let _ = writeln!(o, "\nnote: {n}");
    }
    let _ = writeln!(
        o,
        "\nApply keeps everything. Discard puts files back and drops the database drafts."
    );
    o
}

pub fn files_pane(root: &Path, r: &Review, with_diffs: bool) -> String {
    let mut o = String::new();
    let _ = writeln!(
        o,
        "Files ({} changed, recorded live; discard restores them)",
        r.files.len()
    );
    for c in &r.files {
        let mark = match c.kind.as_str() {
            "added" => "+",
            "deleted" => "-",
            _ => "~",
        };
        let _ = writeln!(o, "  {mark} {}", c.path);
    }
    if with_diffs {
        for c in &r.files {
            let _ = writeln!(o, "\n{}", files::text_diff(root, c));
        }
    }
    o
}

pub fn db_pane(db: &DbDiff) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "Database `{}` ({}): {}", db.name, db.kind, db.short());
    if let Some(n) = &db.note {
        let _ = writeln!(o, "  {n}");
    }
    if !db.schema.is_empty() {
        let _ = writeln!(o, "\n  Schema:");
        for s in &db.schema {
            let _ = writeln!(o, "    {s}");
        }
    }
    if !db.tables.is_empty() {
        let _ = writeln!(o, "\n  Rows:");
        for t in &db.tables {
            let _ = writeln!(
                o,
                "    {:<24} {:>6} added {:>6} changed {:>6} deleted",
                t.table, t.inserted, t.updated, t.deleted
            );
        }
    }
    for t in &db.tables {
        if t.samples.is_empty() {
            continue;
        }
        let _ = writeln!(o, "\n  {}:", t.table);
        let mut shown = std::collections::HashMap::new();
        for s in &t.samples {
            let n = shown.entry(s.kind.clone()).or_insert(0u64);
            *n += 1;
            let total = match s.kind.as_str() {
                "inserted" => t.inserted,
                "deleted" => t.deleted,
                _ => t.updated,
            };
            if *n > SHOW_ROWS {
                if *n == SHOW_ROWS + 1 {
                    let _ = writeln!(o, "    … and {} more {}", total - SHOW_ROWS, s.kind);
                }
                continue;
            }
            let cells: Vec<String> = s
                .cells
                .iter()
                .map(|(c, b, a)| match (b, a) {
                    (Some(b), Some(a)) => format!("{c}: {b} → {a}"),
                    (None, Some(a)) => format!("{c}={a}"),
                    (Some(b), None) => format!("{c}={b}"),
                    _ => c.clone(),
                })
                .collect();
            let mark = match s.kind.as_str() {
                "inserted" => "+",
                "deleted" => "-",
                _ => "~",
            };
            let _ = writeln!(o, "    {mark} {}  {}", s.key, cells.join(", "));
        }
    }
    if !db.statements.is_empty() {
        let _ = writeln!(o, "\n  Statements, in order:");
        for s in &db.statements {
            let sql: String = s.sql.split_whitespace().collect::<Vec<_>>().join(" ");
            match &s.error {
                Some(e) => {
                    let _ = writeln!(o, "    ✗ {sql}\n        failed: {e}");
                }
                None => {
                    let _ = writeln!(o, "    {:<12} {sql}", s.tag);
                }
            }
        }
    }
    o
}

pub fn timeline(events: &[crate::session::Event]) -> String {
    let mut o = String::new();
    for e in events {
        let _ = writeln!(
            o,
            "{}  {:<5} {}",
            e.at.get(11..19).unwrap_or(""),
            e.kind,
            e.summary
        );
    }
    if events.is_empty() {
        o.push_str("No events recorded.\n");
    }
    o
}
