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
    if r.has_outside() {
        let _ = writeln!(o, "\n{}", outside_pane(r));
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
    if let Some(sp) = r.spend.as_ref().filter(|s| s.calls + s.refused_calls > 0) {
        let _ = writeln!(o, "AI spend   {}", sp.line());
    }
    if !r.refused.is_empty() {
        let _ = writeln!(
            o,
            "Refused    {} (see Outside calls and rules)",
            r.refused.len()
        );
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
        "\nApply keeps everything{}. Discard puts files back and drops the database drafts{}.",
        if r.held_count() > 0 {
            " and sends the held calls"
        } else {
            ""
        },
        if r.held_count() > 0 {
            " and held calls"
        } else {
            ""
        },
    );
    o
}

pub fn outside_pane(r: &Review) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "Outside calls and rules");
    if !r.held.is_empty() {
        let _ = writeln!(o, "\n  Held calls (sent in this order if you apply):");
        for h in &r.held {
            let _ = writeln!(
                o,
                "    {}. [{}] {} {}  ({})",
                h.n, h.service, h.method, h.url, h.status
            );
            if !h.summary.is_empty() {
                let _ = writeln!(o, "         {}", h.summary);
            }
        }
    }
    if !r.refused.is_empty() {
        let _ = writeln!(o, "\n  Refused:");
        for x in &r.refused {
            let _ = writeln!(o, "    ✗ {}", x.strip_prefix("refused ").unwrap_or(x));
        }
    }
    if let Some(sp) = r.spend.as_ref().filter(|s| s.calls + s.refused_calls > 0) {
        let _ = writeln!(o, "\n  AI spend: {}", sp.line());
        for (m, x) in &sp.by_model {
            let _ = writeln!(
                o,
                "    {:<24} {:>4} call{} {:>10} in {:>8} out  {}",
                m,
                x.calls,
                if x.calls == 1 { " " } else { "s" },
                crate::spend::thousands(x.usage.input + x.usage.cache_read + x.usage.cache_write),
                crate::spend::thousands(x.usage.output),
                crate::spend::usd(x.usd)
            );
        }
        let _ = writeln!(o, "    (estimated at list prices; cache reads included)");
    }
    if !r.hosts.is_empty() {
        let _ = writeln!(o, "\n  Hosts contacted:");
        for (h, n, refused) in &r.hosts {
            let extra = if *refused > 0 {
                format!(", {refused} refused")
            } else {
                String::new()
            };
            let _ = writeln!(
                o,
                "    {h:<40} {n} connection{}{extra}",
                if *n == 1 { "" } else { "s" }
            );
        }
    }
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
