mod config;
mod dashboard;
mod diff;
mod files;
mod gateway;
mod http;
mod ops;
mod pg;
mod pgwire;
mod policy;
mod render;
mod session;
mod spend;
mod sqlite;
mod tui;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use config::{Config, Kind};
use session::{Session, Status};
use std::io::{IsTerminal, Read};
use std::process::{Command, ExitCode};

/// A control room for AI agents. Run an agent through SidGuard and its database changes are held
/// in a draft, its file edits are recorded, and you apply or discard everything at the end.
#[derive(Parser)]
#[command(name = "sidguard", version, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create sidguard.toml in this folder (and optionally hook up Claude Code).
    Init {
        /// Also add a hook so Claude Code's tool calls appear on the timeline.
        #[arg(long)]
        claude: bool,
    },
    /// Run an agent (or any command) inside a session, then review what it changed.
    Run {
        /// Decide without the review screen: apply, discard, or keep the session for later.
        #[arg(long, value_enum)]
        then: Option<Then>,
        /// The command to run, e.g. `sidguard run -- claude`
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        command: Vec<String>,
    },
    /// Show what a session changed (the latest pending one by default).
    Review {
        id: Option<String>,
        /// Print a plain-text report instead of opening the review screen.
        #[arg(long)]
        plain: bool,
        #[arg(long)]
        json: bool,
    },
    /// Keep a session's changes.
    Apply {
        id: Option<String>,
        /// Apply even if a database changed outside the session meanwhile.
        #[arg(long)]
        force: bool,
    },
    /// Throw a session's changes away and put files back.
    Discard { id: Option<String> },
    /// List sessions.
    Sessions {
        #[arg(long)]
        json: bool,
    },
    /// Show a session's timeline.
    Log {
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Open the dashboard: sessions, live timeline, AI spend, held calls and questions.
    Dashboard {
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// Don't open the browser.
        #[arg(long)]
        no_open: bool,
    },
    /// Allow something a rule asked about (the only open question, or question N).
    Allow { n: Option<u32> },
    /// Refuse something a rule asked about.
    Deny { n: Option<u32> },
    /// List the rules in force here: this project's, then the shared ones.
    Rules,
    /// Check text against the rules, for other agents' hooks.
    /// Exit code: 0 allow, 2 deny, 3 ask, 4 hold.
    Check {
        /// sql, command, file, tool, http or host
        on: String,
        text: String,
    },
    /// Record an agent hook event (reads JSON on stdin). Used by `init --claude`.
    #[command(hide = true)]
    Hook,
    /// Render the review screen to an HTML file (used for the README screenshots).
    #[command(hide = true)]
    Screenshot {
        id: Option<String>,
        #[arg(long, default_value_t = 0)]
        pane: usize,
        #[arg(long)]
        confirm: bool,
        #[arg(long, default_value_t = 110)]
        width: u16,
        #[arg(long, default_value_t = 34)]
        height: u16,
        #[arg(long)]
        out: std::path::PathBuf,
    },
}

#[derive(Clone, Copy, ValueEnum, PartialEq)]
enum Then {
    Apply,
    Discard,
    Keep,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match real_main(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("sidguard: {e:#}");
            ExitCode::from(2)
        }
    }
}

fn real_main(cli: Cli) -> Result<ExitCode> {
    let cwd = std::env::current_dir()?;
    let root = session::find_root(&cwd);
    match cli.cmd {
        Cmd::Init { claude } => init(&cwd, claude),
        Cmd::Run { then, command } => run(&root, then, command),
        Cmd::Review { id, plain, json } => {
            let (s, meta) = Session::open(&root, id.as_deref())?;
            let r = ops::load_review(&s)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&r)?);
            } else if plain || !interactive() {
                print!("{}", render::report(&s.root, &r));
            } else if meta.status == Status::Pending {
                let decision = tui::review(&s, &r, false)?;
                decide(&s, meta, &r, decision, false)?;
            } else {
                tui::review(&s, &r, true)?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Apply { id, force } => {
            let (s, mut meta) = Session::open(&root, id.as_deref())?;
            for line in ops::apply(&s, &mut meta, force)? {
                println!("  {line}");
            }
            println!("Applied session {}.", meta.id);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Discard { id } => {
            let (s, mut meta) = Session::open(&root, id.as_deref())?;
            let r = ops::load_review(&s)?;
            let problems = ops::discard(&s, &mut meta, &r)?;
            report_discard(&meta.id, problems);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Sessions { json } => {
            let list = session::list(&root)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&list)?);
            } else if list.is_empty() {
                println!("No sessions yet. Start one with `sidguard run -- <agent>`.");
            } else {
                for m in list {
                    println!("{}  {:<15} {}", m.id, m.status.word(), m.command.join(" "));
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Log { id, json } => {
            let (s, _) = Session::open(&root, id.as_deref())?;
            let ev = s.events();
            if json {
                println!("{}", serde_json::to_string_pretty(&ev)?);
            } else {
                for e in ev {
                    println!("{}  {:<5} {}", &e.at[11..19], e.kind, e.summary);
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Screenshot {
            id,
            pane,
            confirm,
            width,
            height,
            out,
        } => {
            let (s, _) = Session::open(&root, id.as_deref())?;
            let mut r = ops::load_review(&s)?;
            // Show the screen as it looks at decision time, before any note about the outcome.
            r.status = Status::Pending.word().into();
            r.notes.clear();
            std::fs::write(
                &out,
                tui::render_html(&s, &r, pane, confirm, width, height)?,
            )?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Hook => {
            hook();
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Dashboard { port, no_open } => {
            let srv = dashboard::start(&root, port)?;
            println!("SidGuard dashboard: {}", srv.url);
            println!("Press Ctrl+C to stop.");
            if !no_open {
                dashboard::open_browser(&srv.url);
            }
            loop {
                std::thread::sleep(std::time::Duration::from_secs(3600));
            }
        }
        Cmd::Allow { n } => answer(&root, n, true),
        Cmd::Deny { n } => answer(&root, n, false),
        Cmd::Rules => {
            let cfg = Config::load(&root)?;
            let pol = policy::Policy::load(&root, &cfg.rules, cfg.dashboard.ask_timeout_secs)?;
            let rules: Vec<_> = pol.rules().collect();
            if rules.is_empty() {
                println!(
                    "No rules. Add [[rule]] entries to {} or {}.",
                    config::FILE_NAME,
                    policy::shared_rules_path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "~/.sidguard/rules.toml".into())
                );
            }
            for (i, r) in rules.iter().enumerate() {
                println!("{:>2}. {:<50} {}", i + 1, r.describe(), r.source);
                if let Some(w) = &r.why {
                    println!("    {w}");
                }
            }
            for svc in &cfg.services {
                if svc.hold != config::Hold::None {
                    println!(
                        "    service `{}` holds {} calls when no rule decides",
                        svc.name,
                        if svc.hold == config::Hold::All {
                            "all"
                        } else {
                            "writing"
                        }
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Check { on, text } => {
            let on = policy::On::parse(&on)
                .context("`on` must be sql, command, file, tool, http or host")?;
            let cfg = Config::load(&root)?;
            let pol = policy::Policy::load(&root, &cfg.rules, cfg.dashboard.ask_timeout_secs)?;
            let v = pol.check(on, &text);
            let (word, code) = match v.as_ref().map(|v| v.action) {
                None | Some(policy::Action::Allow) => ("allow", 0),
                Some(policy::Action::Deny) => ("deny", 2),
                Some(policy::Action::Ask) => ("ask", 3),
                Some(policy::Action::Hold) => ("hold", 4),
            };
            println!(
                "{}",
                serde_json::json!({ "decision": word, "why": v.map(|v| v.why) })
            );
            Ok(ExitCode::from(code))
        }
    }
}

fn answer(root: &std::path::Path, n: Option<u32>, allow: bool) -> Result<ExitCode> {
    let live: Vec<_> = session::list(root)?
        .into_iter()
        .filter(|m| m.status == Status::Running)
        .filter_map(|m| Session::open(root, Some(&m.id)).ok())
        .collect();
    let open: Vec<(Session, policy::Question)> = live
        .into_iter()
        .flat_map(|(s, _)| {
            policy::open_questions(&s)
                .into_iter()
                .map(move |q| (s.clone(), q))
        })
        .collect();
    let pick = match n {
        Some(n) => open.into_iter().find(|(_, q)| q.n == n),
        None if open.len() == 1 => open.into_iter().next(),
        None if open.is_empty() => None,
        None => {
            println!("Several questions are waiting. Answer one by number:");
            for (_, q) in &open {
                println!(
                    "  {}. {}: {}  ({})",
                    q.n,
                    q.on.word(),
                    policy::short(&q.text),
                    q.why
                );
            }
            return Ok(ExitCode::from(1));
        }
    };
    let Some((s, q)) = pick else {
        println!("No question is waiting.");
        return Ok(ExitCode::from(1));
    };
    policy::answer(&s, q.n, allow)?;
    println!(
        "{} {}: {}",
        if allow { "Allowed" } else { "Refused" },
        q.on.word(),
        policy::short(&q.text)
    );
    Ok(ExitCode::SUCCESS)
}

fn interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

fn init(cwd: &std::path::Path, claude: bool) -> Result<ExitCode> {
    let p = cwd.join(config::FILE_NAME);
    if p.exists() {
        println!("{} already exists.", config::FILE_NAME);
    } else {
        std::fs::write(&p, config::TEMPLATE)?;
        println!("Created {}. List your databases there.", config::FILE_NAME);
    }
    session::ensure_store(cwd)?;
    if claude {
        let dir = cwd.join(".claude");
        std::fs::create_dir_all(&dir)?;
        let f = dir.join("settings.local.json");
        let mut v: serde_json::Value = match std::fs::read_to_string(&f) {
            Ok(t) => serde_json::from_str(&t)
                .with_context(|| format!("{} is not valid JSON", f.display()))?,
            Err(_) => serde_json::json!({}),
        };
        let entry = serde_json::json!({ "matcher": "*", "hooks": [{ "type": "command", "command": "sidguard hook" }] });
        let hooks = v
            .as_object_mut()
            .context("settings must be a JSON object")?
            .entry("hooks")
            .or_insert(serde_json::json!({}));
        let mut added = false;
        for event in ["PreToolUse", "PostToolUse"] {
            let list = hooks
                .as_object_mut()
                .context("`hooks` must be an object")?
                .entry(event)
                .or_insert(serde_json::json!([]));
            let arr = list
                .as_array_mut()
                .with_context(|| format!("`hooks.{event}` must be a list"))?;
            if !arr.iter().any(|h| h.to_string().contains("sidguard hook")) {
                arr.push(entry.clone());
                added = true;
            }
        }
        if added {
            std::fs::write(&f, serde_json::to_string_pretty(&v)? + "\n")?;
            println!("Added SidGuard hooks to {}: rules are checked before each tool call, and calls show on the timeline.", f.display());
        } else {
            println!("Claude Code is already hooked up.");
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Rules on a tool call the agent is about to make: the strictest verdict for its command, the
/// file it writes, and the tool's name.
fn pre_tool_verdict(v: &serde_json::Value) -> Option<policy::Verdict> {
    use policy::{Action, On};
    let cwd = v["cwd"]
        .as_str()
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::current_dir().ok())?;
    let root = session::find_root(&cwd);
    let cfg = Config::load(&root).ok()?;
    let pol = policy::Policy::load(&root, &cfg.rules, cfg.dashboard.ask_timeout_secs).ok()?;
    let tool = v["tool_name"].as_str().unwrap_or("");
    let ti = &v["tool_input"];
    let mut checks = vec![];
    if let Some(c) = ti["command"].as_str() {
        checks.push((On::Command, c.to_string()));
    }
    let writes = ["Write", "Edit", "MultiEdit", "NotebookEdit"];
    if writes.contains(&tool) {
        if let Some(f) = ti["file_path"].as_str().or(ti["notebook_path"].as_str()) {
            let p = std::path::Path::new(f);
            let rel = p.strip_prefix(&root).unwrap_or(p);
            checks.push((On::File, rel.to_string_lossy().replace('\\', "/")));
        }
    }
    checks.push((On::Tool, tool.to_string()));
    let verdicts: Vec<_> = checks
        .iter()
        .filter_map(|(on, t)| pol.check(*on, t))
        .collect();
    verdicts
        .iter()
        .find(|v| v.action == Action::Deny)
        .or_else(|| verdicts.iter().find(|v| v.action == Action::Ask))
        .cloned()
}

fn hook() {
    // Never get in the agent's way: any problem here is silently ignored.
    let mut input = String::new();
    if std::io::stdin()
        .take(4 << 20)
        .read_to_string(&mut input)
        .is_err()
    {
        return;
    }
    let v: serde_json::Value = serde_json::from_str(&input).unwrap_or(serde_json::Value::Null);
    let tool = v["tool_name"].as_str().unwrap_or("tool");
    if v["hook_event_name"] == "PreToolUse" {
        if let Some(verdict) = pre_tool_verdict(&v) {
            let decision = verdict.action.word();
            println!(
                "{}",
                serde_json::json!({ "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": decision,
                    "permissionDecisionReason": format!("SidGuard: {}", verdict.why),
                }})
            );
            if let Some(s) = Session::from_env() {
                let what = policy::short(
                    v["tool_input"]["command"]
                        .as_str()
                        .or(v["tool_input"]["file_path"].as_str())
                        .unwrap_or(tool),
                );
                let (kind, verb) = if decision == "deny" {
                    ("deny", "refused")
                } else {
                    ("ask", "asked you about")
                };
                s.record(
                    kind,
                    format!("{verb} {tool}: {what} ({})", verdict.why),
                    serde_json::Value::Null,
                );
            }
        }
        return;
    }
    let Some(s) = Session::from_env() else { return };
    let ti = &v["tool_input"];
    let detail = ti["command"]
        .as_str()
        .or(ti["file_path"].as_str())
        .or(ti["path"].as_str())
        .or(ti["url"].as_str())
        .or(ti["pattern"].as_str())
        .or(ti["description"].as_str())
        .unwrap_or("");
    let detail: String = detail
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect();
    let summary = if detail.is_empty() {
        tool.to_string()
    } else {
        format!("{tool}: {detail}")
    };
    let data = serde_json::json!({ "tool": tool, "input": ti, "event": v["hook_event_name"] });
    s.record("tool", summary, data);
}

fn spawn(
    command: &[String],
    envs: &[(String, String)],
    session_dir: &std::path::Path,
) -> Result<std::process::ExitStatus> {
    let build = |c: &mut Command| {
        c.envs(envs.iter().map(|(k, v)| (k, v)))
            .env(session::ENV_SESSION, session_dir);
    };
    let mut cmd = Command::new(&command[0]);
    cmd.args(&command[1..]);
    build(&mut cmd);
    match cmd.status() {
        Ok(s) => Ok(s),
        // On Windows, npm-installed agents are .cmd scripts that only cmd.exe can find.
        Err(e) if cfg!(windows) && e.kind() == std::io::ErrorKind::NotFound => {
            let mut cmd = Command::new("cmd");
            cmd.arg("/C").args(command);
            build(&mut cmd);
            cmd.status()
                .with_context(|| format!("can't run `{}`", command[0]))
        }
        Err(e) => Err(e).with_context(|| format!("can't run `{}`", command[0])),
    }
}

fn run(root: &std::path::Path, then: Option<Then>, command: Vec<String>) -> Result<ExitCode> {
    if std::env::var_os(session::ENV_SESSION).is_some() {
        bail!("already inside a SidGuard session; nested sessions aren't supported");
    }
    let cfg = Config::load(root)?;
    let pol = std::sync::Arc::new(policy::Policy::load(
        root,
        &cfg.rules,
        cfg.dashboard.ask_timeout_secs,
    )?);
    let (s, mut meta) = Session::create(root, &command)?;
    let _live = dashboard::heartbeat(&s);
    s.record(
        "start",
        format!("started `{}`", command.join(" ")),
        serde_json::Value::Null,
    );

    if cfg.files.watch {
        let m = files::snapshot(root, &cfg.files, &ops::skip_paths(root, &cfg))?;
        session::write_atomic(
            &s.dir.join("files.json"),
            serde_json::to_string(&m)?.as_bytes(),
        )?;
    }

    let mut envs = vec![];
    let mut drafts = vec![];
    let mut proxies = vec![];
    let mut gate = None;
    let setup: Result<()> = (|| {
        if !cfg.services.is_empty() || cfg.network.proxy {
            let g = gateway::Gateway::start(
                &s,
                &cfg.services,
                &cfg.budget,
                cfg.network.proxy,
                pol.clone(),
            )?;
            envs.extend(g.envs.iter().cloned());
            gate = Some(g);
        }
        for db in &cfg.databases {
            match db.kind {
                Kind::Sqlite => {
                    let d = sqlite::prepare(root, db, &s.db_dir(&db.name))
                        .with_context(|| format!("setting up database `{}`", db.name))?;
                    if let Some(kv) = sqlite::env_value(db, &d) {
                        envs.push(kv);
                    }
                    drafts.push(d);
                }
                Kind::Postgres => {
                    let p = pg::Proxy::start(db, &s, pol.clone())
                        .with_context(|| format!("setting up database `{}`", db.name))?;
                    if let Some(kv) = p.env_value(db) {
                        envs.push(kv);
                    }
                    proxies.push((db.name.clone(), p));
                }
            }
        }
        ops::save_drafts(&s, &drafts)
    })();
    if let Err(e) = setup {
        for (_, p) in proxies {
            let _ = p.finish(false);
        }
        meta.status = Status::Discarded;
        meta.notes.push(format!("setup failed: {e:#}"));
        s.save_meta(&meta)?;
        return Err(e);
    }

    eprintln!(
        "sidguard: session {} started. Databases held in a draft: {}.",
        meta.id,
        names(&cfg)
    );
    if let Some(g) = &gate {
        eprintln!(
            "sidguard: outside calls go through SidGuard: {}.",
            g.described.join(", ")
        );
    }
    if cfg.dashboard.enabled {
        match dashboard::start(root, 0) {
            Ok(srv) => {
                eprintln!("sidguard: dashboard {}", srv.url);
                let _ = std::fs::write(s.dir.join("dashboard.url"), &srv.url);
                if cfg.dashboard.open {
                    dashboard::open_browser(&srv.url);
                }
            }
            Err(e) => eprintln!("sidguard: dashboard didn't start: {e:#}"),
        }
    }
    let status = spawn(&command, &envs, &s.dir);
    let code = status.as_ref().ok().and_then(|st| st.code());
    match &status {
        Ok(_) => s.record(
            "exit",
            format!(
                "exited with code {}",
                code.map_or("?".into(), |c| c.to_string())
            ),
            serde_json::Value::Null,
        ),
        Err(e) => s.record(
            "exit",
            format!("couldn't start: {e:#}"),
            serde_json::Value::Null,
        ),
    }

    for (_, p) in proxies.iter_mut() {
        p.close_clients();
    }
    if let Some(g) = &gate {
        g.stop();
    }
    meta.ended = Some(session::now());
    meta.exit_code = code;
    meta.git_head_after = session::git_head(root);
    meta.status = Status::Pending;
    let pg_reviews = proxies.iter().map(|(_, p)| p.review()).collect();
    let review = ops::build(&s, &meta, &cfg, pg_reviews)?;
    s.save_meta(&meta)?;
    ops::save_review(&s, &review)?;
    if let Err(e) = status {
        for (_, p) in proxies {
            let _ = p.finish(false);
        }
        return Err(e);
    }

    let decision = match then {
        Some(Then::Apply) => tui::Decision::Apply,
        Some(Then::Discard) => tui::Decision::Discard,
        Some(Then::Keep) => tui::Decision::Later,
        None if review.is_empty() => {
            eprintln!("sidguard: nothing changed.");
            if let Some(sp) = review.spend.as_ref().filter(|s| s.calls > 0) {
                eprintln!("sidguard: AI spend {}.", sp.line());
            }
            tui::Decision::Discard
        }
        None if interactive() => tui::review(&s, &review, false)?,
        None => {
            print!("{}", render::report(root, &review));
            tui::Decision::Later
        }
    };

    // Postgres drafts live in this process, so they are settled now.
    let mut pg_failed = None;
    for (name, p) in proxies {
        let commit = decision == tui::Decision::Apply;
        match p.finish(commit) {
            Ok(()) => {
                let what = if commit { "committed" } else { "rolled back" };
                meta.notes
                    .push(format!("Postgres `{name}`: {what} when the session ended."));
                if !commit && decision == tui::Decision::Later {
                    eprintln!("sidguard: Postgres `{name}` can't wait for a later review, so its draft was rolled back.");
                }
            }
            Err(e) => {
                meta.notes.push(format!("Postgres `{name}`: {e:#}"));
                pg_failed = Some(format!("{name}: {e:#}"));
            }
        }
    }
    s.save_meta(&meta)?;
    decide(&s, meta, &review, decision, true)?;
    if let Some(e) = pg_failed {
        bail!("Postgres draft {e}");
    }
    Ok(ExitCode::from(code.unwrap_or(1).clamp(0, 255) as u8))
}

fn names(cfg: &Config) -> String {
    if cfg.databases.is_empty() {
        "none (add them to sidguard.toml)".into()
    } else {
        cfg.databases
            .iter()
            .map(|d| d.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn decide(
    s: &Session,
    mut meta: session::Meta,
    r: &diff::Review,
    d: tui::Decision,
    after_run: bool,
) -> Result<()> {
    let res = decide_inner(s, &mut meta, r, d, after_run);
    // Keep the saved review in step with what happened.
    let mut r2 = r.clone();
    r2.status = meta.status.word().into();
    r2.notes = meta.notes.clone();
    for db in r2.databases.iter_mut() {
        db.note = match (meta.status, db.kind.as_str()) {
            (Status::Applied, _) => Some("Applied: these changes are in the real database.".into()),
            (Status::Discarded, _) => {
                Some("Discarded: the real database was left as it was.".into())
            }
            _ => db.note.take(),
        };
    }
    let _ = ops::save_review(s, &r2);
    res
}

fn decide_inner(
    s: &Session,
    meta: &mut session::Meta,
    r: &diff::Review,
    d: tui::Decision,
    after_run: bool,
) -> Result<()> {
    match d {
        tui::Decision::Apply => {
            for line in ops::apply(s, meta, false)? {
                eprintln!("  {line}");
            }
            eprintln!("sidguard: applied session {}.", meta.id);
        }
        tui::Decision::Discard => {
            if r.is_empty() && after_run {
                meta.status = Status::Discarded;
                s.save_meta(meta)?;
            } else {
                let problems = ops::discard(s, meta, r)?;
                report_discard(&meta.id, problems);
            }
        }
        tui::Decision::Later => {
            eprintln!(
                "sidguard: session {} is waiting for review. Run `sidguard review`, `sidguard apply` or `sidguard discard`.",
                meta.id
            );
        }
    }
    Ok(())
}

fn report_discard(id: &str, problems: Vec<String>) {
    if problems.is_empty() {
        eprintln!("sidguard: discarded session {id}. Files and databases are back as they were.");
    } else {
        eprintln!("sidguard: discarded session {id}, but some things couldn't be put back:");
        for p in problems {
            eprintln!("  {p}");
        }
    }
}
