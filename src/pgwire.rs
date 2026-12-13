//! Just enough of the Postgres wire protocol (v3) for SidGuard's draft proxy:
//! message framing, logging in to the real server (password, MD5 and SCRAM-SHA-256),
//! and splitting and classifying SQL.

use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

pub type Msg = (u8, Vec<u8>);

pub fn read_msg(s: &mut impl Read) -> std::io::Result<Msg> {
    let mut head = [0u8; 5];
    s.read_exact(&mut head)?;
    read_rest(s, head)
}

fn read_rest(s: &mut impl Read, head: [u8; 5]) -> std::io::Result<Msg> {
    let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if !(4..=1 << 30).contains(&len) {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "bad message length",
        ));
    }
    let mut body = vec![0u8; len - 4];
    s.read_exact(&mut body)?;
    Ok((head[0], body))
}

/// Read a message, but give up with `Ok(None)` if none starts within `wait`.
pub fn read_msg_within(s: &mut TcpStream, wait: Duration) -> std::io::Result<Option<Msg>> {
    s.set_read_timeout(Some(wait))?;
    let mut first = [0u8; 1];
    let r = s.read(&mut first);
    s.set_read_timeout(None)?;
    match r {
        Ok(0) => Err(ErrorKind::UnexpectedEof.into()),
        Ok(_) => {
            let mut rest = [0u8; 4];
            s.read_exact(&mut rest)?;
            Ok(Some(read_rest(
                s,
                [first[0], rest[0], rest[1], rest[2], rest[3]],
            )?))
        }
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn encode(ty: u8, body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(body.len() + 5);
    v.push(ty);
    v.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    v.extend_from_slice(body);
    v
}

pub fn write_msg(s: &mut impl Write, ty: u8, body: &[u8]) -> std::io::Result<()> {
    s.write_all(&encode(ty, body))
}

/// The startup packet has no type byte.
pub fn read_startup(s: &mut impl Read) -> std::io::Result<(u32, Vec<u8>)> {
    let mut len = [0u8; 4];
    s.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if !(8..=10_000).contains(&len) {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "bad startup length",
        ));
    }
    let mut body = vec![0u8; len - 4];
    s.read_exact(&mut body)?;
    let code = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
    Ok((code, body[4..].to_vec()))
}

pub fn cstr(b: &[u8]) -> (String, &[u8]) {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    (
        String::from_utf8_lossy(&b[..end]).into_owned(),
        b.get(end + 1..).unwrap_or(&[]),
    )
}

pub fn put_cstr(v: &mut Vec<u8>, s: &str) {
    v.extend_from_slice(s.as_bytes());
    v.push(0);
}

/// Fields of an ErrorResponse or NoticeResponse, e.g. ('M', "relation does not exist").
pub fn fields(body: &[u8]) -> Vec<(u8, String)> {
    let mut out = vec![];
    let mut b = body;
    while let Some((&code, rest)) = b.split_first() {
        if code == 0 {
            break;
        }
        let (s, r) = cstr(rest);
        out.push((code, s));
        b = r;
    }
    out
}

pub fn error_text(body: &[u8]) -> String {
    let f = fields(body);
    let get = |c: u8| {
        f.iter()
            .find(|x| x.0 == c)
            .map(|x| x.1.clone())
            .unwrap_or_default()
    };
    format!("{}: {}", get(b'S'), get(b'M'))
}

pub fn error_body(code: &str, msg: &str) -> Vec<u8> {
    let mut v = vec![];
    for (c, s) in [(b'S', "ERROR"), (b'V', "ERROR"), (b'C', code), (b'M', msg)] {
        v.push(c);
        put_cstr(&mut v, s);
    }
    v.push(0);
    v
}

pub struct Target {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub database: String,
}

pub fn parse_url(u: &str) -> Result<Target> {
    let url = url::Url::parse(u)
        .with_context(|| "the Postgres `url` in sidguard.toml is not a valid URL")?;
    if !matches!(url.scheme(), "postgres" | "postgresql") {
        bail!(
            "the Postgres `url` must start with postgres:// (got {}://)",
            url.scheme()
        );
    }
    for (k, v) in url.query_pairs() {
        if k == "sslmode" && matches!(v.as_ref(), "require" | "verify-ca" | "verify-full") {
            bail!("sslmode={v}: SidGuard can't use TLS to the database yet. Point it at a local or development database.");
        }
    }
    let dec = |s: &str| {
        url::form_urlencoded::parse(format!("x={s}").as_bytes())
            .next()
            .map(|p| p.1.into_owned())
            .unwrap_or_default()
    };
    let user = if url.username().is_empty() {
        "postgres".to_string()
    } else {
        dec(url.username())
    };
    let database = url.path().trim_start_matches('/');
    Ok(Target {
        host: url
            .host_str()
            .unwrap_or("localhost")
            .trim_matches(['[', ']'])
            .to_string(),
        port: url.port().unwrap_or(5432),
        password: url.password().map(dec).unwrap_or_default(),
        database: if database.is_empty() {
            user.clone()
        } else {
            dec(database)
        },
        user,
    })
}

/// A logged-in connection to the real server.
pub struct Conn {
    pub s: TcpStream,
    /// ParameterStatus messages from login, replayed to every client of the proxy.
    pub params: Vec<Vec<u8>>,
}

impl Conn {
    pub fn connect(t: &Target) -> Result<Conn> {
        let mut s = TcpStream::connect((t.host.as_str(), t.port))
            .with_context(|| format!("can't reach Postgres at {}:{}", t.host, t.port))?;
        s.set_nodelay(true).ok();
        let mut body = 196608u32.to_be_bytes().to_vec();
        for (k, v) in [
            ("user", t.user.as_str()),
            ("database", t.database.as_str()),
            ("application_name", "sidguard"),
            ("client_encoding", "UTF8"),
        ] {
            put_cstr(&mut body, k);
            put_cstr(&mut body, v);
        }
        body.push(0);
        let mut pkt = ((body.len() + 4) as u32).to_be_bytes().to_vec();
        pkt.extend(body);
        s.write_all(&pkt)?;

        let mut params = vec![];
        let mut scram: Option<Scram> = None;
        loop {
            let (ty, b) = read_msg(&mut s)?;
            match ty {
                b'R' => {
                    let code = u32::from_be_bytes(b[..4].try_into()?);
                    match code {
                        0 => {}
                        3 => {
                            let mut p = vec![];
                            put_cstr(&mut p, &t.password);
                            write_msg(&mut s, b'p', &p)?;
                        }
                        5 => {
                            let inner = hex::encode(md5::Md5::digest(format!("{}{}", t.password, t.user)));
                            let mut h = md5::Md5::new();
                            h.update(inner.as_bytes());
                            h.update(&b[4..8]);
                            let mut p = vec![];
                            put_cstr(&mut p, &format!("md5{}", hex::encode(h.finalize())));
                            write_msg(&mut s, b'p', &p)?;
                        }
                        10 => {
                            let mechs = String::from_utf8_lossy(&b[4..]).to_string();
                            if !mechs.split('\0').any(|m| m == "SCRAM-SHA-256") {
                                bail!("the server wants a login method SidGuard doesn't support ({})", mechs.replace('\0', " "));
                            }
                            let sc = Scram::new();
                            let first = sc.client_first();
                            let mut p = vec![];
                            put_cstr(&mut p, "SCRAM-SHA-256");
                            p.extend_from_slice(&(first.len() as i32).to_be_bytes());
                            p.extend_from_slice(first.as_bytes());
                            write_msg(&mut s, b'p', &p)?;
                            scram = Some(sc);
                        }
                        11 => {
                            let sc = scram.as_mut().ok_or_else(|| anyhow!("unexpected SCRAM message"))?;
                            let fin = sc.client_final(&String::from_utf8_lossy(&b[4..]), &t.password)?;
                            write_msg(&mut s, b'p', fin.as_bytes())?;
                        }
                        12 => {
                            let sc = scram.as_ref().ok_or_else(|| anyhow!("unexpected SCRAM message"))?;
                            sc.verify_server(&String::from_utf8_lossy(&b[4..]))?;
                        }
                        other => bail!("the server wants a login method SidGuard doesn't support (code {other})"),
                    }
                }
                b'S' => params.push(b),
                b'K' => {}
                b'E' => bail!("Postgres refused the login: {}", error_text(&b)),
                b'Z' => break,
                _ => {}
            }
        }
        Ok(Conn { s, params })
    }

    /// Run SQL with the simple protocol. Returns the command tags, or the server's error.
    pub fn simple(&mut self, sql: &str) -> Result<(Vec<String>, u8)> {
        let mut b = vec![];
        put_cstr(&mut b, sql);
        write_msg(&mut self.s, b'Q', &b)?;
        let mut tags = vec![];
        let mut err = None;
        loop {
            let (ty, body) = read_msg(&mut self.s)?;
            match ty {
                b'C' => tags.push(cstr(&body).0),
                b'E' => err = Some(error_text(&body)),
                b'Z' => {
                    let status = body.first().copied().unwrap_or(b'I');
                    return match err {
                        Some(e) => Err(anyhow!(e)),
                        None => Ok((tags, status)),
                    };
                }
                _ => {}
            }
        }
    }
}

struct Scram {
    nonce: String,
    first_bare: String,
    auth_message: String,
    server_key: Vec<u8>,
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut m = Hmac::<Sha256>::new_from_slice(key).expect("any key length");
    m.update(data);
    m.finalize().into_bytes().to_vec()
}

impl Scram {
    fn new() -> Scram {
        let mut r = [0u8; 18];
        getrandom::getrandom(&mut r).expect("random");
        let nonce = B64.encode(r);
        Scram {
            first_bare: format!("n=,r={nonce}"),
            nonce,
            auth_message: String::new(),
            server_key: vec![],
        }
    }
    fn client_first(&self) -> String {
        format!("n,,{}", self.first_bare)
    }
    fn client_final(&mut self, server_first: &str, password: &str) -> Result<String> {
        let get = |k: &str| {
            server_first
                .split(',')
                .find_map(|p| p.strip_prefix(k))
                .map(String::from)
        };
        let r = get("r=").ok_or_else(|| anyhow!("bad SCRAM reply"))?;
        if !r.starts_with(&self.nonce) {
            bail!("SCRAM nonce mismatch");
        }
        let salt = B64.decode(get("s=").ok_or_else(|| anyhow!("bad SCRAM reply"))?)?;
        let iters: u32 = get("i=")
            .ok_or_else(|| anyhow!("bad SCRAM reply"))?
            .parse()?;
        // PBKDF2-HMAC-SHA256 with one block.
        let mut u = hmac(
            password.as_bytes(),
            &[salt.as_slice(), &1u32.to_be_bytes()].concat(),
        );
        let mut salted = u.clone();
        for _ in 1..iters {
            u = hmac(password.as_bytes(), &u);
            salted.iter_mut().zip(&u).for_each(|(a, b)| *a ^= b);
        }
        let client_key = hmac(&salted, b"Client Key");
        let stored = Sha256::digest(&client_key);
        let without_proof = format!("c=biws,r={r}");
        self.auth_message = format!("{},{},{}", self.first_bare, server_first, without_proof);
        let sig = hmac(&stored, self.auth_message.as_bytes());
        let proof: Vec<u8> = client_key.iter().zip(&sig).map(|(a, b)| a ^ b).collect();
        self.server_key = hmac(&salted, b"Server Key");
        Ok(format!("{without_proof},p={}", B64.encode(proof)))
    }
    fn verify_server(&self, server_final: &str) -> Result<()> {
        let v = server_final
            .strip_prefix("v=")
            .ok_or_else(|| anyhow!("Postgres refused the password"))?;
        if B64.decode(v.trim())? != hmac(&self.server_key, self.auth_message.as_bytes()) {
            bail!("the server's SCRAM signature didn't verify");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxControl {
    Begin,
    Commit,
    Rollback,
}

/// Is this statement BEGIN / COMMIT / ROLLBACK (and their spellings)?
pub fn tx_control(sql: &str) -> Option<TxControl> {
    let words: Vec<String> = strip_comments(sql)
        .split(|c: char| c.is_whitespace() || c == ';')
        .filter(|w| !w.is_empty())
        .take(3)
        .map(|w| w.to_ascii_uppercase())
        .collect();
    let w = |i: usize| words.get(i).map(String::as_str).unwrap_or("");
    match w(0) {
        "BEGIN"
            if !matches!(
                w(1),
                "" | "WORK" | "TRANSACTION" | "ISOLATION" | "READ" | "DEFERRABLE" | "NOT"
            ) =>
        {
            None
        }
        "BEGIN" => Some(TxControl::Begin),
        "START" if w(1) == "TRANSACTION" => Some(TxControl::Begin),
        "COMMIT" | "END" if w(1) != "PREPARED" => Some(TxControl::Commit),
        "ROLLBACK"
            if w(1) == "TO"
                || w(1) == "PREPARED"
                || (matches!(w(1), "WORK" | "TRANSACTION") && w(2) == "TO") =>
        {
            None
        }
        "ROLLBACK" | "ABORT" => Some(TxControl::Rollback),
        _ => None,
    }
}

fn strip_comments(sql: &str) -> String {
    split(sql).into_iter().next().unwrap_or_default()
}

/// Split a simple-query string into statements, respecting quotes, dollar quotes and comments.
/// Comments are dropped; empty statements are skipped.
pub fn split(sql: &str) -> Vec<String> {
    let c: Vec<char> = sql.chars().collect();
    let (mut out, mut cur) = (vec![], String::new());
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        if ch == '-' && c.get(i + 1) == Some(&'-') {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
            cur.push(' ');
            continue;
        }
        if ch == '/' && c.get(i + 1) == Some(&'*') {
            let mut depth = 0;
            while i < c.len() {
                if c[i] == '/' && c.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if c[i] == '*' && c.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            cur.push(' ');
            continue;
        }
        if ch == '\'' || ch == '"' {
            let escapes = ch == '\''
                && i > 0
                && matches!(c[i - 1], 'E' | 'e')
                && (i < 2 || !c[i - 2].is_alphanumeric());
            cur.push(ch);
            i += 1;
            while i < c.len() {
                cur.push(c[i]);
                if escapes && c[i] == '\\' && i + 1 < c.len() {
                    cur.push(c[i + 1]);
                    i += 2;
                    continue;
                }
                if c[i] == ch {
                    if c.get(i + 1) == Some(&ch) {
                        cur.push(ch);
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if ch == '$' && (i == 0 || !(c[i - 1].is_alphanumeric() || c[i - 1] == '_')) {
            if let Some(end) = c[i + 1..].iter().position(|&x| x == '$') {
                let tag: String = c[i..=i + 1 + end].iter().collect();
                if tag[1..tag.len() - 1]
                    .chars()
                    .all(|x| x.is_alphanumeric() || x == '_')
                {
                    let rest: String = c[i + tag.chars().count()..].iter().collect();
                    if let Some(close) = rest.find(&tag) {
                        let body: String = rest[..close].to_string();
                        cur.push_str(&tag);
                        cur.push_str(&body);
                        cur.push_str(&tag);
                        i += tag.chars().count() * 2 + body.chars().count();
                        continue;
                    }
                }
            }
        }
        if ch == ';' {
            if !cur.trim().is_empty() {
                out.push(cur.trim().to_string());
            }
            cur.clear();
            i += 1;
            continue;
        }
        cur.push(ch);
        i += 1;
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

/// Does this statement change data or schema (worth recording)?
pub fn is_write(sql: &str) -> bool {
    let first = strip_comments(sql)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    matches!(
        first.as_str(),
        "INSERT"
            | "UPDATE"
            | "DELETE"
            | "MERGE"
            | "UPSERT"
            | "COPY"
            | "CREATE"
            | "ALTER"
            | "DROP"
            | "TRUNCATE"
            | "GRANT"
            | "REVOKE"
            | "COMMENT"
            | "REINDEX"
            | "CLUSTER"
            | "REFRESH"
            | "WITH"
            | "DO"
            | "CALL"
            | "SECURITY"
            | "IMPORT"
    )
}

/// Pull "the table" out of a write statement, for the per-table summary.
pub fn table_of(sql: &str) -> Option<String> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(
            r#"(?is)^\s*(?:with\b.*?\)\s*)?(?:insert\s+into|update(?:\s+only)?|delete\s+from(?:\s+only)?|merge\s+into|truncate(?:\s+table)?(?:\s+only)?|copy|(?:create|alter|drop)\s+(?:unlogged\s+|temp(?:orary)?\s+)?(?:table|index|view|materialized\s+view|sequence|schema|type|function|trigger)(?:\s+if\s+(?:not\s+)?exists)?(?:\s+concurrently)?)\s+((?:"[^"]+"|[\w$]+)(?:\.(?:"[^"]+"|[\w$]+))?)"#,
        )
        .unwrap()
    });
    re.captures(&strip_comments(sql))
        .map(|c| c[1].replace('"', ""))
}

/// Rows affected, from a command tag like "INSERT 0 3" or "DELETE 41".
pub fn tag_rows(tag: &str) -> Option<(String, u64)> {
    let mut p = tag.split_whitespace();
    let verb = p.next()?.to_string();
    let n = p.last()?.parse().ok()?;
    matches!(
        verb.as_str(),
        "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "COPY"
    )
    .then_some((verb, n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_and_classifies() {
        let s = split(
            "BEGIN; insert into t values ('a;b', $x$;$x$, E'it\\'s;'); -- c;\n/* ; */ COMMIT;;",
        );
        assert_eq!(s.len(), 3, "{s:?}");
        assert_eq!(tx_control(&s[0]), Some(TxControl::Begin));
        assert_eq!(tx_control(&s[1]), None);
        assert_eq!(tx_control(&s[2]), Some(TxControl::Commit));
        assert_eq!(
            tx_control("start transaction isolation level serializable"),
            Some(TxControl::Begin)
        );
        assert_eq!(tx_control("rollback to savepoint a"), None);
        assert_eq!(tx_control("ROLLBACK"), Some(TxControl::Rollback));
        assert_eq!(tx_control("end"), Some(TxControl::Commit));
        assert_eq!(tx_control("commit prepared 'x'"), None);
        assert_eq!(
            table_of("DELETE FROM public.users WHERE id = 1").as_deref(),
            Some("public.users")
        );
        assert_eq!(
            table_of("drop table if exists \"Orders\"").as_deref(),
            Some("Orders")
        );
        assert_eq!(
            table_of("insert into t(a) values (1)").as_deref(),
            Some("t")
        );
        assert_eq!(tag_rows("INSERT 0 3"), Some(("INSERT".into(), 3)));
        assert!(is_write("  update t set a=1") && !is_write("select 1"));
    }

    #[test]
    fn scram_matches_rfc7677_example() {
        // RFC 7677 section 3 test vector.
        let mut sc = Scram {
            nonce: "rOprNGfwEbeRWgbNEkqO".into(),
            first_bare: "n=user,r=rOprNGfwEbeRWgbNEkqO".into(),
            auth_message: String::new(),
            server_key: vec![],
        };
        let fin = sc
            .client_final("r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096", "pencil")
            .unwrap();
        assert_eq!(fin, "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=");
        sc.verify_server("v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=")
            .unwrap();
    }
}
