//! What a session would change, gathered for review.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RowChange {
    /// "inserted", "updated" or "deleted"
    pub kind: String,
    pub key: String,
    /// (column, before, after). Updates list only the columns that changed.
    pub cells: Vec<(String, Option<String>, Option<String>)>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TableDiff {
    pub table: String,
    pub inserted: u64,
    pub updated: u64,
    pub deleted: u64,
    /// A sample of changed rows (SQLite only).
    pub samples: Vec<RowChange>,
}

impl TableDiff {
    pub fn is_empty(&self) -> bool {
        self.inserted == 0 && self.updated == 0 && self.deleted == 0
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Statement {
    pub sql: String,
    /// The server's reply, e.g. "DELETE 41".
    pub tag: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DbDiff {
    pub name: String,
    /// "sqlite" or "postgres"
    pub kind: String,
    pub schema: Vec<String>,
    pub tables: Vec<TableDiff>,
    /// Postgres: every statement that changed something, in order.
    #[serde(default)]
    pub statements: Vec<Statement>,
    pub note: Option<String>,
}

impl DbDiff {
    pub fn is_empty(&self) -> bool {
        self.schema.is_empty() && self.tables.is_empty()
    }
    pub fn rows(&self) -> (u64, u64, u64) {
        self.tables.iter().fold((0, 0, 0), |a, t| {
            (a.0 + t.inserted, a.1 + t.updated, a.2 + t.deleted)
        })
    }
    pub fn short(&self) -> String {
        if self.is_empty() {
            return "no changes".into();
        }
        let (i, u, d) = self.rows();
        let mut p = vec![];
        if i + u + d > 0 {
            p.push(format!("{} rows ({})", i + u + d, plural_parts(i, u, d)));
        }
        if !self.schema.is_empty() {
            p.push(format!(
                "{} schema change{}",
                self.schema.len(),
                if self.schema.len() == 1 { "" } else { "s" }
            ));
        }
        p.join(", ")
    }
}

fn plural_parts(i: u64, u: u64, d: u64) -> String {
    let mut p = vec![];
    if i > 0 {
        p.push(format!("{i} added"));
    }
    if u > 0 {
        p.push(format!("{u} changed"));
    }
    if d > 0 {
        p.push(format!("{d} deleted"));
    }
    p.join(", ")
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Review {
    pub id: String,
    pub command: Vec<String>,
    pub status: String,
    pub started: String,
    pub ended: Option<String>,
    pub exit_code: Option<i32>,
    pub files: Vec<crate::files::Change>,
    pub databases: Vec<DbDiff>,
    /// Commits the agent made, "abc1234 subject". Discard does not undo these.
    pub commits: Vec<String>,
    pub tool_calls: usize,
    pub notes: Vec<String>,
    /// Outside calls held until apply (without their credentials).
    #[serde(default)]
    pub held: Vec<crate::gateway::HeldCall>,
    /// Things rules refused or a human said no to.
    #[serde(default)]
    pub refused: Vec<String>,
    #[serde(default)]
    pub spend: Option<crate::spend::Spend>,
    /// Hosts the agent contacted through the network proxy: (host, connections, refused).
    #[serde(default)]
    pub hosts: Vec<(String, u64, u64)>,
}

impl Review {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
            && self.databases.iter().all(|d| d.is_empty())
            && self.commits.is_empty()
            && self.held_count() == 0
    }

    pub fn held_count(&self) -> usize {
        self.held.iter().filter(|h| h.status == "held").count()
    }

    pub fn has_outside(&self) -> bool {
        !self.held.is_empty()
            || !self.refused.is_empty()
            || !self.hosts.is_empty()
            || self
                .spend
                .as_ref()
                .is_some_and(|s| s.calls + s.refused_calls > 0)
    }

    /// One line per area, e.g. "files: 3 changed".
    pub fn headline(&self) -> Vec<String> {
        let mut out = vec![];
        let (a, m, d) = self
            .files
            .iter()
            .fold((0, 0, 0), |acc, c| match c.kind.as_str() {
                "added" => (acc.0 + 1, acc.1, acc.2),
                "modified" => (acc.0, acc.1 + 1, acc.2),
                _ => (acc.0, acc.1, acc.2 + 1),
            });
        if a + m + d > 0 {
            out.push(format!("files: {}", plural_parts(a, m, d)));
        }
        for db in &self.databases {
            out.push(format!("{} ({}): {}", db.name, db.kind, db.short()));
        }
        if !self.commits.is_empty() {
            out.push(format!(
                "git: {} new commit{}",
                self.commits.len(),
                if self.commits.len() == 1 { "" } else { "s" }
            ));
        }
        if !self.held.is_empty() {
            let waiting = self.held_count();
            out.push(if waiting > 0 {
                format!("outside calls: {waiting} held, sent only if you apply")
            } else {
                format!("outside calls: {} held earlier", self.held.len())
            });
        }
        if out.is_empty() {
            out.push("nothing changed".into());
        }
        out
    }
}
