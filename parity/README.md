# Mail black-box parity

Run from the repository root. No app source or Python packages are used by the runner.
It needs Python 3.11+, OpenSSL, Linux x86-64 or arm64 with Landlock ABI 4+ and
/proc, and psql (or Podman with postgres:18-alpine). Use a local test cluster only.
Set APP_DATABASE_URL to a postgres:// URI at 127.0.0.1 with an existing admin
database, no query parameters, and CREATEDB rights. The runner creates and drops
**only** a random mail_parity_… sibling DB per invocation, even after assertions.
It uses a fresh directory, a minimal child environment and random keys. Landlock
allows outgoing TCP connects only on the chosen fixture and PostgreSQL ports;
it is a port guard against accidentally running a production build, not a sandbox
for untrusted binaries. Do not run with Python assertions disabled.

## Compare a candidate

	x=target/debug/mail
	mkdir -p parity/.work
	python3 parity/run.py "$x" > parity/.work/candidate.jsonl &&
	  diff -u parity/go.jsonl parity/.work/candidate.jsonl
	python3 parity/run.py "$x" --cutover /absolute/path/to/go-host
	python3 parity/run.py "$x" --probe

The default starts BINARY with no arguments, restarts it, then runs BINARY stdio.
Use --stdio PATH instead for a separate stdio executable. A failed assertion, timeout,
or abnormal shutdown is a failure even if a partial transcript exists. Output is
line-buffered; the last completed route and traceback locate a mismatch. Server logs
are discarded; secrets, form bodies and cookie values are not in the transcript.

**Debug-only integration contract:** under cfg(debug_assertions) only, accept
MAIL_TEST_IMAP_ADDR and MAIL_TEST_SMTP_ADDR as literal 127.0.0.1:port TCP destinations
and MAIL_TEST_CA_FILE as an absolute PEM test trust root (also supplied as
SSL_CERT_FILE for Go). Require loopback and reject partial overrides. Use these
for validation, monitor, command, bulk, SMTP submission and stdio alike. Keep TLS
verification and provider SNI: imap.mail.me.com or imap.gmail.com over implicit TLS,
smtp.mail.me.com or smtp.gmail.com after STARTTLS. No test auth, SQL fixture seeding,
plaintext mail fallback or disabled TLS checks. Release builds must not honor the
mail overrides or load a fixture root from the environment.

Otherwise use the Go environment contract: MAIL_ADDR (also APP_LISTEN),
MAIL_POSTGRES_URI (also APP_DATABASE_URL), MAIL_BASE_URL=https://mail.example.test,
MAIL_ENCRYPTION_KEY, MAIL_ID_COOKIE_KEY, MAIL_ID_ACCESS_ENABLED=true, MAIL_ID_ISSUER
(loopback HTTP on an ephemeral port), MAIL_ID_CLIENT_ID and MAIL_ID_CLIENT_SECRET.
The runner acts as the HTTPS reverse proxy by sending Host and Origin over loopback
HTTP. The fake issuer serves discovery, authorization, a one-use PKCE exchange,
RS256 ID tokens, JWKS and allow/deny/outage access checks. Stdio gets ICLOUD_EMAIL
and ICLOUD_PASSWORD. All mail addresses and deliveries are local fixtures.

## Rebuild and verify the reference

Use the old Go checkout at 950d93c with this parity/ directory, the checked-in
web/dist, Podman, docker.io/library/golang:1.26 and the pinned private idclient-go
module already in $HOME/go/pkg/mod/cache/download. Public modules missing from the
cache are fetched through proxy.golang.org and checked against go.sum. The script
creates an ignored go build -overlay mapping for imap/client.go and smtp/client.go:
the only changes are importing os and replacing net.JoinHostPort(host, …Port)
with the corresponding MAIL_TEST_*_ADDR lookup. Neither host verification nor any
production file is modified. Keep the two ignored binaries for post-Go comparisons.

	parity/build-go.sh
	for run in 1 2; do
	  python3 parity/run.py parity/.work/go-host --stdio parity/.work/go-stdio > "parity/.work/go-$run.jsonl" || exit 1
	done
	cmp parity/.work/go-1.jsonl parity/.work/go-2.jsonl && cmp parity/go.jsonl parity/.work/go-1.jsonl
	sha256sum parity/.work/go-?.jsonl
	python3 parity/run.py parity/.work/go-host --cutover parity/.work/go-host
	python3 parity/run.py parity/.work/go-host --probe

The unmodified Go race suite against PostgreSQL, including TestAccessActiveWorkRehearsal,
ran first (go-tests.txt). Three independent captures of go.jsonl had 214 records,
174454 bytes and SHA-256 e6e970e06bcc2104cd18c20a0f667cb43d24ef56ef04a49802c342f0dfdc07fd.
Only one copy is tracked. The Go → Go → Go cutover control also passed.

## What the comparison covers

* 205 HTTP records cover 72 endpoint patterns: auth and OAuth (including retired
  routes and seven OPTIONS handlers), both sync aliases, all mail endpoints,
  both health endpoints, static files and /mcp. The test drives two users, multiple
  sessions, two providers under one owner, scoped access and token revocation.
* The stateful IMAP peer starts with four messages per account and five folders.
  The runner checks gzip NDJSON, an open preference stream, an unsolicited IMAP IDLE
  arrival, exact SSE replay via Last-Event-ID and a reset. It exercises body caching,
  HTML sanitization, attachments, search, push registration, activity undo, rules,
  move replay/undo, folder rename failure/retry/cancel, draft and Sent filing,
  scheduled delivery, cancellation, rejected mail recovery, and a pending job across restart.
* HTTP MCP enumerates and successfully calls all 15 tools, plus invalid calls. Stdio
  initializes, discovers tools, lists accounts/folders, reads a message, sends via
  STARTTLS and exits on EOF. SMTP receipts include envelope recipients (including
  Bcc), subject, reply reference and body. No public image fetch or push delivery:
  the former exercises rejection and the latter tests registration, removal and key persistence.
  Rule retry tests the owner's missing-job response, not five timed failures.
* JSON object keys and MCP JSON text are sorted; arrays, null vs omitted, mail dates,
  sync IDs, stable hashes, error text and status codes remain exact. Wall-clock fields
  are checked for UTC format. Generated keys, tokens, cookies, redirect nonces,
  issuer ports, link IDs and thread hashes derived from random link generations
  use placeholders. Security, CORS, content and cookie attributes are kept; Date,
  framing headers, readiness polling and worker-poll counts are omitted. Binary
  and static assets and the consent page after replacing its nonce use SHA-256.
* --cutover uses one DB, ID provider, IMAP state and keys across three processes.
  The candidate reads Go credentials, session, token, body, preferences, push key,
  move and encrypted job; undoes the move, rotates both credentials and tokens,
  changes preferences and message flags, queues a job and signs in again. Go must
  accept both sessions and the new grant, sync with the new passwords, read and cancel
  the new job, load preferences and undo the candidate's MCP action. This mode checks
  assertions, not a byte diff of intermediate worker timing.
* go-probe.json is a single local run, not a threshold. --probe samples smaps_rollup
  one second after readiness, after syncing both accounts and after sequential requests;
  peak RSS is VmHWM. Each route gets 5 warmups and 100 measured new loopback TCP
  connections, timed through response body read with nearest-rank p50/p95/p99 in µs.
  Authenticated routes include DB and policy checks. Compare equivalent build profiles
  on the same host; this is not a concurrency or production load test.
