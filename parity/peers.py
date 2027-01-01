"""Local protocol peers. No external accounts, passwords, roots or delivery."""

import base64
import email
import email.policy
import hashlib
import http.server
import json
import re
import secrets
import socketserver
import ssl
import subprocess
import threading
import time
from contextlib import ExitStack, contextmanager
from urllib.parse import parse_qs, urlencode, urlsplit

HOST = "127.0.0.1"
BASE = "https://mail.example.test"
PRIMARY = "first@example.test"
SECONDARY = "second@example.test"
PASSWORD = "localfixtureonly"
CLIENT = "app_mail"
DATE = "Tue, 02 Jan 2024 12:00:00 +0000"


def b64(raw):
    return base64.urlsafe_b64encode(raw).decode().rstrip("=")


def challenge(verifier):
    return b64(hashlib.sha256(verifier.encode()).digest())


def openssl(*args, data=None):
    return subprocess.check_output(["openssl", *args], input=data, stderr=subprocess.DEVNULL, timeout=5)


class Identity(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, body, status=200):
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(json.dumps(body).encode())

    def do_GET(self):
        s = self.server
        issuer = s.issuer
        url = urlsplit(self.path)
        if url.path == "/.well-known/openid-configuration":
            self.reply(
                {
                    "issuer": issuer,
                    "authorization_endpoint": issuer + "/authorize",
                    "token_endpoint": issuer + "/token",
                    "jwks_uri": issuer + "/jwks",
                    "id_token_signing_alg_values_supported": ["RS256"],
                }
            )
        elif url.path == "/jwks":
            self.reply(
                {"keys": [{"kty": "RSA", "kid": "fixture", "alg": "RS256", "use": "sig", "n": s.n, "e": "AQAB"}]}
            )
        elif url.path == "/authorize":
            q = {k: v[0] for k, v in parse_qs(url.query).items()}
            assert q["redirect_uri"] == BASE + "/api/auth/id/callback"
            assert q["client_id"] == CLIENT and q["code_challenge_method"] == "S256"
            code = secrets.token_urlsafe(32)
            s.codes[code] = (q, s.user)
            self.send_response(303)
            self.send_header("Location", q["redirect_uri"] + "?" + urlencode({"state": q["state"], "code": code}))
            self.end_headers()
        else:
            self.reply({}, 404)

    def do_POST(self):
        s = self.server
        body = self.rfile.read(int(self.headers["Content-Length"]))
        if (
            self.headers.get("Authorization")
            != "Basic " + base64.b64encode((CLIENT + ":" + s.secret).encode()).decode()
        ):
            return self.reply({}, 401)
        if self.path == "/api/access/check":
            if s.policy == "offline":
                return self.reply({}, 503)
            allowed = s.policy == "allow"
            return self.reply(
                {
                    "client_id": CLIENT,
                    "subject": json.loads(body)["user_id"],
                    "allowed": allowed,
                    "reason_code": "group_grant" if allowed else "user_block",
                    "policy_revision": 1,
                    "lease_seconds": 60,
                }
            )
        if self.path != "/token":
            return self.reply({}, 404)
        form = parse_qs(body.decode())
        grant = s.codes.pop(form["code"][0], None)
        if not grant or challenge(form["code_verifier"][0]) != grant[0]["code_challenge"]:
            return self.reply({}, 400)
        q, user = grant
        now = int(time.time())
        claims = {
            "iss": s.issuer,
            "aud": CLIENT,
            "sub": "usr_" + user.split("@")[0],
            "email": user,
            "email_verified": True,
            "nonce": q["nonce"],
            "iat": now,
            "exp": now + 120,
        }
        jwt = b64(b'{"kid":"fixture","alg":"RS256","typ":"JWT"}') + "." + b64(json.dumps(claims).encode())
        sig = openssl("dgst", "-sha256", "-sign", s.key, data=jwt.encode())
        self.reply(
            {
                "access_token": "fixture",
                "token_type": "Bearer",
                "expires_in": 120,
                "id_token": jwt + "." + b64(sig),
            }
        )


def seed(address, uid):
    subject = ["Invoice", "Notice", "Move", "Discard", "Arrival"][uid - 1]
    content = "Content-Type: text/plain\n\nHello " + subject
    if uid == 1:
        content = """Content-Type: multipart/mixed; boundary=parts

--parts
Content-Type: text/html; charset=utf-8

<b>Invoice</b><script>hidden()</script><img src="https://images.example.test/photo.png">
--parts
Content-Type: text/plain; name="note.txt"
Content-Disposition: attachment; filename="note.txt"
Content-Transfer-Encoding: base64

SGVsbG8K
--parts--"""
    raw = f"""Date: {DATE.replace("12:00:", f"12:{uid:02d}:")}
Subject: {subject}
From: Alex <alex@example.test>
To: {address}
Message-ID: <{address.split("@")[0]}-{uid}@example.test>
MIME-Version: 1.0
{content}
"""
    return raw.replace("\n", "\r\n").encode(), set()


class Folder(dict):
    next_uid = 1

    def append(self, item):
        uid = self.next_uid
        self[uid] = item
        self.next_uid += 1
        return uid


def mailbox(address):
    folders = {name: Folder() for name in ["INBOX", "Archive", "Drafts", "Sent", "Trash"]}
    for uid in range(1, 5):
        folders["INBOX"].append(seed(address, uid))
    return folders


def in_set(uid, spec):
    for part in spec.split(","):
        first, _, last = part.partition(":")
        if int(first) <= uid <= (2**32 if last == "*" else int(last or first)):
            return True
    return False


def fetch(uid, item, attrs):
    raw, flags = item
    fields = [f"UID {uid}"]
    if "FLAGS" in attrs:
        fields.append("FLAGS (" + " ".join(sorted(flags)) + ")")
    if "RFC822.SIZE" in attrs:
        fields.append(f"RFC822.SIZE {len(raw)}")
    if "INTERNALDATE" in attrs:
        fields.append('INTERNALDATE "02-Jan-2024 12:00:00 +0000"')
    if "ENVELOPE" in attrs:
        msg = email.message_from_bytes(raw)

        def addr(key):
            name, address = email.utils.parseaddr(msg.get(key, ""))
            if not address:
                return "NIL"
            local, domain = address.split("@")
            return f'(({json.dumps(name) if name else "NIL"} NIL "{local}" "{domain}"))'

        fields.append(
            f'ENVELOPE ("{msg["Date"]}" "{msg["Subject"]}" {addr("From")} NIL NIL {addr("To")} NIL NIL NIL "{msg["Message-ID"]}")'
        )
    if "BODYSTRUCTURE" in attrs:
        part = '("TEXT" "PLAIN" NIL NIL NIL "7BIT" 12 1)'
        if b"note.txt" in raw:
            part = '(("TEXT" "HTML" NIL NIL NIL "7BIT" 90 1)("TEXT" "PLAIN" ("NAME" "note.txt") NIL NIL "BASE64" 8 1 NIL ("ATTACHMENT" ("FILENAME" "note.txt"))) "MIXED")'
        fields.append("BODYSTRUCTURE " + part)
    head, _, body = raw.partition(b"\r\n\r\n")
    for section, limit in re.findall(r"BODY(?:\.PEEK)?\[([^\]]*)\](?:<0\.(\d+)>)?", attrs):
        data = head + b"\r\n\r\n" if section.startswith("HEADER") else body if section == "TEXT" else raw
        name = f"BODY[{section}]"
        if limit:
            name += "<0>"
            data = data[: int(limit)]
        fields.append(f"{name} {{{len(data)}}}\r\n" + data.decode("latin1"))
    return " ".join(fields)


class Wire(socketserver.StreamRequestHandler):
    disable_nagle_algorithm = True
    timeout = 40

    def send(self, line):
        self.connection.sendall((line + "\r\n").encode("latin1"))

    def tls(self):
        self.rfile.close()
        self.connection = self.server.tls.wrap_socket(self.connection, server_side=True)
        self.rfile = self.connection.makefile("rb")

    def handle(self):
        try:
            self.session()
        except (ConnectionError, ssl.SSLEOFError):
            pass
        finally:
            self.connection.close()


class Imap(Wire):
    def session(self):
        self.tls()
        caps = "IMAP4rev1 UIDPLUS MOVE IDLE"
        self.send("* OK [CAPABILITY " + caps + "] welcome")
        boxes, folder = None, None
        while line := self.rfile.readline():
            tag, cmd = line.decode().strip().split(" ", 1)
            verb, _, args = cmd.removeprefix("UID ").partition(" ")
            verb = verb.upper()
            arg = args.split()[0].strip('"') if args else ""
            code = ""
            if verb == "CAPABILITY":
                self.send("* CAPABILITY " + caps)
            elif verb == "LOGIN":
                if args.split()[1].strip('"') != self.server.passwords.get(arg, PASSWORD):
                    self.send(tag + " NO login failed")
                    continue
                if arg not in self.server.accounts:
                    self.server.accounts[arg] = mailbox(arg)
                user = arg
                assert self.connection.provider == ("imap.gmail.com" if user == SECONDARY else "imap.mail.me.com")
                boxes = self.server.accounts[arg]
                code = "[CAPABILITY " + caps + "] "
            elif verb == "LOGOUT":
                self.send("* BYE bye")
                self.send(tag + " OK logout")
                return
            elif boxes is None:
                self.send(tag + " NO login first")
                continue
            elif verb == "LIST":
                for name in list(boxes):
                    attr = "\\" + name if name in ("Archive", "Sent", "Drafts", "Trash") else ""
                    self.send(f'* LIST ({attr}) "/" "{name}"')
            elif verb == "CREATE":
                boxes[arg] = Folder()
            elif verb == "DELETE":
                del boxes[arg]
            elif verb == "RENAME":
                if arg == "Blocked":
                    self.send(tag + " NO fixture rename rejected")
                    continue
                boxes[args.split()[1].strip('"')] = boxes.pop(arg)
            elif verb in ("SELECT", "EXAMINE"):
                folder = boxes[arg]
                self.send(r"* FLAGS (\Seen \Flagged \Deleted \Draft)")
                self.send(f"* {len(folder)} EXISTS")
                self.send("* 0 RECENT")
                self.send(r"* OK [PERMANENTFLAGS (\Seen \Flagged \Deleted \Draft \*)] flags")
                self.send("* OK [UIDVALIDITY 42] validity")
                self.send(f"* OK [UIDNEXT {folder.next_uid}] next")
                code = "[READ-ONLY] " if verb == "EXAMINE" else "[READ-WRITE] "
            elif verb == "STATUS":
                box = boxes[arg]
                unread = sum(r"\Seen" not in flags for _, flags in list(box.values()))
                self.send(
                    f'* STATUS "{arg}" (MESSAGES {len(box)} UNSEEN {unread} UIDNEXT {box.next_uid} UIDVALIDITY 42)'
                )
            elif verb == "SEARCH":
                hits = list(folder.items())
                for spec in re.findall(r"\bUID ([\d,:*]+)", args):
                    hits = [(i, m) for i, m in hits if in_set(i, spec)]
                for term in re.findall(r'(?:TEXT|SUBJECT|HEADER "?Message-Id"?) "?([^" )]+)', args, re.IGNORECASE):
                    hits = [(i, m) for i, m in hits if term.lower().encode() in m[0].lower()]
                if "UNSEEN" in args:
                    hits = [(i, m) for i, m in hits if r"\Seen" not in m[1]]
                self.send("* SEARCH" + "".join(f" {uid}" for uid, _ in hits))
            elif verb == "FETCH":
                for seq, (uid, item) in enumerate(list(folder.items()), 1):
                    if in_set(uid, arg):
                        self.send(f"* {seq} FETCH ({fetch(uid, item, args.upper())})")
            elif verb == "STORE":
                _, op, values = args.split(" ", 2)
                flags = folder[int(arg)][1]
                items = set(values.strip("()").split())
                if op.startswith("-"):
                    flags.difference_update(items)
                else:
                    if not op.startswith("+"):
                        flags.clear()
                    flags.update(items)
            elif verb in ("MOVE", "COPY"):
                uid = int(arg)
                target = boxes[args.split()[1].strip('"')]
                raw, flags = folder[uid]
                dest = target.append((raw, flags.copy()))
                code = f"[COPYUID 42 {uid} {dest}] "
                if verb == "MOVE":
                    self.send(f"* {list(folder).index(uid) + 1} EXPUNGE")
                    del folder[uid]
                    if self.server.lose_move_reply == (user, uid):
                        self.server.lose_move_reply = None
                        return  # MOVE succeeded, but the client never received COPYUID or OK.
            elif verb == "EXPUNGE":
                for uid, (_, flags) in list(folder.items()):
                    if r"\Deleted" in flags and (not arg or in_set(uid, arg)):
                        self.send(f"* {list(folder).index(uid) + 1} EXPUNGE")
                        del folder[uid]
            elif verb == "APPEND":
                size = int(args.rsplit("{", 1)[1].rstrip("}"))
                self.send("+ send literal")
                data = self.rfile.read(size)
                assert self.rfile.readline() == b"\r\n"
                flags = set(re.findall(r"\\\w+", args))
                uid = boxes[arg].append((data, flags))
                code = f"[APPENDUID 42 {uid}] "
            elif verb == "IDLE":
                self.send("+ idling")
                self.server.idling[user] = self
                try:
                    if self.rfile.readline() != b"DONE\r\n":
                        return
                finally:
                    if self.server.idling.get(user) is self:
                        del self.server.idling[user]
            elif verb not in ("NOOP", "CLOSE", "UNSELECT"):
                self.send(tag + " BAD unsupported")
                continue
            self.send(tag + " OK " + code + "done")


class Smtp(Wire):
    def session(self):
        self.send("220 local ready")
        tls, user = False, None
        recipients = []
        while line := self.rfile.readline():
            cmd, _, value = line.strip().partition(b" ")
            if cmd == b"EHLO":
                self.send("250-local")
                self.send("250 AUTH PLAIN" if tls else "250 STARTTLS")
            elif cmd == b"STARTTLS":
                self.send("220 ready")
                self.tls()
                tls = True
            elif cmd == b"AUTH" and tls:
                scheme, _, plain = value.partition(b" ")
                assert scheme == b"PLAIN"
                if not plain:
                    self.send("334 ")
                    plain = self.rfile.readline()
                _, user, password = base64.b64decode(plain).decode().split("\0")
                assert password == PASSWORD
                assert self.connection.provider == ("smtp.gmail.com" if user == SECONDARY else "smtp.mail.me.com")
                self.send("235 accepted")
            elif cmd == b"QUIT":
                self.send("221 bye")
                return
            elif not user:
                self.send("530 authentication required")
            elif cmd == b"DATA":
                self.send("354 send data")
                data = bytearray()
                while (line := self.rfile.readline()) and line != b".\r\n":
                    data.extend(line.removeprefix(b"."))
                assert line and recipients
                msg = email.message_from_bytes(bytes(data), policy=email.policy.default)
                assert not msg["Bcc"]
                self.server.receipts.append(
                    {
                        "user": user,
                        "recipients": recipients,
                        "subject": msg["Subject"],
                        "reply": msg.get("In-Reply-To"),
                        "body": msg.get_body().get_content().strip(),
                    }
                )
                if self.server.lose_data_reply:
                    self.server.lose_data_reply = False
                    return  # The server accepted DATA; the sender cannot assume it failed.
                self.send("250 queued")
            elif cmd in (b"MAIL", b"RCPT"):
                if cmd == b"RCPT":
                    address = value.decode().split("<")[1].split(">")[0]
                    if address == "reject@example.test":
                        self.send("550 rejected")
                        continue
                    recipients.append(address)
                self.send("250 ok")
            else:
                self.send("500 unsupported")


@contextmanager
def peers(directory):
    # Separate CA and leaf for clients that reject CA certificates as server certificates.
    root, key, cert = (directory / name for name in ("root.pem", "leaf.key", "leaf.pem"))
    openssl(
        "req",
        "-new",
        "-x509",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-days",
        "1",
        "-subj",
        "/CN=Parity",
        "-keyout",
        directory / "ca.key",
        "-out",
        root,
    )
    csr = openssl("req", "-new", "-newkey", "rsa:2048", "-nodes", "-keyout", key, "-subj", "/CN=localhost")
    hosts = ["imap.mail.me.com", "smtp.mail.me.com", "imap.gmail.com", "smtp.gmail.com"]
    ext = directory / "extensions"
    ext.write_text("subjectAltName=" + ",".join("DNS:" + name for name in hosts) + "\n")
    openssl(
        "x509",
        "-req",
        "-CA",
        root,
        "-CAkey",
        directory / "ca.key",
        "-CAcreateserial",
        "-days",
        "1",
        "-extfile",
        ext,
        "-out",
        cert,
        data=csr,
    )
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(cert, key)

    def check_host(sock, name, _):
        assert name in hosts
        sock.provider = name

    context.sni_callback = check_host
    with ExitStack() as stack:

        def serve(handler):
            server = stack.enter_context(socketserver.ThreadingTCPServer((HOST, 0), handler))
            server.daemon_threads = True
            server.addr = "{}:{}".format(*server.server_address)
            server.tls = context
            threading.Thread(target=server.serve_forever, args=(0.05,), daemon=True).start()
            stack.callback(server.shutdown)
            return server

        identity, imap, smtp = serve(Identity), serve(Imap), serve(Smtp)
        identity.secret = secrets.token_urlsafe()
        identity.issuer = "http://" + identity.addr
        identity.policy, identity.codes, identity.key = "allow", {}, key
        identity.n = b64(bytes.fromhex(openssl("rsa", "-in", key, "-noout", "-modulus").decode().split("=")[1]))
        imap.accounts, imap.passwords, imap.idling, smtp.receipts = {}, {}, {}, []
        imap.lose_move_reply = None
        smtp.lose_data_reply = False
        yield identity, imap, smtp
