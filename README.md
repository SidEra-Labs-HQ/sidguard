<p align="center">
  <img src="assets/logo-with-wordmark.svg" alt="SidGuard" width="320">
</p>

<p align="center">
  <strong>Let the agent work. Decide what stays.</strong><br>
  SidGuard holds an AI agent's database changes and outside calls in a draft, enforces your rules and spending limit, records what it did, and lets you apply or discard the whole session at once.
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

Everything the agent does to your databases goes into a draft that nobody else sees. Payments, emails and other calls that change things wait until you say so. Your rules decide what the agent may do, and a spending limit stops runaway AI bills. When it finishes, you get one screen with every change. Press `a` to keep it all, or `d` to throw it all away.

<p align="center">
  <img src="assets/review-postgres.png" alt="SidGuard's review screen showing an agent's Postgres changes: 24 rows updated, 41 deleted and a dropped table, all still held in a draft" width="860">
</p>

The agent above dropped a table it thought was unused. Until you apply, the real database still has it: other connections see nothing, and discard puts everything back. This includes `DROP TABLE`, because Postgres can roll back schema changes too.

## What it does

- **Postgres drafts.** The agent connects through a local proxy that runs everything inside one open transaction on your real server. Apply commits it, and discard rolls it back. The agent's own `BEGIN`, `COMMIT` and `ROLLBACK` still behave normally (they become savepoints). A failed statement doesn't lose the draft.
- **SQLite drafts.** The agent gets a private copy of the database. The review shows the exact rows that were added, changed and deleted, with before and after values. Apply refuses to overwrite the real file if someone else changed it meanwhile.
- **File recording.** Every file the agent touches is recorded, with diffs, and discard puts it back. This includes `.env`, even when it's gitignored.
- **Outside calls held for approval.** Payments, emails, webhooks: point the agent at a service through SidGuard and calls that change things are recorded and held. The agent gets a normal reply. Apply sends them in order, and discard drops them.
- **Rules.** "Never drop a database", "ask before refunds", "agents never talk to production". Rules apply to SQL, shell commands, file edits, tool names, outside calls and network hosts. They can allow, deny or ask, and outside calls can also be held. One shared rules file covers every project and agent.
- **A spending limit.** Calls to Anthropic or OpenAI through SidGuard are priced as they stream past, and the agent is refused once the session reaches its limit.
- **A live dashboard.** A local web page shows the timeline as it happens, the spend, held calls, and questions from "ask" rules with Allow and Deny buttons.
- **A timeline.** Every statement, file change, outside call, AI call, refusal and git commit made during the session, plus Claude Code's tool calls (with `sidguard init --claude`).
- **Works with any agent or script.** Claude Code, Codex, Cursor's CLI, OpenClaw, a cron job or your own Python script. If it reads `DATABASE_URL`, SidGuard can hold its changes. No AI is needed: use it for any risky migration or one-off script.

<p align="center">
  <img src="assets/review-sqlite.png" alt="Row-level diff of a SQLite database: 300 rows deleted from hits, one price changed from 2000 to 2500 and one plan removed" width="860">
</p>

<p align="center">
  <img src="assets/review-files.png" alt="File changes with diffs: .env deleted, a new cleanup script, a price changed in pricing.py, with the discard confirmation open" width="860">
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/dashboard-dark.png">
    <img src="assets/dashboard-light.png" alt="SidGuard's dashboard during a run: a refund waiting for Allow or Deny, $0.22 of a $2.00 AI limit spent, a charge and an email held until apply, a customer delete refused by a rule, and the live timeline" width="860">
  </picture>
</p>

Above, an agent is working through a support queue. It charged a customer and emailed them, and both calls are held. It tried to delete a customer, and a rule refused. Now it wants to issue a refund, so it waits for someone to press Allow.

<p align="center">
  <img src="assets/review-outside.png" alt="The review screen's Outside pane: two held calls that are sent only on apply, one refused call, and AI spend by model" width="860">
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
sidguard init --claude   # optional: check rules before Claude Code's tool calls, and show them on the timeline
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

### Outside services

Give each service the agent calls a name, its real address, and the variable the agent reads for it. SidGuard points that variable at a local proxy:

```toml
[[service]]
name = "stripe"
url = "https://api.stripe.com"
env = "STRIPE_API_BASE"
hold = "writes"           # POST, PUT, PATCH and DELETE wait for apply ("none", "writes" or "all")

[[service]]
name = "anthropic"
url = "https://api.anthropic.com"
env = "ANTHROPIC_BASE_URL"
ai = "anthropic"          # count tokens and spending ("anthropic" or "openai")

[budget]
max_usd = 5.00            # refuse AI calls once the session has spent this much

[network]
proxy = true              # record every host the agent contacts; `host` rules apply
```

A held call gets a `202` reply with a short JSON note (change it with `held_status` and `held_body`). Its headers and body are kept in the session until you decide, and then removed, because they can hold API keys. Claude Code reads `ANTHROPIC_BASE_URL`, so its spending is counted too. Prices for Claude models are built in. Add others under `[budget.prices]`.

### Rules

The first rule that matches decides. `match` is a pattern where `*` matches anything (case doesn't matter), and `regex` also works:

```toml
[[rule]]
on = "sql"                # sql, command, file, tool, http or host
match = "drop table *"
do = "ask"                # allow, deny, ask, or hold (outside calls only)
why = "Dropping tables needs a person."

[[rule]]
on = "command"
match = "git push*--force*"   # also matches inside `cd app && git push -f ...`
do = "deny"

[[rule]]
on = "http"
match = "POST api.stripe.com/v1/refunds*"
do = "ask"

[[rule]]
on = "host"
match = "*.prod.example.com"
do = "deny"
why = "Agents never talk to production."
```

Rules in `~/.sidguard/rules.toml` (or the file named by `SIDGUARD_RULES`) apply to every project, after the project's own. `sidguard rules` lists what's in force.

Where each kind is checked:

| `on` | Checked |
|---|---|
| `sql` | in the Postgres proxy, before the statement reaches the server |
| `http` | in the service proxy, as `METHOD host/path` |
| `host` | in the network proxy |
| `command`, `file`, `tool` | by Claude Code before each tool call (`sidguard init --claude`), or by any agent's hook through `sidguard check` |

An "ask" in Claude Code uses Claude Code's own prompt. Everywhere else, the question shows on the dashboard and waits for an answer, by default for five minutes. Nobody answering counts as "no".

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

While it runs, SidGuard prints a link to the dashboard (set `open = true` under `[dashboard]` to open it automatically). Answer questions there, or from another terminal:

```sh
sidguard allow             # allow the waiting question (or `sidguard allow 3`)
sidguard deny              # refuse it
```

Later, or from a script:

```sh
sidguard dashboard         # the dashboard on its own: every session, apply and discard
sidguard sessions          # list sessions
sidguard review            # open the latest pending one (--plain or --json for text)
sidguard apply             # keep it
sidguard discard           # throw it away
sidguard log               # the timeline
sidguard run --then discard -- ./risky-script.sh   # decide without the screen
sidguard check command "rm -rf build"              # ask the rules: exit 0 allow, 2 deny, 3 ask, 4 hold
```

Sessions are kept in `.sidguard/` inside the project, and SidGuard tells git to ignore that folder.

## Limits

This is an early version, so it's worth knowing exactly what it does and doesn't cover.

- **Postgres drafts end with `run`.** The open transaction lives in the `sidguard run` process, so it can't wait for a later review: if you choose "later", the Postgres part is rolled back. SQLite drafts and file records do wait.
- **One transaction for everything.** All the agent's Postgres connections share the draft, so they take turns. A connection inside its own transaction holds the draft until it finishes. That's fine for agents and scripts, but it isn't meant for a busy app server.
- **Locks.** Rows and tables the agent changed stay locked on the real server until you decide. Use a development database, not production.
- **Postgres review shows statements and the row counts the server reported**, not before and after values (SQLite shows those). Not supported yet: TLS to the database, `CREATE DATABASE`, `VACUUM`, and other commands that can't run inside a transaction.
- **Files are recorded, not held.** The agent sees its own edits right away, and discard puts files back. Changes to `.git` (commits) are listed but not undone. Gitignored folders such as `node_modules` aren't watched, apart from `.env` files at the root.
- **What's covered depends on the route.** SidGuard sees what goes through its proxies, the files in the project, and tool calls from agents with hooks. A service is covered only if the agent reads its address from the variable you name. The network proxy only covers programs that honour `HTTP_PROXY` and `HTTPS_PROXY`. For HTTPS it sees the host name, not the request. SidGuard is a seatbelt for agents you run, not a sandbox against hostile code. Pair it with a sandbox if you need that.
- **Held calls are sent later, as they were.** A held call is sent on apply with its original headers and body. Anything time-limited in it (a signature, a one-time token) may have expired by then. The agent never sees the real reply to a held call.
- **Spending is an estimate.** It is counted from the token figures providers return, at list prices. The limit is checked before each call, so calls already running when it's reached still finish. Streamed OpenAI chat calls only report usage if the client asks for it (`stream_options.include_usage`).
- **SQL rules work on Postgres only.** SQLite drafts are plain files, so there is nothing to check statements against. Their changes still show in the review.

## Roadmap

SidGuard is growing into a control room for AI agents. Each phase ships something usable on its own.

1. **Done:** drafts for Postgres and SQLite, file recording, timeline, review screen.
2. **Done:** rules shared across agents, outside calls held for approval, spending limits, a network record, and a live dashboard.
3. **Next:** an extension lock that pins skills and MCP servers and shows what changed when they update, and receipts that attach proof to agent pull requests (what was asked, commands run, tests that went from failing to passing).
4. **After:** dry runs for `terraform` and `kubectl`, MySQL, and team sync.

## How it works

- **Postgres.** SidGuard logs in to your server (password, MD5 or SCRAM) and opens one transaction. It then listens on a random local port. Each client statement runs under an automatic savepoint, and a client's own transaction becomes a named savepoint. Prepared statement names are kept apart per connection. When the session ends, it runs `COMMIT` or `ROLLBACK`.
- **SQLite.** SidGuard takes consistent copies with SQLite's backup API, then diffs the copies by primary key or rowid. The comparison runs in SQL, so even large tables don't need to fit in memory.
- **Files.** Contents are stored once by hash in `.sidguard/blobs`, so unchanged files are never copied twice.
- **Outside calls.** Each service gets its own local port. Calls are forwarded with their headers, and replies stream back as they arrive, so streamed AI answers aren't delayed. Token counts are read from the reply as it passes. Held calls are saved in the session and sent in order on apply.
- **Questions.** An "ask" writes the question into the session folder and waits for an answer file. That's why the dashboard, `sidguard allow` and the running agent can be separate programs. The dashboard listens on `127.0.0.1` only, and every request needs the random token in its link.

CI runs two end-to-end tests:
- **Postgres**, against a real server. An agent-style script uses two different drivers, SQLite and file edits. Rules refuse statements over both of Postgres's protocols. Discard has to leave everything exactly as it was, and apply has to keep everything.
- **Outside calls**, on Windows, macOS and Linux, against a fake AI provider and payments API. The script spends past its limit and makes calls that are held, allowed and refused. Questions are answered from the command line and from the dashboard. Held calls must reach the service only on apply, with their original headers and body.

## Part of SidEra Labs

SidGuard is made by [SidEra Labs](https://sidera-labs-hq.github.io/), alongside [SidCheck](https://github.com/SidEra-Labs-HQ/sidcheck) (can AI assistants use your website?), [SidFix](https://github.com/SidEra-Labs-HQ/sidfix) (plain-English fixes for error messages) and [SidWeave](https://github.com/FlashSpeedie/SidWeave) (a local model router that checks tool calls). More on the [SidGuard page](https://sidera-labs-hq.github.io/projects/sidguard/).

MIT licensed.
