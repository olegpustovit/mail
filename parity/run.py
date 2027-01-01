#!/usr/bin/env python3
"""Differential black-box test of Mail hosted and stdio executables."""

import argparse
import base64
import ctypes
import gzip
import hashlib
import http.client
import json
import os
import re
import secrets
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager
from datetime import UTC, datetime, timedelta
from pathlib import Path
from urllib.parse import parse_qs, unquote, urlencode, urlsplit

from peers import (
    BASE,
    CLIENT,
    HOST,
    PASSWORD,
    PRIMARY,
    SECONDARY,
    b64,
    challenge,
    openssl,
    peers,
    seed,
)

ALICE = "parity-alice@olegpustovit.com"
BOB = "parity-bob@olegpustovit.com"
MAIL = "/api/mail/"
MESSAGE = {"to": ["friend@example.test"], "subject": "Greetings", "body": "Hello there"}
PROTOCOL = "2025-11-25"
INIT = {"protocolVersion": PROTOCOL, "capabilities": {}, "clientInfo": {"name": "parity", "version": "1"}}
HERE = Path(__file__).resolve().parent


def guard():
    # Landlock ABI 4: a binary ignoring the test overrides must not connect to real mail ports.
    if sys.platform != "linux" or os.uname().machine not in ("x86_64", "aarch64"):
        raise SystemExit("Linux x86_64/aarch64 with Landlock ABI >= 4 required")
    libc = ctypes.CDLL(None, use_errno=True)

    def check(n):
        if n < 0:
            raise OSError(ctypes.get_errno(), "Landlock TCP allowlist failed")
        return n

    attr = ctypes.c_uint64 * 2
    fd = check(libc.syscall(444, attr(0, 2), 16, 0))  # create, handle CONNECT_TCP
    for port in sys.argv[2].split(","):
        check(libc.syscall(445, fd, 2, attr(2, int(port)), 0))  # add NET_PORT
    check(libc.prctl(38, 1, 0, 0, 0))  # no_new_privs
    check(libc.syscall(446, fd, 0))  # restrict_self
    os.close(fd)
    os.execv(sys.argv[3], sys.argv[3:])


@contextmanager
def fresh_database():
    admin = urlsplit(os.environ["APP_DATABASE_URL"])
    if (
        admin.scheme not in ("postgresql", "postgres")
        or admin.hostname != HOST
        or admin.query
        or admin.fragment
        or not re.fullmatch(r"/[a-zA-Z0-9_-]+", admin.path)
    ):
        raise ValueError("use a loopback PostgreSQL URI without options")
    pg = {
        "PGHOST": HOST,
        "PGPORT": str(admin.port or 5432),
        "PGDATABASE": admin.path[1:],
        "PGUSER": unquote(admin.username or "postgres"),
        "PGPASSWORD": unquote(admin.password or ""),
    }
    cmd = []
    if not shutil.which("psql"):
        cmd = [
            "podman",
            "run",
            "--rm",
            "--network=host",
            *["-e" + k for k in pg],
            "docker.io/library/postgres:18-alpine",
        ]

    def sql(statement):
        subprocess.run(
            [*cmd, "psql", "-Xq", "-vON_ERROR_STOP=1", "-c", statement],
            env={k: v for k, v in os.environ.items() if not k.startswith("PG")} | pg,
            check=True,
            timeout=20,
        )

    name = "mail_parity_" + secrets.token_hex(8)
    sql("CREATE DATABASE " + name)
    try:
        yield admin._replace(path="/" + name).geturl()
    finally:
        sql("DROP DATABASE " + name + " WITH (FORCE)")


def eventually(test, what, timeout=12):
    until = time.monotonic() + timeout
    while time.monotonic() < until:
        if result := test():
            return result
        time.sleep(0.05)
    raise AssertionError("timeout waiting for " + what)


def output(**values):
    print(json.dumps(values, sort_keys=True, separators=(",", ":")), flush=True)


class Lab:
    def __init__(self, path, database, services, quiet=False):
        self.path, self.quiet = path, quiet
        self.idp, self.imap, self.smtp = services
        self.aliases = {self.idp.issuer: "<issuer>"}
        with socket.socket() as sock:
            sock.bind((HOST, 0))
            self.port = sock.getsockname()[1]
        listen = f"{HOST}:{self.port}"
        root = str(path / "root.pem")

        def key():
            return base64.b64encode(os.urandom(32)).decode()

        self.env = {
            "PATH": os.defpath,
            "TZ": "UTC",
            "SSL_CERT_FILE": root,
            "MAIL_TEST_CA_FILE": root,
            "MAIL_TEST_IMAP_ADDR": self.imap.addr,
            "MAIL_TEST_SMTP_ADDR": self.smtp.addr,
            "ICLOUD_EMAIL": "stdio@example.test",
            "ICLOUD_PASSWORD": PASSWORD,
            "MAIL_ADDR": listen,
            "APP_LISTEN": listen,
            "MAIL_BASE_URL": BASE,
            "MAIL_POSTGRES_URI": database,
            "APP_DATABASE_URL": database,
            "MAIL_ENCRYPTION_KEY": key(),
            "MAIL_ID_ACCESS_ENABLED": "true",
            "MAIL_ID_COOKIE_KEY": key(),
            "MAIL_ID_ISSUER": self.idp.issuer,
            "MAIL_ID_CLIENT_ID": CLIENT,
            "MAIL_ID_CLIENT_SECRET": self.idp.secret,
        }
        ports = [urlsplit(database).port or 5432, *(s.server_address[1] for s in services)]
        assert not {993, 587, 443}.intersection(ports)
        self.prefix = [sys.executable, __file__, "--guard", ",".join(map(str, ports))]

    def start(self, command, **opts):
        return subprocess.Popen(
            [*self.prefix, *command], cwd=self.path, env=self.env, stderr=subprocess.DEVNULL, **opts
        )

    @contextmanager
    def server(self, binary):
        with self.start([binary], stdout=subprocess.DEVNULL) as p:

            def ready():
                assert p.poll() is None, "startup failed (check Landlock ABI >= 4, DB, ID discovery and binary)"
                try:
                    return Browser(self).http("GET /healthz", record=False)["status"] == "ok"
                except ConnectionRefusedError:
                    return False

            try:
                eventually(ready, "hosted startup")
                yield p
            finally:
                p.terminate()
                try:
                    p.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    p.kill()
                    raise
            assert p.returncode == 0, "unclean server shutdown"

    def alias(self, value, name):
        assert isinstance(value, str) and value and value not in self.aliases, "expected a new " + name
        self.aliases[value] = "<" + name + ">"

    def normalize(self, value, key=""):
        if isinstance(value, dict):
            return {k: self.normalize(v, k) for k, v in value.items()}
        if isinstance(value, list):
            return [self.normalize(v, key) for v in value]
        if not isinstance(value, str):
            return value
        if key in ("at", "created", "sendAt", "expires", "granted", "lastUsed") and not value.startswith("0001-"):
            assert re.fullmatch(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d{1,9})?Z", value), "invalid UTC timestamp"
            return "<time>"
        if key == "text" and value.startswith("{"):
            return json.dumps(self.normalize(json.loads(value)), sort_keys=True, separators=(",", ":"))
        if key in ("access_token", "refresh_token", "publicKey"):
            assert re.fullmatch(r"[A-Za-z0-9_-]+", value)
            assert len(value) == (87 if key == "publicKey" else 43)
            return "<" + key + ">"
        for old, new in self.aliases.items():
            value = value.replace(old, new)
        return value

    def emit(self, **row):
        if not self.quiet:
            output(**self.normalize(row))


class Browser:
    def __init__(self, lab):
        self.lab, self.cookies, self.headers = lab, {}, {}
        self.counter = 0

    def select(self, box):
        self.headers.update({"X-Mail-Account": box["address"], "X-Mail-Mailbox": box.get("id", "")})

    @contextmanager
    def request(self, method, path, body=None, headers=None, form=False):
        h = {
            "Host": urlsplit(BASE).netloc,
            "Origin": BASE,
            "User-Agent": "mail-parity/1",
            "Content-Type": "application/x-www-form-urlencoded" if form else "application/json",
            "Cookie": "; ".join(k + "=" + v for k, v in self.cookies.items()),
        }
        if body is not None and not isinstance(body, bytes):
            body = (urlencode(body) if form else json.dumps(body)).encode()
        c = http.client.HTTPConnection(HOST, self.lab.port, timeout=12)
        try:
            c.request(method, path, body=body, headers=h | self.headers | (headers or {}))
            with c.getresponse() as response:
                yield response
        finally:
            c.close()

    def http(self, route, body=None, status=200, *, headers=None, form=False, record=True):
        method, path = route.split(" ", 1)
        label = method + " " + path.partition("?")[0]
        with self.request(method, path, body, headers, form) as r:
            raw = r.read()
        assert r.status == status, f"{self.lab.normalize(label)} expected {status}, got {r.status}"
        self.location = r.getheader("Location")
        if r.getheader("Content-Encoding") == "gzip":
            raw = gzip.decompress(raw)
        typ = r.getheader("Content-Type", "").split(";")[0]
        if not raw:
            result = None
        elif typ == "application/json":
            result = json.loads(raw)
        elif typ == "application/x-ndjson":
            result = [json.loads(line) for line in raw.splitlines()]
        elif typ == "text/event-stream":
            (result,) = [json.loads(line[5:]) for line in raw.splitlines() if line.startswith(b"data:")]
        elif typ.startswith("text/") and path not in ("/sw.js", "/manifest.webmanifest"):
            result = raw.decode()
        else:
            result = {"bytes": len(raw), "sha256": hashlib.sha256(raw).hexdigest()}
        if not record:
            return result
        saved = {
            k.lower(): v
            for k, v in r.getheaders()
            if k.lower()
            not in ("set-cookie", "date", "transfer-encoding", "connection", "content-length", "keep-alive")
        }
        cookies = []
        for cookie in r.headers.get_all("Set-Cookie", []):
            pair, _, attrs = cookie.partition(";")
            name, value = pair.split("=", 1)
            if value:
                self.cookies[name] = value
            else:
                self.cookies.pop(name, None)
            cookies.append(name + ("=<value>;" if value else "=;") + attrs)
        if cookies:
            saved["set-cookie"] = cookies
        if self.location:
            loc = urlsplit(self.location)
            query = parse_qs(loc.query)
            for k in ("code", "state", "nonce", "code_challenge"):
                if k in query and query[k] != ["parity-state"]:
                    query[k] = ["<" + k + ">"]
            saved["location"] = [loc._replace(query="").geturl(), query]
        display = result
        if typ == "text/html" and raw:
            safe = re.sub(r'(name="consent" value=")[^"]+', r"\1<consent>", result)
            display = "<redirect>" if self.location else {"sha256": hashlib.sha256(safe.encode()).hexdigest()}
        if path == "/api/me" and status == 200:
            for box in result["mailboxes"]:
                if "id" in box and box["id"] not in self.lab.aliases:
                    self.lab.alias(box["id"], "link:" + box["address"])
                    # Thread IDs include the random link generation. Check their actual derivation.
                    if box["address"] == SECONDARY:
                        for uid in range(1, 5):
                            fields = [result["email"] + "\n" + box["id"], SECONDARY, f"second-{uid}@example.test"]
                            tid = challenge(json.dumps(fields, separators=(",", ":")))
                            self.lab.alias(tid, "second-thread-" + str(uid))
        if path == "/oauth/register" and status == 201:
            self.lab.alias(result["client_id"], "client")
        if path == "/api/sessions" and status == 200:
            for session in result:
                self.lab.alias(session["id"], "session")
        info = {}
        if path == "/mcp" and body and "method" in body:
            info["rpc"] = body["method"]
            if body["method"] == "tools/call":
                info["tool"] = body["params"]["name"]
        self.lab.emit(route=label, status=status, headers=saved, body=display, **info)
        return result

    def login(self, user=ALICE, status=303):
        self.lab.idp.user = user
        self.http("GET /api/auth/id/login?return_to=%2F", status=303)
        url = urlsplit(self.location)
        assert url.netloc == self.lab.idp.addr
        c = http.client.HTTPConnection(HOST, url.port, timeout=5)
        c.request("GET", url.path + "?" + url.query)
        with c.getresponse() as r:
            assert r.status == 303
            callback = r.getheader("Location").removeprefix(BASE)
        c.close()
        self.http("GET " + callback, status=status)
        if status == 303:
            self.headers["X-Mail-Owner"] = user
            assert "__Host-mail_session" in self.cookies
            self.http("GET " + callback, status=403)
        else:
            assert "__Host-mail_session" not in self.cookies

    def connect(self):
        self.http("PUT /api/account", {"email": PRIMARY, "password": PASSWORD}, 204)
        self.http("POST /api/accounts", {"email": SECONDARY, "provider": "gmail", "password": PASSWORD}, 204)
        self.boxes = self.http("GET /api/me")["mailboxes"]
        assert [box["address"] for box in self.boxes] == [PRIMARY, SECONDARY]
        self.select(self.boxes[0])
        self.ready()

    def ready(self):
        def live():
            data = self.http("GET " + MAIL + "folders", record=False)
            return data["sync"]["phase"] == "live"

        eventually(live, "mail sync")

    def oauth(self):
        uri = "http://127.0.0.1:4141/callback"
        reg = self.http("POST /oauth/register", {"redirect_uris": [uri], "client_name": "Parity"}, 201)
        self.client = reg["client_id"]
        verifier = secrets.token_urlsafe(32)
        params = {
            "client_id": self.client,
            "redirect_uri": uri,
            "scope": "mail",
            "response_type": "code",
            "state": "parity-state",
            "resource": BASE + "/mcp",
            "code_challenge_method": "S256",
            "code_challenge": challenge(verifier),
        }
        authorize = "/oauth/authorize?" + urlencode(params)
        html = self.http("GET " + authorize)
        consent = re.search('name="consent" value="([^"]+)"', html)[1]
        form = {"consent": consent, "decision": "allow"}
        self.http("POST " + authorize, form, 403, form=True, headers={"Origin": "null"})
        self.http("POST " + authorize, form, 303, form=True)
        query = parse_qs(urlsplit(self.location).query)
        assert query["state"] == ["parity-state"]
        self.http("POST " + authorize, form, 400, form=True)
        exchange = {
            "grant_type": "authorization_code",
            "client_id": self.client,
            "code": query["code"][0],
            "redirect_uri": uri,
            "code_verifier": verifier,
            "resource": BASE + "/mcp",
        }
        self.http("POST /oauth/token", exchange | {"code_verifier": "x" * 43}, 400, form=True)
        self.tokens = self.http("POST /oauth/token", exchange, form=True)
        self.http("POST /oauth/token", exchange, 400, form=True)

    def refresh(self, status=200):
        grant = {
            "grant_type": "refresh_token",
            "client_id": self.client,
            "refresh_token": self.tokens["refresh_token"],
        }
        tokens = self.http("POST /oauth/token", grant, status, form=True)
        if status == 200:
            assert tokens["refresh_token"] != grant["refresh_token"]
            self.tokens = tokens

    def rpc(self, method, params, status=200):
        self.counter += 1
        request = {"jsonrpc": "2.0", "method": method, "params": params}
        if not method.startswith("notifications/"):
            request["id"] = self.counter
        headers = {
            "Authorization": "Bearer " + self.tokens["access_token"],
            "Accept": "application/json, text/event-stream",
            "MCP-Protocol-Version": PROTOCOL,
            "Cookie": "",
        }
        result = self.http("POST /mcp", request, status, headers=headers)
        if status == 200:
            assert result["jsonrpc"] == "2.0" and result["id"] == self.counter
            return result

    def tool(self, name, /, **args):
        reply = self.rpc("tools/call", {"name": name, "arguments": args})
        assert "result" in reply and not reply["result"].get("isError"), name
        return json.loads(reply["result"]["content"][0]["text"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--stdio", type=Path, help="standalone stdio binary; default: BINARY stdio")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--cutover", type=Path, metavar="GO_HOST")
    mode.add_argument("--probe", action="store_true")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    work = HERE / ".work"
    work.mkdir(exist_ok=True)
    with fresh_database() as db, tempfile.TemporaryDirectory(dir=work) as tmp, peers(Path(tmp)) as services:
        lab = Lab(Path(tmp), db, services, args.probe)
        if args.probe:
            probe(lab, binary)
        elif args.cutover:
            cutover(lab, args.cutover.resolve(strict=True), binary)
        else:
            scenario(lab, binary)
            stdio(lab, [args.stdio.resolve(strict=True)] if args.stdio else [binary, "stdio"])


def public(a):
    h = a.http
    for path in ("/", "/healthz", "/healthz/sync", "/manifest.webmanifest", "/sw.js"):
        h("GET " + path)
    h("HEAD /")
    h("GET /not-a-file", status=404)
    h("POST /", status=405)
    for path in ("login", "register", "resend", "verify", "forgot", "reset"):
        h(("GET" if path == "verify" else "POST") + " /auth/" + path, status=403)
    for kind in ("authorization-server", "protected-resource"):
        for suffix in ("", "/mcp"):
            path = "/.well-known/oauth-" + kind + suffix
            h("GET " + path)
            h("OPTIONS " + path, status=204)
    for path in ("register", "token", "revoke"):
        h("OPTIONS /oauth/" + path, status=204)
    h("POST /oauth/register", {"redirect_uris": ["http://invalid.example.test"]}, 400)
    h("GET /oauth/authorize", status=400)
    h("POST /oauth/token", {}, 400, form=True)
    h("GET /api/me", status=401)
    h("GET /api/mail/folders", status=401)
    h("GET /api/auth/id/login?return_to=https%3A%2F%2Fexample.test", status=400)
    h("POST /mcp", {}, 401)
    h("POST /mcp", {}, 403, headers={"Host": "elsewhere.test"})
    h("POST /mcp", {}, 403, headers={"Origin": "https://elsewhere.test"})
    Browser(a.lab).login("outsider@example.test", 403)


def stream(a, cursor):
    with a.request("GET", MAIL + "sync/stream?cursor=" + str(cursor)) as r:
        assert r.status == 200 and r.readline() == b": connected\n" and r.readline() == b"\n"
        a.http("PATCH " + MAIL + "preferences", {"theme": "dark"}, 204)
        seq, event, data, blank = [r.readline() for _ in range(4)]
        assert event == b"event: change\n" and blank == b"\n" and data.startswith(b"data: ")
        change = json.loads(data[6:])
        assert seq == f"id: {cursor + 1}\n".encode() and change["syncId"] == cursor + 1
        assert change["entity"] == "pref" and change["preferences"]["theme"] == "dark"
        a.lab.emit(
            route="GET " + MAIL + "sync/stream",
            status=r.status,
            body=change,
            headers={k: r.getheader(k) for k in ("Content-Type", "Cache-Control", "X-Accel-Buffering")},
        )
        idle = eventually(lambda: a.lab.imap.idling.get(PRIMARY), "IMAP IDLE")
        inbox = a.lab.imap.accounts[PRIMARY]["INBOX"]
        inbox.append(seed(PRIMARY, 5))
        idle.send(f"* {len(inbox)} EXISTS")
        seq, event, data, blank = [r.readline() for _ in range(4)]
        arrival = json.loads(data[6:])
        assert event == b"event: change\n" and blank == b"\n"
        assert seq == f"id: {cursor + 2}\n".encode() and arrival["syncId"] == cursor + 2
        assert arrival["arrival"] and arrival["message"]["subject"] == "Arrival"
        a.lab.emit(stream="IMAP EXISTS", body=arrival)
    with a.request("GET", "/api/sync/stream?cursor=0", headers={"Last-Event-ID": str(cursor + 1)}) as r:
        assert r.status == 200 and r.readline() == b": connected\n" and r.readline() == b"\n"
        assert [r.readline() for _ in range(4)] == [seq, event, data, blank]
        a.lab.emit(route="GET /api/sync/stream", status=r.status, event="resume", body=arrival)
    with a.request("GET", "/api/sync/stream?cursor=0", headers={"Last-Event-ID": "9999999"}) as r:
        assert r.status == 200 and r.read() == b"event: reset\ndata: {}\n\n"
        a.lab.emit(route="GET /api/sync/stream", status=r.status, event="reset")


def mail(a):
    h = a.http
    h("GET " + MAIL + "folders")
    h("GET " + MAIL + "messages", status=403, headers={"Origin": "https://elsewhere.test"})
    h("GET " + MAIL + "folders", status=409, headers={"X-Mail-Mailbox": "stale"})
    h("GET " + MAIL + "messages", status=403, headers={"X-Mail-Owner": BOB})
    h("GET " + MAIL + "sync/stream?cursor=-1", status=400)
    bootstrap = h("GET " + MAIL + "sync/bootstrap")
    assert bootstrap[0]["type"] == "bootstrap" and bootstrap[-1]["type"] == "ready"
    assert h("GET /api/sync/bootstrap", headers={"Accept-Encoding": "gzip"}) == bootstrap
    history = h("GET " + MAIL + "sync/history")
    assert len(history["messages"]) == 4
    h("GET " + MAIL + "sync/history?before=" + history["next"])
    h("GET " + MAIL + "sync/history?before=bad", status=400)
    thread = history["messages"][0]["threadId"]
    assert h("GET " + MAIL + "thread/" + thread)["messages"]
    assert h("GET " + MAIL + "messages")["total"] == 4
    h("GET " + MAIL + "messages?offset=-1", status=400)
    h("GET " + MAIL + "search", status=400)
    h("GET " + MAIL + "search?q=Invoice&cursor=oops", status=400)
    assert h("GET " + MAIL + "search?q=subject%3AInvoice")["messages"][0]["subject"] == "Invoice"
    path = "GET " + MAIL + "message?folder=INBOX&id=1"
    h(path, status=400)
    h(path + "&validity=99", status=409)
    msg = h(path + "&validity=42")
    assert "script" not in msg["bodyHTML"] and msg["attachments"][0]["filename"] == "note.txt"
    assert h(path + "&validity=42&prefetch=1")["subject"] == "Invoice"
    path = "GET " + MAIL + "attachment?folder=INBOX&id=1&validity=42"
    h(path, status=400)
    h(path + "&filename=note.txt")
    assert h(path + "&filename=note.txt&preview=1") == "Hello\n"
    h("POST " + MAIL + "remote-image", {"url": "file:///not-an-image"}, 400)
    h("POST " + MAIL + "remote-image", {"url": "https://127.0.0.1/image"}, 400)
    h("POST " + MAIL + "mutate", {}, 403, headers={"Content-Type": "text/plain"})
    h("POST " + MAIL + "mutate", {}, 400)
    h("POST " + MAIL + "mutate", b" " * (1 << 20) + b"{}", 400)
    h("POST " + MAIL + "mutate", {"op": "read", "folder": "INBOX", "id": "1", "validity": 5}, 409)
    prefs = h("GET " + MAIL + "preferences")
    h("PATCH " + MAIL + "preferences", {"theme": "violet"}, 400)
    h("PUT " + MAIL + "preferences", {"bad": True}, 400)
    stream(a, bootstrap[-1]["syncId"])
    h("PUT " + MAIL + "preferences", prefs | {"theme": "light"}, 204)
    h("GET " + MAIL + "operations")
    for action, status in [("bad", 400), ("retry", 204), ("cancel", 409)]:
        h("POST " + MAIL + "operations/missing/" + action, {}, status)
    h("POST " + MAIL + "activity/0/undo", {}, 400)
    h("POST " + MAIL + "activity/999999/undo", {}, 409)
    h("POST " + MAIL + "push", {}, 400)
    key = push(a)
    a.select(a.boxes[1])
    a.ready()
    assert h("GET /api/me")["mailbox"]["address"] == SECONDARY
    assert h("GET " + MAIL + "preferences")["theme"] == "system"
    assert h("GET " + MAIL + "message?folder=INBOX&id=1&validity=42")["to"] == [SECONDARY]
    h("POST " + MAIL + "send", MESSAGE | {"subject": "Gmail"}, 204)
    a.select(a.boxes[0])
    return key


def register_device(a):
    device_key = openssl("ecparam", "-name", "prime256v1", "-genkey", "-noout")
    pub = openssl("pkey", "-pubout", "-outform", "DER", data=device_key)[-65:]
    sub = {
        "endpoint": "https://push.example.test/device",
        "keys": {"auth": b64(os.urandom(16)), "p256dh": b64(pub)},
    }
    return a.http("POST " + MAIL + "push", {"name": "Lab", "zone": "UTC", "subscription": sub}, 201)


def push(a):
    key = a.http("GET " + MAIL + "push")["publicKey"]
    device = register_device(a)
    assert a.http("GET " + MAIL + "push") == {"publicKey": key, "devices": [device]}
    a.http("DELETE " + MAIL + "push/" + device["id"], status=204)
    return key


def mcp(a):
    a.rpc("initialize", INIT)
    a.rpc("notifications/initialized", {}, 202)
    listing = a.rpc("tools/list", {})["result"]["tools"]
    left = {t["name"] for t in listing}
    assert len(left) == len(listing) == 15

    def call(name, /, **args):
        left.remove(name)
        return a.tool(name, **args)

    assert call("list_mailboxes")["count"] == 2
    call("list_folders")
    call("count_emails", unread_only=True)
    call("search_emails", since="2020-01-01T00:00:00Z", limit=3)
    call("get_email", email_id="1", mailbox=SECONDARY)
    call("get_attachment", email_id="1", filename="note.txt")
    assert a.rpc("tools/call", {"name": "get_email", "arguments": {}})["result"]["isError"]
    bad = a.rpc(
        "tools/call", {"name": "get_email", "arguments": {"email_id": "1", "mailbox": "missing@example.test"}}
    )
    assert bad.get("error") or bad["result"]["isError"]
    call("mark_read", email_id="1", read=True)
    undo_read(a, 1)
    call("flag_email", email_id="1", flag="important", color="blue")
    call("create_folder", name="Temp")
    call("delete_folder", name="Temp")
    call("move_email", email_id="3", to_folder="Archive")
    call("delete_email", email_id="4", permanent=True)
    rules_moves(a)
    call("draft_email", **MESSAGE)
    call("send_email", **MESSAGE)
    call("reply_email", email_id="1", body="Thanks")
    assert not left


def rules_moves(a):
    h = a.http
    rule = {
        "id": "notice",
        "field": "subject",
        "match": "equals",
        "value": "Notice",
        "action": "read",
        "enabled": True,
    }
    h("POST " + MAIL + "rules/preview", {"rule": {}}, 400)
    assert h("POST " + MAIL + "rules/preview", {"rule": rule})["matched"] == 1
    h("PATCH " + MAIL + "preferences", {"rules": [rule]}, 204)
    digest = h("GET " + MAIL + "rules")["digest"]
    h("POST " + MAIL + "rules/apply", {"digest": "stale"}, 409)
    h("POST " + MAIL + "rules/apply", {"digest": digest}, 202)

    def applied():
        data = h("GET " + MAIL + "rules", record=False)
        return data["applications"][0]["state"] == "done" and not data["jobs"]

    eventually(applied, "rule application")
    assert h("GET " + MAIL + "rules")["applications"][0]["matched"] == 1
    assert r"\Seen" in a.lab.imap.accounts[PRIMARY]["INBOX"][2][1]
    h("POST " + MAIL + "rules/jobs/missing/retry", {}, 204)
    mutate = "POST " + MAIL + "mutate"
    move = {
        "op": "move",
        "folder": "INBOX",
        "id": "2",
        "validity": 42,
        "target": "Archive",
        "transactionId": "move-one",
    }
    receipt = h(mutate, move)
    assert h(mutate, move) == receipt
    assert 2 not in a.lab.imap.accounts[PRIMARY]["INBOX"]
    h(
        mutate,
        {"op": "undoMove", "folder": "Archive", "originalTransaction": "move-one", "transactionId": "undo-one"},
    )
    assert len(a.lab.imap.accounts[PRIMARY]["INBOX"]) == 3
    h(mutate, {"op": "createFolder", "folder": "Box"}, 204)
    h(mutate, {"op": "renameFolder", "folder": "Box", "target": "Renamed"}, 204)
    h(mutate, {"op": "deleteFolder", "folder": "Renamed"}, 204)
    h(mutate, {"op": "createFolder", "folder": "Blocked"}, 204)
    h(mutate, {"op": "renameFolder", "folder": "Blocked", "target": "New", "transactionId": "blocked"}, 502)

    def failed():
        pending = h("GET " + MAIL + "operations", record=False)
        return pending and pending[0].get("error")

    eventually(failed, "rename recovery attempt")
    (op,) = h("GET " + MAIL + "operations")
    operation = "POST " + MAIL + "operations/" + op["id"]
    h(operation + "/retry", {}, 204)
    eventually(failed, "retried rename failure")
    h(operation + "/cancel", {}, 204)
    assert h("GET " + MAIL + "operations") == []


def queue(a, name, delay=3600, **changes):
    send_at = (datetime.now(UTC) + timedelta(seconds=delay)).isoformat().replace("+00:00", "Z")
    payload = MESSAGE | {"subject": name, "transactionId": name, "sendAt": send_at} | changes
    job = a.http("POST " + MAIL + "outbox", payload, 202)
    assert job["status"] == "pending"
    return job["id"]


def compose(a):
    h = a.http
    h("POST " + MAIL + "draft", {"draftId": "bad"}, 400)
    draft = h("POST " + MAIL + "draft", MESSAGE | {"draftFolder": "Drafts"})
    assert draft["id"] and not draft["warning"]
    h("POST " + MAIL + "send", {"replyId": "bad"}, 400)
    h("POST " + MAIL + "send", MESSAGE | {"bcc": ["blind@example.test"]}, 204)
    h("POST " + MAIL + "outbox", {}, 400)
    h("DELETE " + MAIL + "outbox/missing", status=404)
    job = queue(a, "Cancel")
    assert queue(a, "Cancel") == job
    h("POST " + MAIL + "outbox/" + job + "/restore", {}, 409)
    assert h("DELETE " + MAIL + "outbox/" + job)["body"] == MESSAGE["body"]
    rejected = queue(a, "Rejected", 1, to=["reject@example.test"])
    queue(a, "Scheduled", 1)

    def finished():
        jobs = h("GET " + MAIL + "outbox", record=False)
        return len(jobs) == 1 and jobs[0]["status"] == "uncertain"

    eventually(finished, "scheduled SMTP send and rejected recipient")
    assert h("GET " + MAIL + "outbox")[0]["id"] == rejected
    assert h("POST " + MAIL + "outbox/" + rejected + "/restore", {})["subject"] == "Rejected"
    receipts = a.lab.smtp.receipts
    assert len(receipts) == 5 and receipts[-1]["subject"] == "Scheduled"
    a.lab.emit(smtp=receipts)


def pause_work(a):
    """Leave real Go operations in flight, without editing the database or the clock."""
    h, mutate = a.http, "POST " + MAIL + "mutate"
    a.select(a.boxes[1])
    a.ready()
    boxes = a.lab.imap.accounts[SECONDARY]
    snooze = {"op": "snooze", "folder": "INBOX", "validity": 42}
    until = (datetime.now(UTC) + timedelta(hours=1)).strftime("%Y-%m-%dT%H:%M:%SZ")
    h(mutate, snooze | {"id": "1"}, 204)
    h(mutate, snooze | {"id": "2", "until": until}, 204)
    assert len(boxes["Snoozed"]) == 2

    rule = {
        "id": "on-arrival",
        "field": "subject",
        "match": "equals",
        "value": "Arrival",
        "action": "read",
        "enabled": True,
    }
    h("PATCH " + MAIL + "preferences", {"rules": [rule]}, 204)
    h(mutate, {"op": "createFolder", "folder": "Blocked"}, 204)
    move = {
        "op": "move",
        "folder": "INBOX",
        "id": "3",
        "validity": 42,
        "target": "Archive",
        "transactionId": "lost-move",
    }
    # Lose the final acknowledgement in both directions: Go leaves 'waking' and 'moving' jobs.
    h(mutate, move | {"id": "4", "target": "Trash", "transactionId": "lost-return"})
    a.lab.imap.lose_move_reply = (SECONDARY, 1)
    h(mutate, {"op": "undoMove", "folder": "Trash", "originalTransaction": "lost-return"}, 502)
    assert a.lab.imap.lose_move_reply is None and not boxes["Trash"]
    a.lab.imap.lose_move_reply = (SECONDARY, 3)
    h(mutate, move, 502)
    assert a.lab.imap.lose_move_reply is None and 3 not in boxes["INBOX"]
    assert len(boxes["Archive"]) == 1
    # A pending rename parks new rule jobs for ten seconds without consuming an attempt.
    h(mutate, {"op": "renameFolder", "folder": "Blocked", "target": "Next", "transactionId": "pause"}, 502)
    (rename,) = h("GET " + MAIL + "operations")
    idle = eventually(lambda: a.lab.imap.idling.get(SECONDARY), "secondary IDLE")
    uid = boxes["INBOX"].append(seed(SECONDARY, 5))
    idle.send(f"* {len(boxes['INBOX'])} EXISTS")

    def parked():
        jobs = h("GET " + MAIL + "rules", record=False)["jobs"]
        if jobs and jobs[0].get("error") == "Paused until folder rename recovery completes.":
            return jobs[0]

    job = eventually(parked, "Go pending rule")
    assert job["state"] == "pending" and job["step"] == 0 and job["source"]["id"] == str(uid)
    assert r"\Seen" not in boxes["INBOX"][uid][1]
    a.select(a.boxes[0])
    return move, until, rename["id"], job


def resume_work(a, move, until, rename, job):
    h, mutate = a.http, "POST " + MAIL + "mutate"
    a.select(a.boxes[1])
    boxes = a.lab.imap.accounts[SECONDARY]
    (pending,) = h("GET " + MAIL + "rules")["jobs"]
    for key in ("id", "state", "source", "step", "actions", "subject"):
        assert pending[key] == job[key], key
    h("POST " + MAIL + "operations/" + rename + "/cancel", {}, 204)
    receipt = h(mutate, move)
    assert receipt["txId"] == move["transactionId"] and h(mutate, move) == receipt
    assert len(boxes["Archive"]) == 1 and 3 not in boxes["INBOX"]
    h(mutate, {"op": "undoMove", "folder": "Archive", "originalTransaction": move["transactionId"]}, 204)
    assert not boxes["Archive"]
    h(mutate, {"op": "undoMove", "folder": "Trash", "originalTransaction": "lost-return"}, 204)
    assert not boxes["Trash"] and len(boxes["INBOX"]) == 3
    for _, flags in boxes["INBOX"].values():
        assert not any(f.lower().startswith("$terminalmail_") for f in flags)
    snoozed = {m["subject"]: m for m in h("GET " + MAIL + "sync/history")["messages"] if m.get("snoozed")}
    assert set(snoozed) == {"Invoice", "Notice"}
    assert "snoozeUntil" not in snoozed["Invoice"] and snoozed["Notice"]["snoozeUntil"] == until
    h(mutate, {"op": "unsnooze", "folder": "Snoozed", "id": snoozed["Invoice"]["id"], "validity": 42}, 204)
    assert len(boxes["Snoozed"]) == 1
    eventually(lambda: not h("GET " + MAIL + "rules", record=False)["jobs"], "resumed rule", timeout=20)
    assert r"\Seen" in boxes["INBOX"][int(job["source"]["id"])][1]
    a.select(a.boxes[0])


def undo_read(a, uid):
    change = next(
        c for c in a.http("GET " + MAIL + "activity") if c["entity"] == "msg" and c["message"]["id"] == str(uid)
    )
    assert change["before"]["unread"] and not change["message"]["unread"]
    undo = "POST " + MAIL + "activity/" + str(change["syncId"]) + "/undo"
    a.http(undo, {}, 204)
    assert r"\Seen" not in a.lab.imap.accounts[PRIMARY]["INBOX"][uid][1]
    a.http(undo, {}, 409)


def cutover(lab, go, candidate):
    a, second = Browser(lab), Browser(lab)
    h = a.http
    message = "GET " + MAIL + "message?folder=INBOX&id=1&validity=42"
    with lab.server(go):
        a.login()
        a.connect()
        a.oauth()
        a.tool("list_mailboxes")
        h("PATCH " + MAIL + "preferences", {"theme": "dark"}, 204)
        key = h("GET " + MAIL + "push")["publicKey"]
        device = register_device(a)
        h(message)
        cached = h(message)
        a.tool("mark_read", email_id="4", read=True)
        job = queue(a, "go-write")
        lab.smtp.lose_data_reply = True
        uncertain = queue(a, "go-uncertain", 1)
        h(
            "POST " + MAIL + "mutate",
            {
                "op": "move",
                "folder": "INBOX",
                "id": "3",
                "validity": 42,
                "target": "Archive",
                "transactionId": "before-cutover",
            },
        )
        move, until, rename, rule_job = pause_work(a)

        def unconfirmed():
            jobs = h("GET " + MAIL + "outbox", record=False)
            return any(j["id"] == uncertain and j["status"] == "uncertain" for j in jobs)

        eventually(unconfirmed, "Go uncertain outbox")
        assert [r["subject"] for r in lab.smtp.receipts] == ["go-uncertain"]
    with lab.server(candidate):
        assert h("GET /api/me")["mailboxes"] == a.boxes
        for box in reversed(a.boxes):
            a.select(box)
            a.ready()
        assert h("GET " + MAIL + "preferences")["theme"] == "dark"
        assert h("GET " + MAIL + "push") == {"publicKey": key, "devices": [device]}
        assert h(message) == cached
        undo_read(a, 4)
        assert a.tool("list_mailboxes")["count"] == 2
        a.refresh()
        jobs = {j["id"]: j for j in h("GET " + MAIL + "outbox")}
        assert {k: j["status"] for k, j in jobs.items()} == {job: "pending", uncertain: "uncertain"}
        assert jobs[job]["message"]["subject"] == "go-write"
        resume_work(a, move, until, rename, rule_job)
        restored = h("POST " + MAIL + "outbox/" + uncertain + "/restore", {})
        assert restored["subject"] == "go-uncertain" and restored["body"] == MESSAGE["body"]
        assert h("DELETE " + MAIL + "outbox/" + job)["body"] == MESSAGE["body"]
        h(
            "POST " + MAIL + "mutate",
            {"op": "undoMove", "folder": "Archive", "originalTransaction": "before-cutover"},
            204,
        )
        assert len(lab.imap.accounts[PRIMARY]["INBOX"]) == 4
        # Go hashes the cached body on restart. Do not rely on arrival prefetch winning this race.
        assert h("GET " + MAIL + "message?folder=INBOX&id=2&validity=42")["unread"]
        # Rotated passwords make rollback fail if either credential wasn't actually rewritten.
        lab.imap.passwords = {addr: secrets.token_hex(8) for addr in [PRIMARY, SECONDARY]}
        h("PUT /api/account", {"email": PRIMARY, "password": lab.imap.passwords[PRIMARY]}, 204)
        a.select(a.boxes[1])
        h(
            "POST /api/accounts",
            {"email": SECONDARY, "provider": "gmail", "password": lab.imap.passwords[SECONDARY]},
            204,
        )
        a.select(a.boxes[0])
        h("PATCH " + MAIL + "preferences", {"theme": "light"}, 204)
        a.tool("mark_read", email_id="2", read=True)
        job = queue(a, "candidate-write")
        second.login()
    with lab.server(go):
        assert second.http("GET /api/me")["mailboxes"] == a.boxes
        for box in reversed(a.boxes):
            a.select(box)
            a.ready()
        assert h("GET " + MAIL + "push") == {"publicKey": key, "devices": [device]}
        h("DELETE " + MAIL + "push/" + device["id"], status=204)
        assert [r["subject"] for r in lab.smtp.receipts] == ["go-uncertain"]
        a.select(a.boxes[1])
        (remaining,) = [m for m in h("GET " + MAIL + "sync/history")["messages"] if m.get("snoozed")]
        assert remaining["subject"] == "Notice" and remaining["snoozeUntil"] == until
        h(
            "POST " + MAIL + "mutate",
            {"op": "unsnooze", "folder": "Snoozed", "id": remaining["id"], "validity": 42},
            204,
        )
        boxes = lab.imap.accounts[SECONDARY]
        assert not boxes["Snoozed"] and not boxes["Archive"] and not boxes["Trash"]
        expected = sorted(seed(SECONDARY, i)[0] for i in range(1, 6))
        assert sorted(raw for raw, _ in boxes["INBOX"].values()) == expected
        assert not h("GET " + MAIL + "rules")["jobs"]
        a.select(a.boxes[0])
        assert h("GET " + MAIL + "preferences")["theme"] == "light"
        (queued,) = h("GET " + MAIL + "outbox")
        assert queued["id"] == job and queued["message"]["subject"] == "candidate-write"
        assert h("DELETE " + MAIL + "outbox/" + job)["body"] == MESSAGE["body"]
        assert a.tool("list_mailboxes")["count"] == 2
        a.refresh()
        undo_read(a, 2)
    output(cutover="go -> candidate -> go OK")


def probe(lab, binary):
    def memory():
        data = Path(f"/proc/{server.pid}/smaps_rollup").read_text()
        fields = {k: int(v) for k, v in re.findall(r"^(\w+):\s+(\d+) kB", data, re.MULTILINE)}
        return {k: fields[k] for k in ("Rss", "Pss", "Anonymous", "Private_Dirty")}

    def latency(path):
        samples = []
        for i in range(105):
            start = time.perf_counter_ns()
            with a.request("GET", path) as r:
                assert r.status == 200 and r.read()
            if i >= 5:
                samples.append((time.perf_counter_ns() - start) / 1000)
        samples.sort()
        return {f"p{q}": round(samples[q - 1]) for q in (50, 95, 99)}

    with lab.server(binary) as server:
        a = Browser(lab)
        time.sleep(1)
        idle = memory()
        a.login()
        a.connect()
        a.select(a.boxes[1])
        a.ready()
        a.select(a.boxes[0])
        warm = memory()
        timings = {
            path: latency(path) for path in ("/healthz", "/api/me", MAIL + "messages", MAIL + "sync/bootstrap")
        }
        after = memory()
        data = Path(f"/proc/{server.pid}/status").read_text()
        peak = int(re.search(r"VmHWM:\s+(\d+)", data)[1])
    output(
        binary_bytes=binary.stat().st_size,
        memory_kib={"idle": idle, "two_mailboxes": warm, "after": after, "peak_rss": peak},
        latency_us=timings,
        samples_per_route=100,
    )


def scenario(lab, binary):
    a, b = Browser(lab), Browser(lab)
    h = a.http
    with lab.server(binary):
        public(a)
        a.login()
        assert not h("GET /api/me")["connected"]
        h("PUT /api/account", {"email": "bad"}, 400)
        h("PUT /api/account", b" " * 16384 + b"{}", 400)
        h("PUT /api/account", {"email": PRIMARY, "password": "wrong-password"}, 400)
        h("POST /api/accounts", {"provider": "other"}, 400)
        a.connect()
        h("GET /api/sessions")
        other = Browser(lab)
        other.login()
        h("DELETE /api/sessions", status=204)
        other.http("GET /api/me", status=401)
        b.login(BOB)
        assert not b.http("GET /api/me")["connected"]
        b.http("GET " + MAIL + "messages", status=403, headers=a.headers)
        b.select(a.boxes[1])
        b.http("GET " + MAIL + "messages", status=409)
        b.http("DELETE /api/accounts", status=404)
        a.oauth()
        for policy, status in [("block", 403), ("offline", 503)]:
            lab.idp.policy = policy
            h("GET /api/me", status=status)
            a.rpc("initialize", INIT, status)
            a.refresh(status)
        lab.idp.policy = "allow"
        a.refresh()
        key = mail(a)
        mcp(a)
        compose(a)
        job = queue(a, "Restart")
    with lab.server(binary):
        assert h("GET /api/me")["mailboxes"] == a.boxes
        a.ready()
        assert h("GET " + MAIL + "push")["publicKey"] == key
        assert h("GET " + MAIL + "preferences")["theme"] == "light"
        assert h("GET " + MAIL + "outbox")[0]["id"] == job
        h("DELETE " + MAIL + "outbox/" + job)
        a.tool("list_mailboxes")
        assert h("GET /api/clients")[0]["id"] == a.client
        b.http("DELETE /api/clients/" + a.client, status=204)
        a.refresh()
        h("POST /oauth/revoke", {"token": a.tokens["access_token"]}, form=True)
        a.rpc("initialize", INIT, 401)
        h("DELETE /api/clients/" + a.client, status=204)
        assert h("GET /api/clients") == []
        a.refresh(400)
        a.select(a.boxes[1])
        h("DELETE /api/accounts", status=204)
        h("DELETE /api/account", status=204)
        assert not h("GET /api/me")["connected"]
        b.http("POST /auth/logout", status=204)
        h("POST /api/auth/id/logout", status=303)
        h("GET /api/me", status=401)


def stdio(lab, command):
    with lab.start(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as p:

        def rpc(n, method, **params):
            req = {"jsonrpc": "2.0", "method": method, "params": params}
            if n:
                req["id"] = n
            p.stdin.write(json.dumps(req).encode() + b"\n")
            p.stdin.flush()
            if n:
                assert select.select([p.stdout], [], [], 10)[0], "stdio timeout"
                reply = json.loads(p.stdout.readline())
                assert reply["id"] == n and not reply["result"].get("isError")
                lab.emit(stdio=method, body=reply)
                return reply["result"]

        try:
            rpc(1, "initialize", **INIT)
            rpc(None, "notifications/initialized")
            assert len(rpc(2, "tools/list")["tools"]) == 15
            rpc(3, "tools/call", name="list_mailboxes", arguments={})
            rpc(4, "tools/call", name="list_folders", arguments={})
            rpc(5, "tools/call", name="get_email", arguments={"email_id": "1"})
            rpc(6, "tools/call", name="send_email", arguments=MESSAGE)
            p.stdin.close()
            assert p.wait(timeout=5) == 0
        finally:
            if p.poll() is None:
                p.kill()
    assert lab.smtp.receipts[-1]["user"] == "stdio@example.test"
    lab.emit(stdio="smtp", body=lab.smtp.receipts[-1])


if __name__ == "__main__":
    if sys.argv[1:2] == ["--guard"]:
        guard()
    if not __debug__:
        raise SystemExit("assertions required")
    main()
