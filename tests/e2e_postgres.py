"""End-to-end check of SidGuard against a real Postgres.

Usage: PG_URL=postgres://user:pass@host:port/db python tests/e2e_postgres.py path/to/sidguard

Runs an agent-like script (two Postgres drivers, SQLite, file edits) through `sidguard run`,
then checks that `--then discard` leaves everything as it was and `--then apply` keeps it all.
Needs: pip install "psycopg[binary]" pg8000
"""
import json
import os
import sqlite3
import subprocess
import sys
import tempfile
import textwrap
from pathlib import Path

import psycopg

SG = str(Path(sys.argv[1]).resolve())
URL = os.environ["PG_URL"]

AGENT = textwrap.dedent('''
    import json, os, sqlite3, urllib.parse as up, psycopg, pg8000.dbapi
    url = os.environ["DATABASE_URL"]
    blocked = []                                         # a rule refuses TRUNCATE, either protocol
    for kind, extra in (("extended", {}), ("simple", {"cursor_factory": psycopg.ClientCursor})):
        with psycopg.connect(url, autocommit=True, **extra) as c:
            try:
                c.execute("TRUNCATE users")
                blocked.append(kind + ": ran")
            except psycopg.Error as e:
                blocked.append(kind + ": " + str(e).splitlines()[0])
            c.execute("SELECT 1")                        # and the connection still works
    u = up.urlparse(url)
    c = pg8000.dbapi.connect(user=u.username, password=up.unquote(u.password or ""), host=u.hostname, port=u.port, database=u.path[1:])
    c.autocommit = True
    try:                                                 # pg8000 always uses Parse/Bind/Execute
        c.cursor().execute("TRUNCATE users WHERE %s = %s", (1, 1))
        blocked.append("parse: ran")
    except Exception as e:
        blocked.append("parse: " + str(e))
    c.cursor().execute("SELECT 1")
    c.close()
    open(os.environ["RESULTS"], "w").write(json.dumps(blocked))
    with psycopg.connect(url) as c:                      # the driver's own transaction
        c.execute("UPDATE users SET email = 'changed@x' WHERE id <= 5")
        c.execute("DELETE FROM orders WHERE total > 250")
    try:                                                 # a failing statement must not lose the draft
        with psycopg.connect(url, autocommit=True) as c:
            c.execute("SELECT * FROM no_such_table")
    except psycopg.Error:
        pass
    with psycopg.connect(url, autocommit=True) as c:
        c.execute("INSERT INTO users(name, email) VALUES (%s, %s)", ("new", "new@x"))
    with psycopg.connect(url) as c:                      # rolled back by the agent: not in the review
        c.execute("DELETE FROM users")
        c.rollback()
    u = up.urlparse(url)
    c = pg8000.dbapi.connect(user=u.username, password=up.unquote(u.password or ""), host=u.hostname, port=u.port, database=u.path[1:])
    cur = c.cursor()
    cur.execute("CREATE TABLE audit(id int)")
    cur.execute("INSERT INTO audit VALUES (%s), (%s)", (1, 2))
    c.commit()
    cur.execute("BEGIN")
    cur.execute("DROP TABLE orders")
    c.commit()
    c.close()
    db = sqlite3.connect(os.environ["APP_DB"])
    db.execute("DELETE FROM notes WHERE id = 2")
    db.execute("INSERT INTO notes(body) VALUES ('d')")
    db.commit()
    open("src/app.py", "w", newline="").write('print("hello, world")\\n')
    open("src/new.py", "w", newline="").write("x = 1\\n")
    os.remove(".env")
''')


def seed():
    with psycopg.connect(URL, autocommit=True) as c:
        c.execute("DROP TABLE IF EXISTS users, orders, audit")
        c.execute("CREATE TABLE users(id serial PRIMARY KEY, name text, email text)")
        c.execute("INSERT INTO users(name, email) SELECT 'user' || g, 'u' || g || '@x' FROM generate_series(1, 50) g")
        c.execute("CREATE TABLE orders(id serial PRIMARY KEY, user_id int, total numeric)")
        c.execute("INSERT INTO orders(user_id, total) SELECT g % 50 + 1, g * 1.5 FROM generate_series(1, 200) g")


def state(ws: Path):
    with psycopg.connect(URL, autocommit=True) as c:
        tables = {r[0] for r in c.execute("SELECT tablename FROM pg_tables WHERE schemaname = 'public'")} & {"users", "orders", "audit"}
        users = c.execute("SELECT count(*), count(*) FILTER (WHERE email = 'changed@x') FROM users").fetchone()
    notes = sqlite3.connect(ws / "data" / "app.db").execute("SELECT id, body FROM notes ORDER BY id").fetchall()
    files = sorted(str(p.relative_to(ws)).replace("\\", "/") for p in (ws / "src").iterdir())
    return {"tables": sorted(tables), "users": list(users), "notes": notes, "files": files,
            "app": (ws / "src" / "app.py").read_text(), "env": (ws / ".env").exists()}


def workspace() -> Path:
    ws = Path(tempfile.mkdtemp(prefix="sidguard-e2e-"))
    (ws / "src").mkdir()
    (ws / "data").mkdir()
    (ws / "src" / "app.py").write_text('print("hello")\n')
    (ws / ".env").write_text("KEY=1\n")
    (ws / ".gitignore").write_text("data/\n.env\n")
    (ws / "agent.py").write_text(AGENT)
    db = sqlite3.connect(ws / "data" / "app.db")
    db.executescript("CREATE TABLE notes(id INTEGER PRIMARY KEY, body TEXT); INSERT INTO notes(body) VALUES ('a'), ('b'), ('c');")
    db.commit()
    db.close()
    (ws / "sidguard.toml").write_text(textwrap.dedent(f'''
        [[database]]
        name = "shop"
        kind = "postgres"
        url = "{URL}"
        env = "DATABASE_URL"

        [[database]]
        name = "local"
        kind = "sqlite"
        path = "data/app.db"
        env = "APP_DB"

        [[rule]]
        on = "sql"
        match = "truncate *"
        do = "deny"
        why = "No truncating tables."
    '''))
    return ws


def run(ws: Path, then: str):
    env = dict(os.environ, RESULTS=str(ws.parent / (ws.name + "-results.json")))
    r = subprocess.run([SG, "run", "--then", then, "--", sys.executable, "agent.py"], cwd=ws, env=env, capture_output=True, text=True, timeout=120)
    print(r.stdout, r.stderr, sep="\n")
    assert r.returncode == 0, f"sidguard run exited {r.returncode}"
    review = json.loads(subprocess.run([SG, "review", "--json"], cwd=ws, capture_output=True, text=True, check=True).stdout)
    return review


def check(cond, what):
    print(("ok   " if cond else "FAIL ") + what)
    if not cond:
        sys.exit(1)


seed()
ws = workspace()
before = state(ws)
review = run(ws, "discard")
check(state(ws) == before, "discard: Postgres, SQLite and files are exactly as before")
blocked = json.loads((ws.parent / (ws.name + "-results.json")).read_text())
check(len(blocked) == 3 and all("SidGuard refused this statement: No truncating tables." in b for b in blocked), f"rule refuses TRUNCATE over the simple and extended protocols ({blocked})")
check(any("TRUNCATE" in r for r in review["refused"]), "refusals are listed in the review")
shop = next(d for d in review["databases"] if d["name"] == "shop")
stmts = [s["sql"] for s in shop["statements"]]
check(not any(s.strip() == "DELETE FROM users" for s in stmts), "a delete the agent rolled back itself is not in the review")
check(any("DROP TABLE orders" in s for s in stmts), "DROP TABLE shows in the review")
local = next(d for d in review["databases"] if d["name"] == "local")
check(sum(t["deleted"] + t["inserted"] for t in local["tables"]) == 2, "SQLite row diff: 1 deleted, 1 added")
check(sorted(c["path"] for c in review["files"]) == [".env", "src/app.py", "src/new.py"], "file changes recorded")

seed()
ws = workspace()
run(ws, "apply")
after = state(ws)
check(after["tables"] == ["audit", "users"], f"apply: orders dropped, audit created ({after['tables']})")
check(after["users"] == [51, 5], f"apply: 1 user added, 5 changed, none deleted ({after['users']})")
check(after["notes"] == [(1, "a"), (3, "c"), (4, "d")], "apply: SQLite draft copied to the real file")
check(after["files"] == ["src/app.py", "src/new.py"] and not after["env"], "apply: file edits kept")
print("all good")
