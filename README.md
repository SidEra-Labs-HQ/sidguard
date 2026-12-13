<p align="center">
  <img src="assets/logo-with-wordmark.svg" alt="SidGuard" width="320">
</p>

<p align="center">
  <strong>Let the agent work. Decide what stays.</strong><br>
  SidGuard holds an AI agent's database changes in a draft, records what it did, and lets you apply or discard the whole session at once.
</p>

<p align="center">
  <a href="https://github.com/SidEra-Labs-HQ/sidguard/actions/workflows/ci.yml"><img src="https://github.com/SidEra-Labs-HQ/sidguard/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT license"></a>
</p>

---

Agents delete production tables, run `terraform destroy`, and wipe folders. Undo for files exists. Undo for what an agent does to a **database** mostly doesn't, and that is where the expensive mistakes happen.

```console
$ sidguard run -- claude
```

Everything the agent does to your databases goes into a draft that nobody else sees. When it finishes, you get one screen with every change. Press `a` to keep it all, or `d` to throw it all away.

<p align="center">
  <img src="assets/review-postgres.png" alt="SidGuard's review screen showing an agent's Postgres changes: 24 rows updated, 41 deleted and a dropped table, all still held in a draft" width="860">
</p>

The agent above dropped a table it thought was unused. Until you apply, the real database still has it: other connections see nothing, and discard puts everything back. This includes `DROP TABLE`, because Postgres can roll back schema changes too.

## What it does

- **Postgres drafts.** The agent connects through a local proxy that runs everything inside one open transaction on your real server. Apply commits it, and discard rolls it back. The agent's own `BEGIN`, `COMMIT` and `ROLLBACK` still behave normally (they become savepoints). A failed statement doesn't lose the draft.
- **SQLite drafts.** The agent gets a private copy of the database. The review shows the exact rows that were added, changed and deleted, with before and after values. Apply refuses to overwrite the real file if someone else changed it meanwhile.
- **File recording.** Every file the agent touches is recorded, with diffs, and discard puts it back. This includes `.env`, even when it's gitignored.
- **A timeline.** Every statement, every file change, git commits made during the session, and Claude Code's tool calls (with `sidguard init --claude`).
- **Works with any agent or script.** Claude Code, Codex, Cursor's CLI, OpenClaw, a cron job or your own Python script. If it reads `DATABASE_URL`, SidGuard can hold its changes. No AI is needed: use it for any risky migration or one-off script.

<p align="center">
  <img src="assets/review-sqlite.png" alt="Row-level diff of a SQLite database: 300 rows deleted from hits, one price changed from 2000 to 2500 and one plan removed" width="860">
</p>

<p align="center">
  <img src="assets/review-files.png" alt="File changes with diffs: .env deleted, a new cleanup script, a price changed in pricing.py, with the discard confirmation open" width="860">
</p>

## Install

**macOS and Linux**

```sh
curl -fsSL https://raw.githubusercontent.com/SidEra-Labs-HQ/sidguard/main/scripts/install.sh | sh
```

**Windows (PowerShell)**

```powershell
irm https://raw.githubusercontent.com/SidEra-Labs-HQ/sidguard/main/scripts/install.ps1 | iex
```

**With Rust:** `cargo install --git https://github.com/SidEra-Labs-HQ/sidguard`

It is one program with no services to run.

## Set up a project

```sh
cd your-project
sidguard init            # writes sidguard.toml
sidguard init --claude   # optional: also show Claude Code's tool calls on the timeline
```

List the databases the agent may touch in `sidguard.toml`:

```toml
[[database]]
name = "main"
kind = "postgres"
url = "postgres://postgres:postgres@localhost:5432/app"
env = "DATABASE_URL"      # while the agent runs, this points at SidGuard's proxy

[[database]]
name = "cache"
kind = "sqlite"
path = "data/cache.db"
env = "CACHE_DB"          # the agent gets a draft copy through this variable
```

A SQLite database without `env` is guarded in place instead. The agent writes the real file, and discard puts back the copy taken at the start.

## Use it

```sh
sidguard run -- claude                 # or codex, or python fix_data.py, or anything else
```

When the agent exits, the review opens:

| Key | |
|---|---|
| `a` | apply: keep every change |
| `d` | discard: drop the database drafts and put files back |
| `q` | decide later (SQLite and files only; see below) |
| `↑` `↓` | move between Overview, Files, each database and the Timeline |

Later, or from a script:

```sh
sidguard sessions          # list sessions
sidguard review            # open the latest pending one (--plain or --json for text)
sidguard apply             # keep it
sidguard discard           # throw it away
sidguard log               # the timeline
sidguard run --then discard -- ./risky-script.sh   # decide without the screen
```

Sessions are kept in `.sidguard/` inside the project, and SidGuard tells git to ignore that folder.

## Limits

This is the first version, so it's worth knowing exactly what it does and doesn't cover.

- **Postgres drafts end with `run`.** The open transaction lives in the `sidguard run` process, so it can't wait for a later review: if you choose "later", the Postgres part is rolled back. SQLite drafts and file records do wait.
- **One transaction for everything.** All the agent's Postgres connections share the draft, so they take turns. A connection inside its own transaction holds the draft until it finishes. That's fine for agents and scripts, but it isn't meant for a busy app server.
- **Locks.** Rows and tables the agent changed stay locked on the real server until you decide. Use a development database, not production.
- **Postgres review shows statements and the row counts the server reported**, not before and after values (SQLite shows those). Not supported yet: TLS to the database, `CREATE DATABASE`, `VACUUM`, and other commands that can't run inside a transaction.
- **Files are recorded, not held.** The agent sees its own edits right away, and discard puts files back. Changes to `.git` (commits) are listed but not undone. Gitignored folders such as `node_modules` aren't watched, apart from `.env` files at the root.
- **What's recorded depends on the route.** SidGuard sees what goes through its proxy, the files in the project, and tool calls from agents with hooks. An agent that connects to a database by another address, or calls an outside service, isn't held yet. That's the next phase.

## Roadmap

SidGuard is growing into a control room for AI agents. Each phase ships something usable on its own.

1. **Done:** drafts for Postgres and SQLite, file recording, timeline, review screen.
2. **Next:** policy rules shared across agents ("never touch production", "ask before sending email"), spending limits per session, and holding outside service calls (payments, email, webhooks) for approval. Plus a local web dashboard.
3. **Then:** an extension lock that pins skills and MCP servers and shows what changed when they update, and receipts that attach proof to agent pull requests (what was asked, commands run, tests that went from failing to passing).
4. **After:** dry runs for `terraform` and `kubectl`, MySQL, and team sync.

## How it works

- **Postgres.** SidGuard logs in to your server (password, MD5 or SCRAM) and opens one transaction. It then listens on a random local port. Each client statement runs under an automatic savepoint, and a client's own transaction becomes a named savepoint. Prepared statement names are kept apart per connection. When the session ends, it runs `COMMIT` or `ROLLBACK`.
- **SQLite.** SidGuard takes consistent copies with SQLite's backup API, then diffs the copies by primary key or rowid. The comparison runs in SQL, so even large tables don't need to fit in memory.
- **Files.** Contents are stored once by hash in `.sidguard/blobs`, so unchanged files are never copied twice.

The test suite includes an end-to-end run against a real Postgres in CI. An agent-style script uses two different drivers, SQLite and file edits. The test checks that discard leaves everything exactly as it was and that apply keeps everything.

## Part of SidEra Labs

SidGuard is made by [SidEra Labs](https://sidera-labs-hq.github.io/), alongside [SidFix](https://github.com/SidEra-Labs-HQ/sidfix) (plain-English fixes for error messages) and [SidWeave](https://github.com/FlashSpeedie/SidWeave) (a local model router that checks tool calls).

MIT licensed.
