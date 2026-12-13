//! The local dashboard: sessions, a live timeline, AI spending, held calls, and questions from
//! "ask" rules with Allow / Deny buttons. It reads the session files, so it works the same
//! inside `sidguard run` and as `sidguard dashboard`.
//!
//! It listens on 127.0.0.1 only. Every request needs the random token from the URL and a local
//! Host header, and changes need a custom header, so other web pages can't drive it.

use crate::http::{self, Request};
use crate::session::{self, Session, Status};
use crate::{gateway, ops, policy, render};
use anyhow::Result;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const PAGE: &str = include_str!("dashboard.html");

pub struct Server {
    pub url: String,
}

/// Start serving in the background.
pub fn start(root: &Path, port: u16) -> Result<Server> {
    let l = TcpListener::bind(("127.0.0.1", port))?;
    let port = l.local_addr()?.port();
    let mut t = [0u8; 16];
    getrandom::getrandom(&mut t).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    let token = hex::encode(t);
    let url = format!("http://127.0.0.1:{port}/?t={token}");
    let root = root.to_path_buf();
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            let root = root.clone();
            let token = token.clone();
            std::thread::spawn(move || {
                let _ = handle(&root, &token, port, c);
            });
        }
    });
    Ok(Server { url })
}

pub fn open_browser(url: &str) {
    let r = if cfg!(windows) {
        std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn()
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(url).spawn()
    } else {
        std::process::Command::new("xdg-open").arg(url).spawn()
    };
    if r.is_err() {
        eprintln!("sidguard: open {url} in your browser");
    }
}

/// A session counts as live while its `run` keeps touching the `live` file.
pub fn is_live(dir: &Path) -> bool {
    std::fs::metadata(dir.join("live"))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|d| d < Duration::from_secs(10))
}

/// Touch `live` every two seconds until the returned guard is dropped.
pub struct Heartbeat {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    file: PathBuf,
}

pub fn heartbeat(s: &Session) -> Heartbeat {
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let file = s.dir.join("live");
    let (st, f) = (stop.clone(), file.clone());
    std::thread::spawn(move || {
        while !st.load(std::sync::atomic::Ordering::SeqCst) {
            let _ = std::fs::write(&f, std::process::id().to_string());
            std::thread::sleep(Duration::from_secs(2));
        }
    });
    Heartbeat { stop, file }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = std::fs::remove_file(&self.file);
    }
}

fn handle(root: &Path, token: &str, port: u16, mut c: TcpStream) -> std::io::Result<()> {
    c.set_read_timeout(Some(Duration::from_secs(30)))?;
    let (req, _) = http::read_request(&c)?;
    let host_ok = req
        .header("host")
        .is_some_and(|h| h == format!("127.0.0.1:{port}") || h == format!("localhost:{port}"));
    if !host_ok || req.query("t").as_deref() != Some(token) {
        return http::respond(
            &mut c,
            403,
            "text/plain",
            b"SidGuard: open the dashboard with the link it printed.",
        );
    }
    let id = req.query("id");
    match (req.method.as_str(), req.path()) {
        ("GET", "/") => http::respond(&mut c, 200, "text/html; charset=utf-8", PAGE.as_bytes()),
        ("GET", "/api/state") => http::json(&mut c, 200, &state(root, id.as_deref())),
        ("POST", path) => {
            if req.header("x-sidguard") != Some("1") {
                return http::respond(&mut c, 403, "text/plain", b"missing header");
            }
            let res = act(root, path, &req);
            match res {
                Ok(msg) => http::json(
                    &mut c,
                    200,
                    &serde_json::json!({ "ok": true, "message": msg }),
                ),
                Err(e) => http::json(
                    &mut c,
                    400,
                    &serde_json::json!({ "ok": false, "message": format!("{e:#}") }),
                ),
            }
        }
        _ => http::respond(&mut c, 404, "text/plain", b"not found"),
    }
}

fn act(root: &Path, path: &str, req: &Request) -> Result<String> {
    let id = req.query("id");
    let (s, meta) = Session::open(root, id.as_deref())?;
    match path {
        "/api/answer" => {
            let n: u32 = req.query("n").unwrap_or_default().parse()?;
            let allow = req.query("allow").as_deref() == Some("1");
            policy::answer(&s, n, allow)?;
            Ok(format!(
                "Question {n}: {}",
                if allow { "allowed" } else { "refused" }
            ))
        }
        "/api/apply" | "/api/discard" => {
            if is_live(&s.dir) {
                anyhow::bail!("This session is still open in the terminal. Decide there.");
            }
            let r = ops::load_review(&s)?;
            let d = if path == "/api/apply" {
                crate::tui::Decision::Apply
            } else {
                crate::tui::Decision::Discard
            };
            if meta.status != Status::Pending {
                anyhow::bail!("Session {} was already {}.", meta.id, meta.status.word());
            }
            crate::decide(&s, meta, &r, d, false)?;
            Ok(if path == "/api/apply" {
                "Applied.".into()
            } else {
                "Discarded.".into()
            })
        }
        _ => anyhow::bail!("unknown action"),
    }
}

fn state(root: &Path, id: Option<&str>) -> serde_json::Value {
    let list = session::list(root).unwrap_or_default();
    let sessions: Vec<serde_json::Value> = list
        .iter()
        .take(60)
        .map(|m| {
            let dir = session::store_dir(root).join("sessions").join(&m.id);
            serde_json::json!({
                "id": m.id,
                "command": m.command.join(" "),
                "status": m.status.word(),
                "started": m.started,
                "live": is_live(&dir),
                "questions": Session::open(root, Some(&m.id)).map(|(s, _)| policy::open_questions(&s).len()).unwrap_or(0),
            })
        })
        .collect();
    let chosen = id.map(str::to_string).or_else(|| {
        sessions
            .first()
            .and_then(|s| s["id"].as_str().map(str::to_string))
    });
    let detail = chosen
        .and_then(|id| Session::open(root, Some(&id)).ok())
        .map(|(s, meta)| detail(&s, &meta))
        .unwrap_or(serde_json::Value::Null);
    serde_json::json!({ "sessions": sessions, "session": detail })
}

fn detail(s: &Session, meta: &session::Meta) -> serde_json::Value {
    let events = s.events();
    let tail = events.len().saturating_sub(400);
    let mut held = gateway::load_held(s);
    for h in held.iter_mut() {
        h.headers.clear();
        h.body_b64.clear();
    }
    let review = ops::load_review(s).ok();
    let panes: Vec<serde_json::Value> = review
        .as_ref()
        .map(|r| {
            let mut v = vec![serde_json::json!({ "title": "Overview", "text": render::overview(r) })];
            if !r.files.is_empty() {
                v.push(serde_json::json!({ "title": format!("Files ({})", r.files.len()), "text": render::files_pane(&s.root, r, true) }));
            }
            for db in &r.databases {
                v.push(serde_json::json!({ "title": format!("Database {}", db.name), "text": render::db_pane(db) }));
            }
            if r.has_outside() {
                v.push(serde_json::json!({ "title": "Outside calls", "text": render::outside_pane(r) }));
            }
            v
        })
        .unwrap_or_default();
    let hosts: Vec<_> = gateway::load_hosts(s).into_iter().collect();
    serde_json::json!({
        "meta": meta,
        "status": meta.status.word(),
        "live": is_live(&s.dir),
        "events": &events[tail..],
        "questions": policy::questions(s),
        "now": policy::unix_now(),
        "spend": gateway::load_spend(s),
        "held": held,
        "hosts": hosts,
        "panes": panes,
        "headline": review.as_ref().map(|r| r.headline()),
    })
}
