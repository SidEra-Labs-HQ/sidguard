//! Postgres drafts: a local proxy that runs everything the agent does inside one open
//! transaction on the real server. Nobody else sees the changes. When the session ends you
//! COMMIT (apply) or ROLLBACK (discard). DDL is transactional in Postgres, so even
//! `DROP TABLE` can be undone.
//!
//! The agent's own BEGIN / COMMIT / ROLLBACK become savepoints, and each statement outside the
//! agent's transactions runs under an automatic savepoint, so one failed statement can't abort
//! the whole draft. All connections share the one transaction, so they take turns: a connection
//! with an open transaction holds the draft until it commits or rolls back.

use crate::config::Database;
use crate::diff::{DbDiff, Statement, TableDiff};
use crate::pgwire::{self, Conn, Msg, TxControl};
use crate::session::Session;
use anyhow::{bail, Result};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Write;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const WAIT_FOR_TURN: Duration = Duration::from_secs(60);
const AUTO_SP: &str = "sidguard_auto";

struct Shared {
    backend: Mutex<Conn>,
    statements: Mutex<Vec<Statement>>,
    clients: Mutex<HashMap<u32, TcpStream>>,
    stopping: AtomicBool,
    /// Set if the outer transaction was lost (the server aborted it), so apply must fail.
    broken: Mutex<Option<String>>,
    session: Session,
    name: String,
    params: Vec<Vec<u8>>,
    policy: Arc<crate::policy::Policy>,
}

pub struct Proxy {
    shared: Arc<Shared>,
    pub port: u16,
    pub url: String,
    target_desc: String,
    accept: Option<std::thread::JoinHandle<()>>,
}

impl Proxy {
    pub fn start(
        db: &Database,
        session: &Session,
        policy: Arc<crate::policy::Policy>,
    ) -> Result<Proxy> {
        let url = db.url.as_deref().expect("checked in config");
        let t = pgwire::parse_url(url)?;
        let mut conn = Conn::connect(&t)?;
        conn.simple("BEGIN")?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let params = conn.params.clone();
        let shared = Arc::new(Shared {
            backend: Mutex::new(conn),
            statements: Mutex::new(vec![]),
            clients: Mutex::new(HashMap::new()),
            stopping: AtomicBool::new(false),
            broken: Mutex::new(None),
            session: session.clone(),
            name: db.name.clone(),
            params,
            policy,
        });
        let enc = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
        let proxy_url = format!(
            "postgres://{}:{}@127.0.0.1:{port}/{}?sslmode=disable",
            enc(&t.user),
            enc(&t.password),
            enc(&t.database)
        );
        let sh = shared.clone();
        let accept = std::thread::spawn(move || {
            let next = AtomicU32::new(1);
            for s in listener.incoming() {
                if sh.stopping.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(s) = s else { continue };
                let id = next.fetch_add(1, Ordering::SeqCst);
                if let Ok(c) = s.try_clone() {
                    sh.clients.lock().unwrap().insert(id, c);
                }
                let sh2 = sh.clone();
                std::thread::spawn(move || {
                    let _ = Client::new(id, s, &sh2).run();
                    sh2.clients.lock().unwrap().remove(&id);
                });
            }
        });
        Ok(Proxy {
            shared,
            port,
            url: proxy_url,
            target_desc: format!("{}:{}/{}", t.host, t.port, t.database),
            accept: Some(accept),
        })
    }

    pub fn env_value(&self, db: &Database) -> Option<(String, String)> {
        let tpl = db.env_value.clone().unwrap_or_else(|| "{url}".into());
        Some((db.env.clone()?, tpl.replace("{url}", &self.url)))
    }

    /// Stop taking connections and close the ones still open (their unfinished transactions roll back).
    pub fn close_clients(&mut self) {
        self.shared.stopping.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port)); // wake the accept loop
        if let Some(h) = self.accept.take() {
            let _ = h.join();
        }
        for (_, c) in self.shared.clients.lock().unwrap().drain() {
            let _ = c.shutdown(Shutdown::Both);
        }
    }

    pub fn review(&self) -> DbDiff {
        let stmts = self.shared.statements.lock().unwrap().clone();
        let mut tables: BTreeMap<String, TableDiff> = BTreeMap::new();
        let mut schema = vec![];
        for s in stmts.iter().filter(|s| s.error.is_none()) {
            let table = pgwire::table_of(&s.sql).unwrap_or_else(|| "(other)".into());
            if let Some((verb, n)) = pgwire::tag_rows(&s.tag) {
                let t = tables.entry(table.clone()).or_insert_with(|| TableDiff {
                    table: table.clone(),
                    ..Default::default()
                });
                match verb.as_str() {
                    "INSERT" | "COPY" => t.inserted += n,
                    "UPDATE" | "MERGE" => t.updated += n,
                    "DELETE" => t.deleted += n,
                    _ => {}
                }
            } else if !s.tag.is_empty() {
                schema.push(format!("{} {}", s.tag.to_lowercase(), table));
            }
        }
        let mut note = format!(
            "Held in an open transaction on {}. Other connections don't see these changes until you apply. Row counts come from what the server reported for each statement.",
            self.target_desc
        );
        if let Some(b) = self.shared.broken.lock().unwrap().as_ref() {
            note =
                format!("The draft was lost: {b}. Apply will fail; nothing reached the database.");
        }
        DbDiff {
            name: self.shared.name.clone(),
            kind: "postgres".into(),
            schema,
            tables: tables.into_values().filter(|t| !t.is_empty()).collect(),
            statements: stmts,
            note: Some(note),
        }
    }

    pub fn finish(mut self, commit: bool) -> Result<()> {
        self.close_clients();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut conn = loop {
            match self.shared.backend.try_lock() {
                Ok(g) => break g,
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(_) => bail!("a connection is still busy; the draft was not finished"),
            }
        };
        if commit {
            if let Some(b) = self.shared.broken.lock().unwrap().clone() {
                let _ = conn.simple("ROLLBACK");
                bail!("the draft can't be applied: {b}");
            }
            let (tags, _) = conn.simple("COMMIT")?;
            if tags.first().map(String::as_str) != Some("COMMIT") {
                bail!(
                    "Postgres rolled the draft back instead of committing it (reply: {:?})",
                    tags
                );
            }
        } else {
            conn.simple("ROLLBACK")?;
        }
        Ok(())
    }
}

/// What to do with each CommandComplete the server sends back, in order.
struct Pending {
    sql: String,
    /// Our rewrite of the client's BEGIN/COMMIT/ROLLBACK, so the tag can be turned back.
    tx: Option<TxControl>,
}

struct Client<'a> {
    id: u32,
    s: TcpStream,
    sh: &'a Shared,
    turn: Option<MutexGuard<'a, Conn>>,
    in_tx: bool,
    /// Extended-protocol messages waiting for Sync or Flush.
    batch: Vec<Msg>,
    /// This batch (already partly sent after a Flush) runs under the automatic savepoint.
    batch_wrapped: Option<bool>,
    /// An error already came back for this batch (after a Flush), before its Sync.
    batch_failed: bool,
    /// Why a Parse in this batch was refused, to turn the server's error into ours.
    refused_why: Option<String>,
    statements: HashMap<String, (String, Option<TxControl>)>,
    portals: HashMap<String, (String, Option<TxControl>)>,
    discarding: bool,
    /// Where this client's open transaction / automatic savepoint began in the statement list.
    tx_mark: Option<usize>,
    auto_mark: Option<usize>,
}

impl<'a> Client<'a> {
    fn new(id: u32, s: TcpStream, sh: &'a Shared) -> Self {
        s.set_nodelay(true).ok();
        Client {
            id,
            s,
            sh,
            turn: None,
            in_tx: false,
            batch: vec![],
            batch_wrapped: None,
            batch_failed: false,
            refused_why: None,
            statements: HashMap::new(),
            portals: HashMap::new(),
            discarding: false,
            tx_mark: None,
            auto_mark: None,
        }
    }

    fn sp(&self) -> String {
        format!("sidguard_c{}", self.id)
    }

    fn name(&self, n: &str) -> String {
        if n.is_empty() {
            String::new()
        } else {
            format!("sg{}_{}", self.id, n)
        }
    }

    fn send(&mut self, ty: u8, body: &[u8]) -> std::io::Result<()> {
        pgwire::write_msg(&mut self.s, ty, body)
    }

    fn ready(&mut self, backend_status: u8) -> std::io::Result<()> {
        let st = if self.in_tx { backend_status } else { b'I' };
        self.send(b'Z', &[st])
    }

    fn startup(&mut self) -> std::io::Result<bool> {
        loop {
            let (code, _) = pgwire::read_startup(&mut self.s)?;
            match code {
                80877103 | 80877104 => self.s.write_all(b"N")?, // no TLS / GSS on the local proxy
                196608 => break,
                _ => return Ok(false), // cancel requests and unknown versions
            }
        }
        self.send(b'R', &0u32.to_be_bytes())?;
        for p in self.sh.params.clone() {
            self.send(b'S', &p)?;
        }
        let mut k = self.id.to_be_bytes().to_vec();
        k.extend_from_slice(&0x5167_7561u32.to_be_bytes());
        self.send(b'K', &k)?;
        self.send(b'Z', b"I")?;
        Ok(true)
    }

    fn take_turn(&mut self) -> bool {
        if self.turn.is_some() {
            return true;
        }
        let deadline = Instant::now() + WAIT_FOR_TURN;
        loop {
            if let Ok(g) = self.sh.backend.try_lock() {
                self.turn = Some(g);
                return true;
            }
            if Instant::now() > deadline || self.sh.stopping.load(Ordering::SeqCst) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn release_turn(&mut self) {
        if !self.in_tx && self.batch_wrapped.is_none() {
            self.turn = None;
        }
    }

    fn be(&mut self) -> &mut Conn {
        self.turn.as_mut().expect("holding the turn")
    }

    fn internal(&mut self, sql: &str) -> Result<u8> {
        let r = self.be().simple(sql);
        match r {
            Ok((_, st)) => Ok(st),
            Err(e) => Err(e),
        }
    }

    fn busy_error(&mut self) -> std::io::Result<()> {
        let body = pgwire::error_body(
            "55P03",
            "SidGuard: another connection has an open transaction in this draft and didn't finish within 60 seconds",
        );
        self.send(b'E', &body)?;
        self.ready(b'T')
    }

    fn run(mut self) -> std::io::Result<()> {
        if !self.startup()? {
            return Ok(());
        }
        while let Ok((ty, body)) = pgwire::read_msg(&mut self.s) {
            match ty {
                b'X' => break,
                b'Q' => {
                    if !self.take_turn() {
                        self.busy_error()?;
                        continue;
                    }
                    self.simple_query(pgwire::cstr(&body).0)?;
                    self.release_turn();
                }
                b'S' => {
                    if self.discarding {
                        self.discarding = false;
                        self.batch.clear();
                        self.busy_error()?;
                        continue;
                    }
                    self.batch.push((ty, body));
                    self.flush_batch(true)?;
                    self.release_turn();
                }
                b'H' => {
                    if self.discarding {
                        continue;
                    }
                    self.batch.push((ty, body));
                    self.flush_batch(false)?;
                }
                b'P' | b'B' | b'D' | b'E' | b'C' => {
                    if self.discarding {
                        continue;
                    }
                    let body = if ty == b'P' {
                        self.check_parse(body)
                    } else {
                        body
                    };
                    if self.batch.is_empty() && self.batch_wrapped.is_none() && !self.take_turn() {
                        self.discarding = true;
                        continue;
                    }
                    self.batch.push((ty, body));
                }
                _ => {
                    // CopyData outside COPY, function calls etc.: pass through within a turn.
                    if self.take_turn() {
                        let _ = pgwire::write_msg(&mut self.be().s, ty, &body);
                    }
                }
            }
        }
        // Connection closed: an unfinished transaction of this client rolls back to its savepoint.
        if self.turn.is_some() || self.in_tx {
            if self.take_turn() {
                if self.in_tx {
                    let sp = self.sp();
                    let _ = self.internal(&format!(
                        "ROLLBACK TO SAVEPOINT {sp}; RELEASE SAVEPOINT {sp}"
                    ));
                    {
                        let m = self.tx_mark.take();
                        self.forget_since(m)
                    };
                    self.in_tx = false;
                }
                if self.batch_wrapped.take() == Some(true) {
                    {
                        let m = self.auto_mark.take();
                        self.forget_since(m)
                    };
                    let _ = self.internal(&format!(
                        "ROLLBACK TO SAVEPOINT {AUTO_SP}; RELEASE SAVEPOINT {AUTO_SP}"
                    ));
                }
            }
            self.turn = None;
        }
        Ok(())
    }

    /// Rules on SQL: the reason a statement is refused, if it is. May ask a human.
    fn refused(&self, sql: &str) -> Option<String> {
        use crate::policy::{Action, On};
        let v = self.sh.policy.check(On::Sql, sql)?;
        let refused = match v.action {
            Action::Deny => true,
            Action::Ask => !crate::policy::ask(
                &self.sh.session,
                On::Sql,
                sql,
                &v.why,
                self.sh.policy.ask_timeout,
            ),
            _ => false,
        };
        if refused {
            self.sh.session.record(
                "deny",
                format!(
                    "{}: refused {}: {}",
                    self.sh.name,
                    crate::policy::short(sql),
                    v.why
                ),
                serde_json::Value::Null,
            );
            Some(v.why)
        } else {
            None
        }
    }

    /// A refused Parse is swapped for one the server rejects at once with our reason, so the
    /// rest of the batch fails the normal way.
    fn check_parse(&mut self, body: Vec<u8>) -> Vec<u8> {
        let (name, rest) = pgwire::cstr(&body);
        let (sql, _) = pgwire::cstr(rest);
        match self.refused(&sql) {
            None => body,
            Some(why) => {
                self.refused_why = Some(why.clone());
                let ident: String = format!("SidGuard refused this: {why}")
                    .replace('"', "'")
                    .chars()
                    .take(60)
                    .collect();
                let mut b = vec![];
                pgwire::put_cstr(&mut b, &name);
                pgwire::put_cstr(&mut b, &format!("SELECT * FROM \"{ident}\""));
                b.extend_from_slice(&0u16.to_be_bytes());
                b
            }
        }
    }

    fn simple_query(&mut self, sql: String) -> std::io::Result<()> {
        let parts = pgwire::split(&sql);
        if parts.is_empty() {
            self.send(b'I', &[])?;
            return self.ready(b'T');
        }
        for part in &parts {
            if let Some(why) = self.refused(part) {
                let body =
                    pgwire::error_body("42501", &format!("SidGuard refused this statement: {why}"));
                self.send(b'E', &body)?;
                return self.ready(b'T');
            }
        }
        if parts.iter().all(|p| pgwire::tx_control(p).is_none()) {
            let pending: VecDeque<Pending> = parts
                .into_iter()
                .map(|sql| Pending { sql, tx: None })
                .collect();
            let wrap = !self.in_tx;
            if wrap {
                self.auto_mark = Some(self.mark());
            }
            if wrap && self.internal(&format!("SAVEPOINT {AUTO_SP}")).is_err() {
                return self.lost("couldn't set a savepoint");
            }
            let mut b = vec![];
            pgwire::put_cstr(&mut b, &sql);
            pgwire::write_msg(&mut self.be().s, b'Q', &b)?;
            let (status, failed) = self.relay(pending, false)?;
            let status = if wrap {
                self.unwrap_auto(failed)?
            } else {
                status
            };
            return self.ready(status);
        }
        // Statements mixed with BEGIN/COMMIT/ROLLBACK: run one at a time so they can be rewritten.
        let mut status = b'T';
        for part in parts {
            match pgwire::tx_control(&part) {
                Some(tx) => {
                    let (tag, st) = self.do_tx(tx)?;
                    let mut b = vec![];
                    pgwire::put_cstr(&mut b, tag);
                    self.send(b'C', &b)?;
                    status = st;
                }
                None => {
                    let wrap = !self.in_tx;
                    if wrap {
                        self.auto_mark = Some(self.mark());
                    }
                    if wrap && self.internal(&format!("SAVEPOINT {AUTO_SP}")).is_err() {
                        return self.lost("couldn't set a savepoint");
                    }
                    let mut b = vec![];
                    pgwire::put_cstr(&mut b, &part);
                    pgwire::write_msg(&mut self.be().s, b'Q', &b)?;
                    let (st, failed) = self.relay(
                        VecDeque::from([Pending {
                            sql: part,
                            tx: None,
                        }]),
                        false,
                    )?;
                    status = if wrap { self.unwrap_auto(failed)? } else { st };
                    if failed {
                        break; // like Postgres: the rest of the string is skipped
                    }
                }
            }
        }
        self.ready(status)
    }

    /// Our version of the client's BEGIN / COMMIT / ROLLBACK. Returns the tag to report.
    fn do_tx(&mut self, tx: TxControl) -> std::io::Result<(&'static str, u8)> {
        let sp = self.sp();
        let res = match (tx, self.in_tx) {
            (TxControl::Begin, false) => self
                .internal(&format!("SAVEPOINT {sp}"))
                .map(|st| ("BEGIN", st)),
            (TxControl::Begin, true) => Ok(("BEGIN", b'T')),
            (TxControl::Commit, true) => match self.internal(&format!("RELEASE SAVEPOINT {sp}")) {
                Ok(st) => Ok(("COMMIT", st)),
                // The client's transaction had failed: Postgres answers COMMIT with ROLLBACK.
                Err(_) => self
                    .internal(&format!(
                        "ROLLBACK TO SAVEPOINT {sp}; RELEASE SAVEPOINT {sp}"
                    ))
                    .map(|st| ("ROLLBACK", st)),
            },
            (TxControl::Rollback, true) => self
                .internal(&format!(
                    "ROLLBACK TO SAVEPOINT {sp}; RELEASE SAVEPOINT {sp}"
                ))
                .map(|st| ("ROLLBACK", st)),
            (TxControl::Commit, false) => Ok(("COMMIT", b'T')),
            (TxControl::Rollback, false) => Ok(("ROLLBACK", b'T')),
        };
        match res {
            Ok((tag, st)) => {
                if tx == TxControl::Begin && !self.in_tx {
                    self.tx_mark = Some(self.mark());
                } else if tag == "ROLLBACK" {
                    self.forget_since(self.tx_mark);
                }
                if tx != TxControl::Begin {
                    self.tx_mark = None;
                }
                self.in_tx = tx == TxControl::Begin;
                Ok((tag, st))
            }
            Err(e) => {
                self.mark_broken(&format!("transaction control failed: {e}"));
                Ok(("ROLLBACK", b'E'))
            }
        }
    }

    fn unwrap_auto(&mut self, failed: bool) -> std::io::Result<u8> {
        let mark = self.auto_mark.take();
        if failed {
            self.forget_since(mark);
        }
        let sql = if failed {
            format!("ROLLBACK TO SAVEPOINT {AUTO_SP}; RELEASE SAVEPOINT {AUTO_SP}")
        } else {
            format!("RELEASE SAVEPOINT {AUTO_SP}")
        };
        match self.internal(&sql) {
            Ok(st) => Ok(st),
            Err(e) => {
                self.mark_broken(&format!("couldn't release the automatic savepoint: {e}"));
                Ok(b'E')
            }
        }
    }

    fn mark(&self) -> usize {
        self.sh.statements.lock().unwrap().len()
    }

    /// Statements recorded since `mark` were rolled back: drop them from the review.
    fn forget_since(&self, mark: Option<usize>) {
        let Some(m) = mark else { return };
        let mut st = self.sh.statements.lock().unwrap();
        if st.len() > m {
            let n = st.len() - m;
            st.truncate(m);
            drop(st);
            self.sh.session.record(
                "sql",
                format!(
                    "{}: {n} statement(s) rolled back by the agent",
                    self.sh.name
                ),
                serde_json::Value::Null,
            );
        }
    }

    fn mark_broken(&self, why: &str) {
        let mut b = self.sh.broken.lock().unwrap();
        if b.is_none() {
            *b = Some(why.to_string());
            self.sh.session.record(
                "note",
                format!("{}: draft lost: {why}", self.sh.name),
                serde_json::Value::Null,
            );
        }
    }

    fn lost(&mut self, why: &str) -> std::io::Result<()> {
        self.mark_broken(why);
        let body = pgwire::error_body(
            "25P02",
            &format!("SidGuard: the draft transaction was lost ({why})"),
        );
        self.send(b'E', &body)?;
        self.ready(b'E')
    }

    /// Send the buffered extended-protocol batch. `sync` is true at Sync, false at Flush.
    fn flush_batch(&mut self, sync: bool) -> std::io::Result<()> {
        if !self.take_turn() {
            self.batch.clear();
            if sync {
                return self.busy_error();
            }
            self.discarding = true;
            return Ok(());
        }
        let batch = std::mem::take(&mut self.batch);
        let mut pending = VecDeque::new();
        let mut has_tx = false;
        let mut out = Vec::new();
        for (ty, body) in batch {
            match ty {
                b'P' => {
                    let (name, rest) = pgwire::cstr(&body);
                    let (sql, rest) = pgwire::cstr(rest);
                    let tx = pgwire::tx_control(&sql);
                    let sp = self.sp();
                    let sent_sql = match tx {
                        Some(TxControl::Begin) => format!("SAVEPOINT {sp}"),
                        Some(TxControl::Commit) => format!("RELEASE SAVEPOINT {sp}"),
                        Some(TxControl::Rollback) => format!("ROLLBACK TO SAVEPOINT {sp}"),
                        None => sql.clone(),
                    };
                    self.statements.insert(name.clone(), (sql, tx));
                    let mut b = vec![];
                    pgwire::put_cstr(&mut b, &self.name(&name));
                    pgwire::put_cstr(&mut b, &sent_sql);
                    b.extend_from_slice(rest);
                    out.push(pgwire::encode(b'P', &b));
                }
                b'B' => {
                    let (portal, rest) = pgwire::cstr(&body);
                    let (stmt, rest) = pgwire::cstr(rest);
                    let info = self.statements.get(&stmt).cloned().unwrap_or_default();
                    self.portals.insert(portal.clone(), info);
                    let mut b = vec![];
                    pgwire::put_cstr(&mut b, &self.name(&portal));
                    pgwire::put_cstr(&mut b, &self.name(&stmt));
                    b.extend_from_slice(rest);
                    out.push(pgwire::encode(b'B', &b));
                }
                b'D' | b'C' => {
                    let kind = body.first().copied().unwrap_or(b'S');
                    let (name, rest) = pgwire::cstr(body.get(1..).unwrap_or(&[]));
                    let mut b = vec![kind];
                    pgwire::put_cstr(&mut b, &self.name(&name));
                    b.extend_from_slice(rest);
                    out.push(pgwire::encode(ty, &b));
                }
                b'E' => {
                    let (portal, rest) = pgwire::cstr(&body);
                    let (sql, tx) = self.portals.get(&portal).cloned().unwrap_or_default();
                    has_tx |= tx.is_some();
                    pending.push_back(Pending { sql, tx });
                    let mut b = vec![];
                    pgwire::put_cstr(&mut b, &self.name(&portal));
                    b.extend_from_slice(rest);
                    out.push(pgwire::encode(b'E', &b));
                }
                _ => out.push(pgwire::encode(ty, &body)),
            }
        }
        if self.batch_wrapped.is_none() {
            let wrap = !self.in_tx && !has_tx;
            if wrap {
                self.auto_mark = Some(self.mark());
            }
            if wrap && self.internal(&format!("SAVEPOINT {AUTO_SP}")).is_err() {
                return self.lost("couldn't set a savepoint");
            }
            self.batch_wrapped = Some(wrap);
        }
        let bytes: Vec<u8> = out.concat();
        self.be().s.write_all(&bytes)?;
        if !sync {
            let (_, failed) = self.relay(pending, true)?;
            self.batch_failed |= failed;
            return Ok(());
        }
        let (status, failed) = self.relay(pending, false)?;
        let failed = failed || std::mem::take(&mut self.batch_failed);
        let status = if self.batch_wrapped.take() == Some(true) {
            self.unwrap_auto(failed)?
        } else {
            status
        };
        self.ready(status)
    }

    /// Pass the server's replies to the client until ReadyForQuery (which is returned, not sent),
    /// recording writes and turning our savepoint tags back into BEGIN/COMMIT/ROLLBACK.
    /// With `flush`, stop when the server goes quiet instead.
    fn relay(
        &mut self,
        mut pending: VecDeque<Pending>,
        flush: bool,
    ) -> std::io::Result<(u8, bool)> {
        let mut failed = false;
        let mut first = true;
        loop {
            let msg = if flush {
                let wait = if first {
                    Duration::from_secs(10)
                } else {
                    Duration::from_millis(30)
                };
                match pgwire::read_msg_within(&mut self.be().s, wait)? {
                    Some(m) => m,
                    None => return Ok((b'T', failed)),
                }
            } else {
                pgwire::read_msg(&mut self.be().s)?
            };
            first = false;
            let (ty, mut body) = msg;
            match ty {
                b'Z' => return Ok((body.first().copied().unwrap_or(b'T'), failed)),
                b'C' => {
                    let p = pending.pop_front();
                    let tag = pgwire::cstr(&body).0;
                    if let Some(p) = p {
                        if let Some(tx) = p.tx {
                            let t = match tx {
                                TxControl::Begin => "BEGIN",
                                TxControl::Commit => "COMMIT",
                                TxControl::Rollback => "ROLLBACK",
                            };
                            // A ROLLBACK here leaves its (now empty) savepoint behind; it is harmless
                            // and goes away when the draft is committed or rolled back.
                            match tx {
                                TxControl::Begin if !self.in_tx => self.tx_mark = Some(self.mark()),
                                TxControl::Rollback => {
                                    let m = self.tx_mark.take();
                                    self.forget_since(m)
                                }
                                _ => {}
                            }
                            if tx == TxControl::Commit {
                                self.tx_mark = None;
                            }
                            self.in_tx = tx == TxControl::Begin;
                            body.clear();
                            pgwire::put_cstr(&mut body, t);
                        } else if pgwire::is_write(&p.sql) {
                            self.record(&p.sql, &tag, None);
                        }
                    }
                }
                b'I' => {
                    pending.pop_front();
                }
                b'E' => {
                    failed = true;
                    if let Some(why) = self.refused_why.take() {
                        if pgwire::error_text(&body).contains("SidGuard refused this") {
                            body = pgwire::error_body(
                                "42501",
                                &format!("SidGuard refused this statement: {why}"),
                            );
                        }
                    }
                    if let Some(p) = pending.pop_front() {
                        if pgwire::is_write(&p.sql) {
                            self.record(&p.sql, "", Some(pgwire::error_text(&body)));
                        }
                    }
                    pending.clear();
                }
                b'G' => {
                    // COPY FROM STDIN: pass the client's data through until it's done.
                    self.send(ty, &body)?;
                    loop {
                        let (cty, cbody) = pgwire::read_msg(&mut self.s)?;
                        pgwire::write_msg(&mut self.be().s, cty, &cbody)?;
                        if cty == b'c' || cty == b'f' {
                            break;
                        }
                    }
                    continue;
                }
                _ => {}
            }
            self.send(ty, &body)?;
        }
    }

    fn record(&self, sql: &str, tag: &str, error: Option<String>) {
        let short: String = sql
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(200)
            .collect();
        let summary = match &error {
            Some(e) => format!("{}: failed: {short} ({e})", self.sh.name),
            None => format!("{}: {tag}: {short}", self.sh.name),
        };
        self.sh.session.record(
            "sql",
            summary,
            serde_json::json!({ "database": self.sh.name, "sql": sql, "tag": tag, "error": error }),
        );
        self.sh.statements.lock().unwrap().push(Statement {
            sql: sql.to_string(),
            tag: tag.to_string(),
            error,
        });
    }
}
