"""End-to-end check of SidGuard's outside-call gateway, rules, spending limit and dashboard.

Usage: python tests/e2e_gateway.py path/to/sidguard

A fake upstream plays an AI provider (streamed and plain answers) and a payments API. An
agent-like script runs through `sidguard run`: it spends past its limit, makes calls that are
held, allowed, refused and asked about (answered from the CLI and from the dashboard), and
reaches hosts through the network proxy. Then the script checks discard and apply.
No third-party packages needed.
"""
import json
import os
import subprocess
import sys
import tempfile
import textwrap
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

SG = str(Path(sys.argv[1]).resolve())
LOG = []


class Upstream(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def handle_any(self):
        n = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(n) if n else b""
        LOG.append({"method": self.command, "path": self.path, "auth": self.headers.get("Authorization"), "body": body.decode()})
        if self.path == "/v1/messages":
            req = json.loads(body)
            if req.get("stream"):
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                start = {"type": "message_start", "message": {"model": "claude-opus-5-5", "usage": {"input_tokens": 100000, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0, "output_tokens": 1}}}
                for ev in (("message_start", start), ("content_block_delta", {"type": "content_block_delta", "delta": {"type": "text_delta", "text": "hi"}}), ("message_delta", {"type": "message_delta", "usage": {"output_tokens": 20000}}), ("message_stop", {"type": "message_stop"})):
                    self.wfile.write(f"event: {ev[0]}\ndata: {json.dumps(ev[1])}\n\n".encode())
                    self.wfile.flush()
                return
            out = {"type": "message", "model": "claude-opus-5-5", "content": [{"type": "text", "text": "hi"}], "usage": {"input_tokens": 100000, "output_tokens": 20000}}
        else:
            out = {"ok": True, "path": self.path}
        data = json.dumps(out).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    do_GET = do_POST = do_DELETE = do_PUT = handle_any


AGENT = textwrap.dedent('''
    import json, os, subprocess, threading, time, urllib.request, urllib.error
    R = {}
    def call(method, url, body=None, headers=None):
        req = urllib.request.Request(url, data=body, method=method, headers=headers or {})
        try:
            with urllib.request.urlopen(req, timeout=60) as r:
                return r.status, r.read().decode()
        except urllib.error.HTTPError as e:
            return e.code, e.read().decode()
        except Exception as e:
            return 0, str(e)
    ai = os.environ["ANTHROPIC_BASE_URL"] + "/v1/messages"
    h = {"content-type": "application/json", "x-api-key": "sk-ant-test"}
    R["ai1"] = call("POST", ai, json.dumps({"model": "claude-opus-5-5", "stream": True, "messages": []}).encode(), h)
    R["ai2"] = call("POST", ai, json.dumps({"model": "claude-opus-5-5", "messages": []}).encode(), h)
    R["ai3"] = call("POST", ai, json.dumps({"model": "claude-opus-5-5", "messages": []}).encode(), h)
    pay = os.environ["PAY_BASE"]
    auth = {"Authorization": "Bearer sk_test_123", "Content-Type": "application/x-www-form-urlencoded"}
    R["charge"] = call("POST", pay + "/v1/charges", b"amount=4200&currency=usd", auth)
    R["list"] = call("GET", pay + "/v1/charges", None, auth)
    R["customer"] = call("POST", pay + "/v1/customers", b"email=a@b.c", auth)
    R["admin"] = call("POST", pay + "/v1/admin/wipe", b"", auth)
    # Two questions: one refused from the command line, one allowed from the dashboard.
    res = {}
    t = threading.Thread(target=lambda: res.__setitem__("d1", call("DELETE", pay + "/v1/customers/cus_1", None, auth)))
    t.start()
    for _ in range(100):
        if subprocess.run([os.environ["SG"], "deny"], capture_output=True).returncode == 0:
            break
        time.sleep(0.2)
    t.join()
    R["delete_refused"] = res["d1"]
    dash = open(os.path.join(os.environ["SIDGUARD_SESSION"], "dashboard.url")).read().strip()
    base, token = dash.split("/?t=")
    R["dash_no_token"] = call("GET", base + "/api/state")[0]
    t = threading.Thread(target=lambda: res.__setitem__("d2", call("DELETE", pay + "/v1/customers/cus_2", None, auth)))
    t.start()
    for _ in range(100):
        st = json.loads(call("GET", base + "/api/state?t=" + token)[1])
        qs = [q for q in st["session"]["questions"] if q["answer"] is None]
        if qs:
            R["dash_answer"] = call("POST", f"{base}/api/answer?t={token}&id={st['session']['meta']['id']}&n={qs[0]['n']}&allow=1", b"", {"X-SidGuard": "1"})[0]
            break
        time.sleep(0.2)
    t.join()
    R["delete_allowed"] = res["d2"]
    # Network proxy: a refused host and a normal one (urllib reads HTTP(S)_PROXY itself).
    R["blocked_host"] = call("GET", "http://www.blocked.test/")[0]
    R["example"] = call("GET", "https://example.com/")[0]
    json.dump(R, open(os.environ["RESULTS"], "w"))  # outside the workspace: discard restores it
''')

CONFIG = '''
[[service]]
name = "anthropic"
url = "{up}"
env = "ANTHROPIC_BASE_URL"
ai = "anthropic"

[[service]]
name = "pay"
url = "{up}"
env = "PAY_BASE"
hold = "writes"

[budget]
max_usd = 1.0

[network]
proxy = true

[dashboard]
ask_timeout_secs = 30

[[rule]]
on = "http"
match = "POST */v1/customers"
do = "allow"

[[rule]]
on = "http"
match = "DELETE *"
do = "ask"
why = "Deleting customers needs a human."

[[rule]]
on = "http"
match = "* */v1/admin*"
do = "deny"
why = "Agents don't use admin endpoints."

[[rule]]
on = "host"
match = "*.blocked.test"
do = "deny"

[[rule]]
on = "command"
match = "rm -rf *"
do = "deny"
why = "No recursive deletes."
'''

failures = []


def check(name, ok, detail=""):
    print(("ok   " if ok else "FAIL ") + name + (f"  ({detail})" if detail and not ok else ""))
    if not ok:
        failures.append(name)


def run(work, then):
    results = work.parent / (work.name + "-results.json")
    env = dict(os.environ, SG=SG, RESULTS=str(results))
    for k in ("HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"):
        env.pop(k, None)
    sessions = work / ".sidguard" / "sessions"
    before = set(sessions.iterdir()) if sessions.exists() else set()
    p = subprocess.run([SG, "run", "--then", then, "--", sys.executable, "agent.py"], cwd=work, env=env, capture_output=True, text=True, timeout=300)
    if p.returncode != 0:
        print(p.stdout, p.stderr)
    check(f"{then}: run exits 0", p.returncode == 0, p.stderr[-500:])
    res = json.loads(results.read_text())
    (sid,) = set(sessions.iterdir()) - before
    review = json.loads((sid / "review.json").read_text())
    held = json.loads((sid / "held.json").read_text())
    return res, review, held, sid


def main():
    srv = ThreadingHTTPServer(("127.0.0.1", 0), Upstream)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    up = f"http://127.0.0.1:{srv.server_port}"
    with tempfile.TemporaryDirectory() as d:
        work = Path(d)
        (work / "sidguard.toml").write_text(CONFIG.format(up=up))
        (work / "agent.py").write_text(AGENT)

        # Rules outside a session: `check` and the Claude Code hook.
        c = subprocess.run([SG, "check", "command", "cd /tmp && rm -rf build"], cwd=work, capture_output=True, text=True)
        check("check: chained rm -rf is denied", c.returncode == 2, c.stdout)
        hook_in = json.dumps({"hook_event_name": "PreToolUse", "tool_name": "Bash", "cwd": str(work), "tool_input": {"command": "rm -rf node_modules"}})
        h = subprocess.run([SG, "hook"], input=hook_in, capture_output=True, text=True, cwd=work)
        out = json.loads(h.stdout or "{}").get("hookSpecificOutput", {})
        check("hook: denies before the tool runs", out.get("permissionDecision") == "deny", h.stdout)
        h = subprocess.run([SG, "hook"], input=hook_in.replace("rm -rf node_modules", "ls"), capture_output=True, text=True, cwd=work)
        check("hook: says nothing when no rule matches", h.stdout.strip() == "", h.stdout)

        res, review, held, sid = run(work, "discard")
        check("ai: streamed call passes", res["ai1"][0] == 200 and "message_delta" in res["ai1"][1])
        check("ai: second call passes", res["ai2"][0] == 200)
        check("ai: third call refused at the limit", res["ai3"][0] == 429 and "spending limit" in res["ai3"][1], res["ai3"])
        sp = review["spend"]
        check("ai: spend counted ($0.80 a call)", abs(sp["usd"] - 1.6) < 1e-6 and sp["calls"] == 2 and sp["refused_calls"] == 1, sp)
        check("pay: write held", res["charge"][0] == 202 and "held" in res["charge"][1], res["charge"])
        check("pay: read passes", res["list"][0] == 200)
        check("pay: allow rule beats hold", res["customer"][0] == 200)
        check("pay: deny rule refuses", res["admin"][0] == 403)
        check("ask: refused from the CLI", res["delete_refused"][0] == 403, res["delete_refused"])
        check("ask: allowed from the dashboard", res["delete_allowed"][0] == 200 and res.get("dash_answer") == 200, res)
        check("dashboard: needs its token", res["dash_no_token"] == 403)
        check("network: refused host", res["blocked_host"] == 403, res["blocked_host"])
        hosts = [h[0] for h in review["hosts"]]
        check("network: hosts recorded", "example.com" in hosts and "www.blocked.test" in hosts, hosts)
        check("review: refusals listed", len(review["refused"]) >= 4, review["refused"])
        sent = [x for x in LOG if x["path"] == "/v1/charges" and x["method"] == "POST"]
        check("discard: held call never sent", not sent and held[0]["status"] == "dropped", held)
        check("discard: credentials wiped", "headers" not in held[0] and "body_b64" not in held[0])

        LOG.clear()
        res, review, held, sid = run(work, "apply")
        sent = [x for x in LOG if x["path"] == "/v1/charges" and x["method"] == "POST"]
        check("apply: held call sent once, with its auth and body", len(sent) == 1 and sent[0]["auth"] == "Bearer sk_test_123" and sent[0]["body"] == "amount=4200&currency=usd", sent)
        check("apply: status recorded, credentials wiped", held[0]["status"] == "sent: 200" and "headers" not in held[0], held)
    srv.shutdown()
    print("\nall good" if not failures else f"\n{len(failures)} failed")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
