mod config;
mod diff;
mod files;
mod ops;
mod pg;
mod pgwire;
mod render;
mod session;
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
    }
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
        let list = hooks
            .as_object_mut()
            .context("`hooks` must be an object")?
            .entry("PostToolUse")
            .or_insert(serde_json::json!([]));
        let arr = list
            .as_array_mut()
            .context("`hooks.PostToolUse` must be a list")?;
        if !arr.iter().any(|h| h.to_string().contains("sidguard hook")) {
            arr.push(entry);
            std::fs::write(&f, serde_json::to_string_pretty(&v)? + "\n")?;
            println!("Added a PostToolUse hook to {}: Claude Code's tool calls will show on the timeline.", f.display());
        } else {
            println!("Claude Code is already hooked up.");
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn hook() {
    // Never get in the agent's way: any problem here is silently ignored.
    let Some(s) = Session::from_env() else { return };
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
    let (s, mut meta) = Session::create(root, &command)?;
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
    let setup: Result<()> = (|| {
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
                    let p = pg::Proxy::start(db, &s)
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
