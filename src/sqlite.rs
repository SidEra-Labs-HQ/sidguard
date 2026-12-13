//! SQLite drafts.
//!
//! * Draft mode (the database has `env`): the agent gets a private copy through an environment
//!   variable. The real file is never touched until you apply.
//! * In-place mode (no `env`): the agent writes the real file; SidGuard keeps a copy from the start
//!   of the session and puts it back if you discard.
//!
//! Either way the review shows a row-level diff against the copy taken at the start.

use crate::config::Database;
use crate::diff::{DbDiff, RowChange, TableDiff};
use anyhow::{bail, Context, Result};
use rusqlite::{backup::Backup, types::ValueRef, Connection, OpenFlags};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const SAMPLE_ROWS: usize = 20;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Draft {
    pub name: String,
    /// The real database file.
    pub original: PathBuf,
    /// Copy taken when the session started.
    pub base: PathBuf,
    /// The agent's private copy, in draft mode.
    pub draft: Option<PathBuf>,
    /// The path as written in sidguard.toml, for display.
    #[serde(default)]
    pub label: String,
}

impl Draft {
    /// The file whose state is under review: the draft, or the real file in in-place mode.
    pub fn current(&self) -> &Path {
        self.draft.as_deref().unwrap_or(&self.original)
    }
}

/// Copy a live database consistently (works with WAL and with other connections open).
pub fn copy_db(from: &Path, to: &Path) -> Result<()> {
    if let Some(p) = to.parent() {
        std::fs::create_dir_all(p)?;
    }
    let src = Connection::open_with_flags(
        from,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .with_context(|| format!("opening {}", from.display()))?;
    let mut dst = Connection::open(to).with_context(|| format!("opening {}", to.display()))?;
    dst.busy_timeout(Duration::from_secs(10))?;
    Backup::new(&src, &mut dst)?.run_to_completion(256, Duration::from_millis(5), None)?;
    Ok(())
}

pub fn prepare(root: &Path, db: &Database, dir: &Path) -> Result<Draft> {
    let original = root.join(db.path.as_ref().expect("checked in config"));
    std::fs::create_dir_all(dir)?;
    let base = dir.join("base.sqlite");
    if original.exists() {
        copy_db(&original, &base)?;
    } else {
        Connection::open(&base)?; // empty: the agent may create the database
    }
    let draft = if db.env.is_some() {
        let d = dir.join("draft.sqlite");
        copy_db(&base, &d)?;
        Some(d)
    } else {
        None
    };
    Ok(Draft {
        name: db.name.clone(),
        original,
        base,
        draft,
        label: db
            .path
            .as_ref()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default(),
    })
}

pub fn env_value(db: &Database, d: &Draft) -> Option<(String, String)> {
    let var = db.env.clone()?;
    let path = d.draft.as_ref()?.to_string_lossy().replace('\\', "/");
    let tpl = db.env_value.clone().unwrap_or_else(|| "{path}".into());
    Some((var, tpl.replace("{path}", &path)))
}

pub fn review(d: &Draft) -> Result<DbDiff> {
    let mut out = diff(&d.base, d.current())?;
    out.name = d.name.clone();
    let shown = if d.label.is_empty() {
        d.original.display().to_string()
    } else {
        d.label.clone()
    };
    out.note = Some(if d.draft.is_some() {
        format!("Held in a draft copy. {shown} is untouched until you apply.")
    } else {
        format!("Written in place to {shown}. Discard puts back the copy from the start of the session.")
    });
    Ok(out)
}

pub fn apply(d: &Draft, force: bool) -> Result<()> {
    let Some(draft) = &d.draft else { return Ok(()) }; // in place: already there
    if d.original.exists() && !force {
        let moved = diff(&d.base, &d.original)?;
        if !moved.is_empty() {
            bail!(
                "{} changed outside the session since it started ({}). Applying would overwrite those changes. Use --force to apply anyway.",
                d.original.display(),
                moved.short()
            );
        }
    }
    copy_db(draft, &d.original)
}

pub fn discard(d: &Draft) -> Result<()> {
    if d.draft.is_none() && (d.original.exists() || d.base.exists()) {
        copy_db(&d.base, &d.original)?;
    }
    Ok(())
}

fn q(id: &str) -> String {
    format!("\"{}\"", id.replace('"', "\"\""))
}

fn cell(v: ValueRef) -> String {
    match v {
        ValueRef::Null => "NULL".into(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Text(t) => {
            let s = String::from_utf8_lossy(t);
            let s: String = s.chars().take(120).collect();
            format!("{s:?}")
        }
        ValueRef::Blob(b) => format!("<{} bytes>", b.len()),
    }
}

type Schema = (BTreeMap<String, Table>, BTreeMap<(String, String), String>);

struct Table {
    sql: String,
    cols: Vec<String>,
    pk: Vec<String>,
    rowid: bool,
}

fn schema(c: &Connection, db: &str) -> Result<Schema> {
    let mut tables = BTreeMap::new();
    let mut other = BTreeMap::new();
    let mut st = c.prepare(&format!(
        "SELECT type, name, coalesce(sql,'') FROM {db}.sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY name"
    ))?;
    let rows: Vec<(String, String, String)> = st
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;
    for (ty, name, sql) in rows {
        if ty == "table" {
            let mut info = c.prepare(&format!("PRAGMA {db}.table_info({})", q(&name)))?;
            let cols: Vec<(String, i64)> = info
                .query_map([], |r| Ok((r.get(1)?, r.get(5)?)))?
                .collect::<Result<_, _>>()?;
            let mut pk: Vec<(i64, String)> = cols
                .iter()
                .filter(|c| c.1 > 0)
                .map(|c| (c.1, c.0.clone()))
                .collect();
            pk.sort();
            let rowid = !sql.to_ascii_uppercase().contains("WITHOUT ROWID");
            tables.insert(
                name,
                Table {
                    sql,
                    cols: cols.into_iter().map(|c| c.0).collect(),
                    pk: pk.into_iter().map(|p| p.1).collect(),
                    rowid,
                },
            );
        } else {
            other.insert((ty, name), sql);
        }
    }
    Ok((tables, other))
}

fn count(c: &Connection, sql: &str) -> Result<u64> {
    Ok(c.query_row(sql, [], |r| r.get::<_, i64>(0))? as u64)
}

/// Row-level diff of `after` against `before`.
pub fn diff(before: &Path, after: &Path) -> Result<DbDiff> {
    let c = Connection::open_with_flags(
        after,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .with_context(|| format!("opening {}", after.display()))?;
    c.busy_timeout(Duration::from_secs(10))?;
    let base_uri = format!(
        "file:{}?mode=ro",
        before
            .to_string_lossy()
            .replace('\\', "/")
            .replace('?', "%3f")
            .replace('#', "%23")
    );
    c.execute("ATTACH DATABASE ?1 AS base", [base_uri])?;
    let (bt, bo) = schema(&c, "base")?;
    let (mt, mo) = schema(&c, "main")?;
    let mut out = DbDiff {
        kind: "sqlite".into(),
        ..Default::default()
    };

    for ((ty, name), sql) in &mo {
        match bo.get(&(ty.clone(), name.clone())) {
            None => out.schema.push(format!("created {ty} {name}")),
            Some(s) if s != sql => out.schema.push(format!("changed {ty} {name}")),
            _ => {}
        }
    }
    for (ty, name) in bo.keys() {
        if !mo.contains_key(&(ty.clone(), name.clone())) {
            out.schema.push(format!("dropped {ty} {name}"));
        }
    }

    let names: BTreeSet<&String> = bt.keys().chain(mt.keys()).collect();
    for name in names {
        let t = q(name);
        let mut td = TableDiff {
            table: name.clone(),
            ..Default::default()
        };
        match (bt.get(name), mt.get(name)) {
            (None, Some(_)) => {
                out.schema.push(format!("created table {name}"));
                td.inserted = count(&c, &format!("SELECT count(*) FROM main.{t}"))?;
            }
            (Some(_), None) => {
                out.schema.push(format!("dropped table {name}"));
                td.deleted = count(&c, &format!("SELECT count(*) FROM base.{t}"))?;
            }
            (Some(b), Some(m)) if b.cols != m.cols || b.rowid != m.rowid || b.pk != m.pk => {
                out.schema.push(format!(
                    "changed table {name} (columns differ; rows counted, not compared)"
                ));
                let nb = count(&c, &format!("SELECT count(*) FROM base.{t}"))?;
                let nm = count(&c, &format!("SELECT count(*) FROM main.{t}"))?;
                td.inserted = nm.saturating_sub(nb);
                td.deleted = nb.saturating_sub(nm);
            }
            (Some(b), Some(m)) => {
                if b.sql != m.sql {
                    out.schema.push(format!("changed table {name}"));
                }
                rows(&c, name, m, &mut td)?;
            }
            (None, None) => unreachable!(),
        }
        if !td.is_empty() {
            out.tables.push(td);
        }
    }
    Ok(out)
}

fn rows(c: &Connection, name: &str, t: &Table, td: &mut TableDiff) -> Result<()> {
    let tn = q(name);
    let keys: Vec<String> = if t.rowid {
        vec!["rowid".into()]
    } else {
        t.pk.iter().map(|k| q(k)).collect()
    };
    if keys.is_empty() {
        return Ok(());
    }
    let on = keys
        .iter()
        .map(|k| format!("m.{k} = b.{k}"))
        .collect::<Vec<_>>()
        .join(" AND ");
    let key_sel = keys
        .iter()
        .map(|k| format!("m.{k}"))
        .collect::<Vec<_>>()
        .join(", ");
    let key_sel_b = keys
        .iter()
        .map(|k| format!("b.{k}"))
        .collect::<Vec<_>>()
        .join(", ");
    let differs = if t.cols.is_empty() {
        "0".to_string()
    } else {
        t.cols
            .iter()
            .map(|col| format!("m.{0} IS NOT b.{0}", q(col)))
            .collect::<Vec<_>>()
            .join(" OR ")
    };
    let cols_m = t
        .cols
        .iter()
        .map(|col| format!("m.{}", q(col)))
        .collect::<Vec<_>>()
        .join(", ");
    let cols_b = t
        .cols
        .iter()
        .map(|col| format!("b.{}", q(col)))
        .collect::<Vec<_>>()
        .join(", ");
    let nk = keys.len();
    let label = |r: &rusqlite::Row| -> rusqlite::Result<String> {
        let mut parts = vec![];
        for i in 0..nk {
            parts.push(cell(r.get_ref(i)?));
        }
        Ok(if t.rowid {
            format!("rowid {}", parts.join(","))
        } else {
            parts.join(", ")
        })
    };

    let ins = format!("FROM main.{tn} m WHERE NOT EXISTS (SELECT 1 FROM base.{tn} b WHERE {on})");
    td.inserted = count(c, &format!("SELECT count(*) {ins}"))?;
    if td.inserted > 0 {
        let mut st = c.prepare(&format!(
            "SELECT {key_sel}, {cols_m} {ins} LIMIT {SAMPLE_ROWS}"
        ))?;
        let mut rs = st.query([])?;
        while let Some(r) = rs.next()? {
            let cells = (0..t.cols.len())
                .map(|i| Ok((t.cols[i].clone(), None, Some(cell(r.get_ref(nk + i)?)))))
                .collect::<rusqlite::Result<_>>()?;
            td.samples.push(RowChange {
                kind: "inserted".into(),
                key: label(r)?,
                cells,
            });
        }
    }

    let del = format!("FROM base.{tn} b WHERE NOT EXISTS (SELECT 1 FROM main.{tn} m WHERE {on})");
    td.deleted = count(c, &format!("SELECT count(*) {del}"))?;
    if td.deleted > 0 {
        let mut st = c.prepare(&format!(
            "SELECT {key_sel_b}, {cols_b} {del} LIMIT {SAMPLE_ROWS}"
        ))?;
        let mut rs = st.query([])?;
        while let Some(r) = rs.next()? {
            let cells = (0..t.cols.len())
                .map(|i| Ok((t.cols[i].clone(), Some(cell(r.get_ref(nk + i)?)), None)))
                .collect::<rusqlite::Result<_>>()?;
            td.samples.push(RowChange {
                kind: "deleted".into(),
                key: label(r)?,
                cells,
            });
        }
    }

    let upd = format!("FROM main.{tn} m JOIN base.{tn} b ON {on} WHERE {differs}");
    td.updated = count(c, &format!("SELECT count(*) {upd}"))?;
    if td.updated > 0 {
        let mut st = c.prepare(&format!(
            "SELECT {key_sel}, {cols_b}, {cols_m} {upd} LIMIT {SAMPLE_ROWS}"
        ))?;
        let mut rs = st.query([])?;
        let n = t.cols.len();
        while let Some(r) = rs.next()? {
            let mut cells = vec![];
            for (i, col) in t.cols.iter().enumerate() {
                let (b, a) = (cell(r.get_ref(nk + i)?), cell(r.get_ref(nk + n + i)?));
                if a != b {
                    cells.push((col.clone(), Some(b), Some(a)));
                }
            }
            td.samples.push(RowChange {
                kind: "updated".into(),
                key: label(r)?,
                cells,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Kind;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sg-sqlite-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn seed(p: &Path) {
        let c = Connection::open(p).unwrap();
        c.execute_batch(
            "CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT, email TEXT);
             INSERT INTO users VALUES (1,'Ada','ada@x'),(2,'Bob','bob@x'),(3,'Cy','cy@x');
             CREATE TABLE tags(k TEXT PRIMARY KEY, v TEXT) WITHOUT ROWID;
             INSERT INTO tags VALUES ('a','1');
             CREATE TABLE logs(msg TEXT); INSERT INTO logs VALUES ('x');",
        )
        .unwrap();
    }

    fn db(name: &str, env: Option<&str>) -> Database {
        Database {
            name: name.into(),
            kind: Kind::Sqlite,
            path: Some("app.db".into()),
            url: None,
            env: env.map(String::from),
            env_value: None,
        }
    }

    #[test]
    fn draft_mode_holds_changes_until_apply() {
        let root = tmp("draft");
        seed(&root.join("app.db"));
        let d = prepare(&root, &db("app", Some("DB")), &root.join("s")).unwrap();
        let (var, val) = env_value(&db("app", Some("DB")), &d).unwrap();
        assert_eq!(var, "DB");
        assert!(val.ends_with("draft.sqlite"));

        let c = Connection::open(d.current()).unwrap();
        c.execute_batch(
            "UPDATE users SET email='ada@new' WHERE id=1; DELETE FROM users WHERE id=2; INSERT INTO users VALUES (4,'Di','di@x');
             INSERT INTO tags VALUES ('b','2'); DROP TABLE logs; CREATE TABLE notes(t TEXT);",
        )
        .unwrap();
        drop(c);

        let r = review(&d).unwrap();
        let users = r.tables.iter().find(|t| t.table == "users").unwrap();
        assert_eq!((users.inserted, users.updated, users.deleted), (1, 1, 1));
        let upd = users.samples.iter().find(|s| s.kind == "updated").unwrap();
        assert_eq!(
            upd.cells,
            vec![(
                "email".to_string(),
                Some("\"ada@x\"".into()),
                Some("\"ada@new\"".into())
            )]
        );
        assert_eq!(
            r.tables
                .iter()
                .find(|t| t.table == "tags")
                .unwrap()
                .inserted,
            1
        );
        assert!(
            r.schema.contains(&"dropped table logs".to_string()),
            "{:?}",
            r.schema
        );
        assert!(r.schema.contains(&"created table notes".to_string()));

        // The real file is untouched until apply.
        assert!(diff(&d.base, &d.original).unwrap().is_empty());
        apply(&d, false).unwrap();
        assert!(diff(&d.current().to_path_buf(), &d.original)
            .unwrap()
            .is_empty());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn in_place_mode_restores_on_discard() {
        let root = tmp("inplace");
        seed(&root.join("app.db"));
        let d = prepare(&root, &db("app", None), &root.join("s")).unwrap();
        Connection::open(&d.original)
            .unwrap()
            .execute_batch("DELETE FROM users; DROP TABLE tags;")
            .unwrap();
        assert!(!review(&d).unwrap().is_empty());
        discard(&d).unwrap();
        assert!(diff(&d.base, &d.original).unwrap().is_empty());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn apply_refuses_when_the_real_file_moved() {
        let root = tmp("moved");
        seed(&root.join("app.db"));
        let d = prepare(&root, &db("app", Some("DB")), &root.join("s")).unwrap();
        Connection::open(&d.original)
            .unwrap()
            .execute("DELETE FROM users WHERE id=3", [])
            .unwrap();
        assert!(apply(&d, false).is_err());
        apply(&d, true).unwrap();
        std::fs::remove_dir_all(&root).ok();
    }
}
