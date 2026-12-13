//! Outside calls. Each `[[service]]` gets a local proxy the agent reaches through an environment
//! variable: every call is recorded, rules can refuse it, ask a human, or hold it until the
//! session is applied, and AI providers' token counts are priced against the session's limit.
//! With `[network] proxy = true`, a forward proxy also records every host the agent contacts.

use crate::config::{Ai, Budget, Hold, Service};
use crate::http::{self, Request};
use crate::policy::{self, Action, On, Policy};
use crate::session::{self, Session};
use crate::spend::{self, Meter, Spend};
use anyhow::{Context, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A call waiting for the session to be applied.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeldCall {
    pub n: usize,
    pub at: String,
    pub service: String,
    pub method: String,
    pub url: String,
    /// "held", "sent: 200", "failed: ..." or "dropped"
    pub status: String,
    /// A readable start of the body.
    pub summary: String,
    /// Kept only until the session is decided (they can hold credentials).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body_b64: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HostStat {
    pub connections: u64,
    pub refused: u64,
}

struct Shared {
    session: Session,
    policy: Arc<Policy>,
    budget: Budget,
    spend: Mutex<Spend>,
    held: Mutex<Vec<HeldCall>>,
    hosts: Mutex<BTreeMap<String, HostStat>>,
    agent: ureq::Agent,
    stopping: AtomicBool,
}

pub struct Gateway {
    shared: Arc<Shared>,
    /// Variables to give the agent.
    pub envs: Vec<(String, String)>,
    pub described: Vec<String>,
}

pub fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(Duration::from_secs(30))
        .timeout_read(Duration::from_secs(900))
        .build()
}

fn bind() -> Result<(TcpListener, String)> {
    let l = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://127.0.0.1:{}", l.local_addr()?.port());
    Ok((l, url))
}

impl Gateway {
    pub fn start(
        session: &Session,
        services: &[Service],
        budget: &Budget,
        network: bool,
        policy: Arc<Policy>,
    ) -> Result<Gateway> {
        let shared = Arc::new(Shared {
            session: session.clone(),
            policy,
            budget: budget.clone(),
            spend: Mutex::new(Spend {
                limit_usd: budget.max_usd,
                ..Default::default()
            }),
            held: Mutex::new(vec![]),
            hosts: Mutex::new(BTreeMap::new()),
            agent: agent(),
            stopping: AtomicBool::new(false),
        });
        let mut g = Gateway {
            shared: shared.clone(),
            envs: vec![],
            described: vec![],
        };
        for svc in services {
            let (l, url) = bind().with_context(|| format!("service `{}`", svc.name))?;
            let value = svc
                .env_value
                .as_deref()
                .unwrap_or("{url}")
                .replace("{url}", &url);
            g.envs.push((svc.env.clone(), value));
            g.described.push(svc.name.clone());
            let sh = shared.clone();
            let svc = svc.clone();
            std::thread::spawn(move || accept(l, sh, move |sh, c| service_conn(sh, &svc, c)));
        }
        if network {
            let (l, url) = bind().context("network proxy")?;
            for k in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
                g.envs.push((k.into(), url.clone()));
            }
            let mut no = String::from("localhost,127.0.0.1,::1");
            if let Ok(old) = std::env::var("NO_PROXY").or_else(|_| std::env::var("no_proxy")) {
                if !old.is_empty() {
                    no = format!("{old},{no}");
                }
            }
            g.envs.push(("NO_PROXY".into(), no.clone()));
            g.envs.push(("no_proxy".into(), no));
            // Newer Node versions only use the variables when asked to.
            g.envs.push(("NODE_USE_ENV_PROXY".into(), "1".into()));
            g.described.push("network".into());
            let sh = shared.clone();
            std::thread::spawn(move || accept(l, sh, forward_conn));
        }
        save(
            &session.dir.join("spend.json"),
            &*shared.spend.lock().unwrap(),
        );
        Ok(g)
    }

    /// Stop taking calls and save what was seen.
    pub fn stop(&self) {
        self.shared.stopping.store(true, Ordering::SeqCst);
        save(
            &self.shared.session.dir.join("network.json"),
            &*self.shared.hosts.lock().unwrap(),
        );
    }
}

fn save<T: Serialize>(path: &std::path::Path, v: &T) {
    if let Ok(t) = serde_json::to_string_pretty(v) {
        let _ = session::write_atomic(path, t.as_bytes());
    }
}

fn accept(
    l: TcpListener,
    sh: Arc<Shared>,
    handle: impl Fn(&Shared, TcpStream) + Send + Sync + 'static,
) {
    let handle = Arc::new(handle);
    for c in l.incoming().flatten() {
        if sh.stopping.load(Ordering::SeqCst) {
            let _ = c.shutdown(Shutdown::Both);
            continue;
        }
        let sh = sh.clone();
        let h = handle.clone();
        std::thread::spawn(move || h(&sh, c));
    }
}

fn is_write(method: &str) -> bool {
    matches!(
        method.to_ascii_uppercase().as_str(),
        "POST" | "PUT" | "PATCH" | "DELETE"
    )
}

fn summary(body: &[u8]) -> String {
    if body.is_empty() {
        return String::new();
    }
    let text = match serde_json::from_slice::<serde_json::Value>(body) {
        Ok(v) => v.to_string(),
        Err(_) => String::from_utf8_lossy(body).into_owned(),
    };
    policy::short(&text.chars().take(400).collect::<String>())
}

/// Decide what happens to a call: (action, reason). `None` reason means no rule spoke.
fn verdict(sh: &Shared, on: On, text: &str, default_hold: bool) -> (Action, String) {
    match sh.policy.check(on, text) {
        Some(v) => (v.action, v.why),
        None if default_hold => (
            Action::Hold,
            "this service holds calls that change things".into(),
        ),
        None => (Action::Allow, String::new()),
    }
}

/// Settle "ask" by asking; returns allow or deny.
fn settle(sh: &Shared, on: On, text: &str, a: Action, why: &str) -> Action {
    if a == Action::Ask {
        if policy::ask(&sh.session, on, text, why, sh.policy.ask_timeout) {
            Action::Allow
        } else {
            Action::Deny
        }
    } else {
        a
    }
}

fn refuse(c: &mut TcpStream, ai: Option<Ai>, status: u16, msg: &str) {
    let body = match ai {
        Some(ai) => spend::refusal(ai, msg),
        None => serde_json::json!({ "error": { "type": "sidguard_refused", "message": msg } }),
    };
    let _ = http::json(c, status, &body);
}

fn service_conn(sh: &Shared, svc: &Service, mut c: TcpStream) {
    let Ok((req, _)) = http::read_request(&c) else {
        return;
    };
    let base = svc.url.trim_end_matches('/');
    let url = format!("{base}{}", req.target);
    let host = url::Url::parse(base)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default();
    let text = format!("{} {host}{}", req.method, req.path());

    if svc.ai.is_some() {
        let mut sp = sh.spend.lock().unwrap();
        if sp.over_limit() {
            sp.refused_calls += 1;
            let msg = format!(
                "SidGuard: this session reached its AI spending limit of {}. Ask the person running SidGuard to raise budget.max_usd.",
                spend::usd(sp.limit_usd.unwrap_or(0.0))
            );
            save(&sh.session.dir.join("spend.json"), &*sp);
            drop(sp);
            sh.session.record(
                "deny",
                format!("AI call refused: spending limit reached ({text})"),
                serde_json::Value::Null,
            );
            refuse(&mut c, svc.ai, 429, &msg);
            return;
        }
    }

    let default_hold = svc.ai.is_none()
        && match svc.hold {
            Hold::None => false,
            Hold::Writes => is_write(&req.method),
            Hold::All => true,
        };
    let (a, why) = verdict(sh, On::Http, &text, default_hold);
    match settle(sh, On::Http, &text, a, &why) {
        Action::Deny => {
            sh.session.record(
                "deny",
                format!("refused {text}: {why}"),
                serde_json::json!({ "service": svc.name }),
            );
            refuse(
                &mut c,
                svc.ai,
                403,
                &format!("SidGuard refused this call: {why}"),
            );
        }
        Action::Hold => {
            let n = {
                let mut held = sh.held.lock().unwrap();
                let n = held.len() + 1;
                held.push(HeldCall {
                    n,
                    at: session::now(),
                    service: svc.name.clone(),
                    method: req.method.clone(),
                    url: url.clone(),
                    status: "held".into(),
                    summary: summary(&req.body),
                    headers: req
                        .headers
                        .iter()
                        .filter(|(k, _)| !http::hop_by_hop(k))
                        .cloned()
                        .collect(),
                    body_b64: base64::engine::general_purpose::STANDARD.encode(&req.body),
                });
                save(&sh.session.dir.join("held.json"), &*held);
                n
            };
            sh.session.record(
                "hold",
                format!("held {text} (call {n}): sent only if you apply"),
                serde_json::json!({ "service": svc.name, "n": n }),
            );
            let body = svc.held_body.clone().unwrap_or_else(|| {
                serde_json::json!({
                    "sidguard": "held",
                    "message": "SidGuard held this call for review. It will be sent if the session is applied."
                })
                .to_string()
            });
            let _ = http::respond(&mut c, svc.held_status, "application/json", body.as_bytes());
        }
        _ => forward(sh, &mut c, &req, &url, &text, svc.ai, &svc.name),
    }
}

/// Send the call on and stream the answer back, counting tokens for AI services.
fn forward(
    sh: &Shared,
    c: &mut TcpStream,
    req: &Request,
    url: &str,
    text: &str,
    ai: Option<Ai>,
    service: &str,
) {
    let mut r = sh.agent.request(&req.method, url);
    for (k, v) in &req.headers {
        if http::hop_by_hop(k) || (ai.is_some() && k.eq_ignore_ascii_case("accept-encoding")) {
            continue;
        }
        r = r.set(k, v);
    }
    let res = if req.body.is_empty() && !is_write(&req.method) {
        r.call()
    } else {
        r.send_bytes(&req.body)
    };
    let resp = match res {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        Err(e) => {
            sh.session.record(
                "http",
                format!("{text} → failed: {e}"),
                serde_json::Value::Null,
            );
            refuse(
                c,
                ai,
                502,
                &format!("SidGuard couldn't reach the service: {e}"),
            );
            return;
        }
    };
    let status = resp.status();
    let mut headers = vec![];
    for name in resp.headers_names() {
        if http::hop_by_hop(&name) {
            continue;
        }
        for v in resp.all(&name) {
            headers.push((name.clone(), v.to_string()));
        }
    }
    let ctype = resp.content_type().to_string();
    let mut meter = ai.map(|_| Meter::new(&ctype));
    if http::write_head(c, status, &headers).is_err() {
        return;
    }
    let mut body = resp.into_reader();
    let mut buf = vec![0u8; 16 << 10];
    loop {
        match body.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if let Some(m) = meter.as_mut() {
                    m.feed(&buf[..n]);
                }
                if c.write_all(&buf[..n]).and_then(|_| c.flush()).is_err() {
                    break;
                }
            }
        }
    }
    // Count the cost before the client sees the reply end (the connection closing), so its
    // next call is checked against an up-to-date total.
    match meter {
        Some(mut m) => {
            m.finish();
            account(sh, &m, text, status, service);
        }
        None => sh.session.record(
            "http",
            format!("{text} → {status}"),
            serde_json::json!({ "service": service }),
        ),
    }
    let _ = c.shutdown(Shutdown::Write);
}

fn account(sh: &Shared, m: &Meter, text: &str, status: u16, service: &str) {
    let model = m.model.clone().unwrap_or_else(|| "unknown model".into());
    if !m.seen {
        sh.session.record(
            "http",
            format!("{text} → {status}"),
            serde_json::json!({ "service": service }),
        );
        return;
    }
    let price = spend::price(&model, &sh.budget.prices);
    let cost = price.as_ref().map(|p| spend::cost(&m.usage, p));
    let mut sp = sh.spend.lock().unwrap();
    sp.calls += 1;
    let e = sp.by_model.entry(model.clone()).or_default();
    e.calls += 1;
    e.usage.input += m.usage.input;
    e.usage.output += m.usage.output;
    e.usage.cache_read += m.usage.cache_read;
    e.usage.cache_write += m.usage.cache_write;
    match cost {
        Some(c) => {
            e.usd += c;
            sp.usd += c;
        }
        None => sp.unpriced_calls += 1,
    }
    let warn = match sp.limit_usd {
        Some(l) if !sp.warned && sp.usd >= l * sh.budget.warn_at => {
            sp.warned = true;
            Some(format!(
                "AI spending reached {} of the {} limit",
                spend::usd(sp.usd),
                spend::usd(l)
            ))
        }
        _ => None,
    };
    let total = sp.usd;
    save(&sh.session.dir.join("spend.json"), &*sp);
    drop(sp);
    let cost_text = cost.map_or("no known price".into(), spend::usd);
    sh.session.record(
        "ai",
        format!(
            "{model}: {} in, {} out → {cost_text} (session {})",
            spend::thousands(m.usage.input + m.usage.cache_read + m.usage.cache_write),
            spend::thousands(m.usage.output),
            spend::usd(total)
        ),
        serde_json::json!({ "service": service, "model": model, "usage": m.usage, "usd": cost, "status": status }),
    );
    if let Some(w) = warn {
        sh.session.record("note", w, serde_json::Value::Null);
    }
}

fn note_host(sh: &Shared, host: &str, refused: bool) {
    let first = {
        let mut hosts = sh.hosts.lock().unwrap();
        let e = hosts.entry(host.to_string()).or_default();
        let first = e.connections + e.refused == 0;
        if refused {
            e.refused += 1;
        } else {
            e.connections += 1;
        }
        if first {
            save(&sh.session.dir.join("network.json"), &*hosts);
        }
        first
    };
    if first && !refused {
        sh.session
            .record("net", format!("contacted {host}"), serde_json::Value::Null);
    }
}

fn forward_conn(sh: &Shared, mut c: TcpStream) {
    let Ok((req, mut rest)) = http::read_request(&c) else {
        return;
    };
    let (host, port) = if req.method.eq_ignore_ascii_case("CONNECT") {
        let (h, p) = req.target.rsplit_once(':').unwrap_or((&req.target, "443"));
        (
            h.trim_matches(['[', ']']).to_string(),
            p.parse().unwrap_or(443),
        )
    } else {
        match url::Url::parse(&req.target) {
            Ok(u) => (
                u.host_str().unwrap_or("").to_string(),
                u.port_or_known_default().unwrap_or(80),
            ),
            Err(_) => {
                let _ = http::respond(
                    &mut c,
                    400,
                    "text/plain",
                    b"SidGuard proxy: expected an absolute URL",
                );
                return;
            }
        }
    };
    let host_l = host.to_ascii_lowercase();
    let (a, why) = verdict(sh, On::Host, &host_l, false);
    if settle(sh, On::Host, &host_l, a, &why) == Action::Deny {
        note_host(sh, &host_l, true);
        sh.session.record(
            "deny",
            format!("refused connection to {host_l}: {why}"),
            serde_json::Value::Null,
        );
        let _ = http::respond(
            &mut c,
            403,
            "text/plain",
            format!("SidGuard refused the connection to {host_l}: {why}").as_bytes(),
        );
        return;
    }
    note_host(sh, &host_l, false);
    if !req.method.eq_ignore_ascii_case("CONNECT") {
        // Plain http:// through the proxy: pass it on, recorded like a service call.
        let text = format!(
            "{} {host_l}{}",
            req.method,
            url::Url::parse(&req.target)
                .map(|u| u.path().to_string())
                .unwrap_or_default()
        );
        forward(
            sh,
            &mut c,
            &req,
            &req.target.clone(),
            &text,
            None,
            "network",
        );
        return;
    }
    let up = (host.as_str(), port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut a| a.next())
        .and_then(|a| TcpStream::connect_timeout(&a, Duration::from_secs(30)).ok());
    let Some(mut up) = up else {
        let _ = http::respond(
            &mut c,
            502,
            "text/plain",
            b"SidGuard proxy: couldn't connect",
        );
        return;
    };
    if c.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .is_err()
    {
        return;
    }
    let mut up2 = match up.try_clone() {
        Ok(u) => u,
        Err(_) => return,
    };
    let mut c2 = match c.try_clone() {
        Ok(x) => x,
        Err(_) => return,
    };
    let t = std::thread::spawn(move || {
        let _ = std::io::copy(&mut up2, &mut c2);
        let _ = c2.shutdown(Shutdown::Write);
    });
    // `rest` still holds anything the client sent right after the CONNECT line.
    let _ = std::io::copy(&mut rest, &mut up);
    let _ = up.shutdown(Shutdown::Write);
    let _ = t.join();
}

// ---------------------------------------------------------------------------------------------
// After the session: held calls are sent on apply and dropped on discard.

pub fn load_held(s: &Session) -> Vec<HeldCall> {
    std::fs::read_to_string(s.dir.join("held.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_held(s: &Session, v: &[HeldCall]) -> Result<()> {
    session::write_atomic(
        &s.dir.join("held.json"),
        serde_json::to_string_pretty(v)?.as_bytes(),
    )
}

/// Send held calls in the order they were made. Returns a line per call.
pub fn send_held(s: &Session) -> Result<Vec<String>> {
    let mut held = load_held(s);
    let agent = agent();
    let mut lines = vec![];
    for i in 0..held.len() {
        if held[i].status != "held" {
            continue;
        }
        let h = &mut held[i];
        let body = base64::engine::general_purpose::STANDARD
            .decode(&h.body_b64)
            .unwrap_or_default();
        let mut r = agent.request(&h.method, &h.url);
        for (k, v) in &h.headers {
            r = r.set(k, v);
        }
        let res = if body.is_empty() && !is_write(&h.method) {
            r.call()
        } else {
            r.send_bytes(&body)
        };
        h.status = match res {
            Ok(r) | Err(ureq::Error::Status(_, r)) => format!("sent: {}", r.status()),
            Err(e) => format!("failed: {e}"),
        };
        h.headers.clear();
        h.body_b64.clear();
        s.record(
            "http",
            format!("held call {} {} {}: {}", h.n, h.method, h.url, h.status),
            serde_json::Value::Null,
        );
        lines.push(format!(
            "{} {} {}: {}",
            h.service, h.method, h.url, h.status
        ));
        // Save after each call, so a crash can't send one twice.
        save_held(s, &held)?;
    }
    Ok(lines)
}

/// Drop held calls (and the credentials they carried).
pub fn drop_held(s: &Session) -> Result<usize> {
    let mut held = load_held(s);
    let mut n = 0;
    for h in held.iter_mut() {
        if h.status == "held" {
            h.status = "dropped".into();
            n += 1;
        }
        h.headers.clear();
        h.body_b64.clear();
    }
    if !held.is_empty() {
        save_held(s, &held)?;
    }
    Ok(n)
}

pub fn load_spend(s: &Session) -> Option<Spend> {
    let t = std::fs::read_to_string(s.dir.join("spend.json")).ok()?;
    serde_json::from_str(&t).ok()
}

pub fn load_hosts(s: &Session) -> BTreeMap<String, HostStat> {
    std::fs::read_to_string(s.dir.join("network.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}
