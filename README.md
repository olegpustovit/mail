# Terminal Mail

Terminal Mail is a multiuser webmail client for iCloud and Gmail, with a remote MCP server, Microapps ID sign-in and PostgreSQL persistence. The web client includes conversations, offline triage, drafts, scheduled sends, snooze, rules, private image loading, and attributed agent activity. Fork of [roygabriel/mcp-icloud-email](https://github.com/roygabriel/mcp-icloud-email).

## Hosted use

Open https://mail.microapps.space and choose **Continue with Microapps ID**. Microapps ID is the only way to sign in: there are no local passwords, registration, verification emails or password resets. Access is restricted to Microapps ID accounts whose verified email is `*@olegpustovit.com` or `ursus95@gmail.com`. An existing mailbox is linked by that email on first sign-in; later sign-ins match the Microapps ID subject.

Open **Settings → Account → Add mailbox**, choose **Gmail** or **iCloud**, and enter the full address and an app-specific password from that provider. Gmail requires Google 2-Step Verification and an account that allows app passwords. Google Workspace may also require the administrator to enable IMAP. The server checks IMAP before saving the connection. Use **Settings → Account** to switch, relink, or unlink a mailbox. Each linked mailbox keeps its own sync state and local drafts.

Add `https://mail.microapps.space/mcp` as a remote MCP server in your client and select OAuth authentication. Sign in with Microapps ID when the authorization page asks, then approve the client access request. Discovery, dynamic client registration, authorization code with PKCE, refresh tokens, and revocation are available. Client support depends on the client's remote MCP and OAuth capabilities; no mailbox password goes into client configuration. Remote MCP can access all of your linked iCloud and Gmail mailboxes.

Each client grant permits reading, sending, and organizing all of your linked mailboxes, including destructive operations. Only approve clients you trust. Unlinking a mailbox removes its stored password and stops synchronization; signing out ends the browser session. Revoke other browsers or individual MCP clients from settings. Optional central access enforcement checks existing sessions, MCP credentials and owner jobs against the stored Microapps ID subject; see [access integration and cutover](docs/access-groups.md).

## Run the hosted server

Requires Go 1.26.11+, Node 22.13+, PostgreSQL, and a Microapps ID app registration (see below). The Microapps ID Go client is a private module: set `GOPRIVATE=github.com/olegpustovit/identity` and authenticated Git access (for example `git config --global url."https://x-access-token:$TOKEN@github.com/".insteadOf https://github.com/`). CI uses the `IDENTITY_READ_TOKEN` secret; Docker builds take `--secret id=github_token,src=<file>`.

```sh
cp .env.example .env
# Set MAIL_* values; export them into the process environment.
make server
./mail-server
```

`cmd/mail` reads environment variables directly. The root stdio command also supports `.env` through its existing configuration loader.

| Variable | Purpose |
| --- | --- |
| `MAIL_BASE_URL` | Public HTTPS origin, without trailing slash |
| `MAIL_ADDR` | Listen address; defaults to `127.0.0.1:4290` |
| `MAIL_POSTGRES_URI` | PostgreSQL URI; application database is `mail` |
| `MAIL_ENCRYPTION_KEY` | Base64 encoding of 32 random bytes; generate once with `openssl rand -base64 32` |
| `MAIL_ID_ISSUER` | Microapps ID issuer; defaults to `https://id.microapps.space` |
| `MAIL_ID_CLIENT_ID` | Client ID of the Mail app registered in Microapps ID (required) |
| `MAIL_ID_CLIENT_SECRET` | Client secret for a confidential registration (omit for a public PKCE client) |
| `MAIL_ID_ACCESS_ENABLED` | Literal `true` or `false`; default false pending reviewed cutover. True requires a confidential client secret and stable subject bindings. |
| `MAIL_ID_COOKIE_KEY` | Base64 encoding of an independent random 32-byte key for the sign-in flow cookie; `openssl rand -base64 32`, persisted across restarts, never the encryption key (required) |

The server refuses to start without a valid Microapps ID configuration, and performs provider discovery at startup. Register the app in Microapps ID with the exact redirect URI `https://mail.microapps.space/api/auth/id/callback`. Sign-in uses `GET /api/auth/id/login`, `GET /api/auth/id/callback` and `POST /api/auth/id/logout`; the retired local routes (`POST /auth/login`, `/auth/register`, `/auth/resend`, `/auth/forgot`, `/auth/reset`, `GET /auth/verify`) answer 403 `{"code":"identity_required","error":"Sign in with Microapps ID."}`. The session cookie is `__Host-mail_session`.

The old `users` collection (password hashes) is no longer read; it is not migrated. Linked Microapps ID subjects are stored in `identities` (unique subject and unique email).

Keep the encryption key backed up separately with your database backup. Replacing or losing it makes stored mailbox credentials unreadable. Secrets belong in private service environment files, never in Git.

Docker builds the React assets and hosted Go binary. Publish port 4290 and supply the same `MAIL_*` variables. PostgreSQL is checked at startup.

## Deploy

Deploys go through the Aquifer MCP server as app `mail`. Build with
`make release-stage` (Linux arm64, glibc 2.35 or earlier), then follow
Aquifer's `guide`. Never build on the VM.

- Release folder `.release/`, with executable `mail-server` at its root.
- Aquifer's live health path defaults to `/` on port 4290. App health is
  `/healthz` and sync readiness is `/healthz/sync`.
- Required secrets are `MAIL_POSTGRES_URI`, `MAIL_ENCRYPTION_KEY`,
  `MAIL_ID_CLIENT_ID`, and `MAIL_ID_COOKIE_KEY`. The confidential production
  registration also uses `MAIL_ID_CLIENT_SECRET`. Values stay in Aquifer.

## Mail synchronization and offline storage

The server keeps an owner/account-scoped metadata mirror in PostgreSQL. One IMAP connection follows Inbox changes with IDLE; separate command connections handle browser actions and background/MCP work so prefetching does not delay opening mail. Other folders are checked every 30 seconds while a browser stream or recent MCP call is active, and every ten minutes otherwise. Servers without IDLE use polling. Folder UIDVALIDITY changes reset that folder's replica.

Browsers share a worker and an IndexedDB replica, with a dedicated-worker fallback. Downloaded bodies use a 200 MB LRU cache on the device. Queued changes survive reloads and are removed only after the server journal confirms them. Signing out or unlinking clears the device replica. Privacy settings can clear downloaded bodies separately. Metadata and its journal are readable to database administrators; scheduled message payloads and push subscription secrets are encrypted with the service encryption key.

The browser warms up to 30 nearby conversations, prioritizing hovered and adjacent messages and fetching the newest message in each thread. Data Saver disables speculative downloads, and messages over 8 MiB are opened on demand. Exact-identity server-cached bodies are served without waiting for iCloud; uncached bodies still require network access. Body downloads survive sync-stream reconnects and are cancelled when their cache or account is cleared.

Email and attachment reads reject MIME messages over 20 MiB. New messages support up to 30 attachments totaling 10 MiB. Remote images stay blocked until consent or an allowed-sender preference; the proxy validates public destinations and raster content. Embedded CID images are resolved locally. PDF previews render pages without running document scripts or forms. Mailbox content is sanitized and shown in a scriptless iframe.

Undo send and scheduled delivery live on the server, so closing the tab does not cancel them. If SMTP acceptance is uncertain, the outbox requires review and can restore a draft; it never automatically retries an ambiguous send.

## Local stdio use

The original single-user stdio interface remains available:

```sh
export ICLOUD_EMAIL=you@icloud.com
export ICLOUD_PASSWORD=xxxx-xxxx-xxxx-xxxx
go run .
```

Use an app-specific password, never your main Apple account password. IMAP uses TLS on port 993; SMTP uses STARTTLS on port 587.

Sent emails and replies are saved to the account’s Sent mailbox after SMTP accepts them, preserving the message and threading headers. Tool results include `saved_to_sent`. If filing the copy fails, the result still reports a successful send with a warning; do not resend the email. Sent copies confirm SMTP acceptance, not recipient delivery.

## Development and checks

```sh
cd web && npm ci && npm test && npm run build
# Install the test browser once, then run isolated browser and 50k-mailbox checks:
npx playwright install chromium
npm run test:browser
npm run test:performance
cd ..
go test ./...
go vet ./...
# Include Postgres integration tests; each test uses a private schema it drops afterwards. Never point the URI at production:
MAIL_TEST_POSTGRES_URI=postgres://user:pass@127.0.0.1:5432/mail_test go test -race ./...
make access-check
# Actual 25-second cancellation intervals, published SDK, simulated mail/policy transports:
make access-rehearsal
# Actual sibling Identity and Mail binaries, owned PostgreSQL, verified sign-in:
make identity-provider-check
```

The official MCP Go SDK owns protocol negotiation, Streamable HTTP and stdio framing, schema validation, and tool dispatch. Tool discovery opens no mailbox connections. Hosted tool calls share each linked mailbox's command connections and mirror with the web client; the standalone stdio command closes its connection after the session.

Mail stores no login passwords. Mailbox credentials use AES-256-GCM authenticated encryption bound to the user. Browser sessions and MCP tokens are opaque, stored hashed, checked for expiration, and scoped to the requesting user. Browser writes require a matching Origin. MCP requests require bearer authentication and reject foreign origins. Public authentication routes have bounded rate limits.

## Available Tools

The server exposes 15 MCP tools. Each tool includes schema constraints and annotations indicating whether it is read-only, destructive, or idempotent.

Every tool except `list_mailboxes` accepts an optional `mailbox` address from `list_mailboxes` (case-insensitive). Single-mailbox tools default to the primary iCloud mailbox if linked, or the first connected mailbox. `search_emails`, `count_emails`, and `list_folders` default to all connected mailboxes and also accept `mailbox: "all"` or `mailbox: "*"`.

### list_mailboxes

List the linked mailbox addresses, providers, and primary status. This tool takes no parameters.

### search_emails

Search and list emails with optional filters. Returns email headers (not full bodies) for efficiency.

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `query` | string | | Search term for subject/body |
| `folder` | string | `INBOX` | Folder name, logical role, or `all`/`*` for all folders except trash and junk |
| `last_days` | integer | `30` | Only show emails from last N days |
| `limit` | integer | `50` | Max emails to return (max 200) |
| `offset` | integer | `0` | Skip first N results (for pagination) |
| `unread_only` | boolean | `false` | Only return unread emails |
| `since` | string | | Start date (ISO 8601) |
| `before` | string | | End date (ISO 8601) |

Response includes `count` (returned), `total` (matching before offset/limit), and email summaries ordered newest first across mailboxes. A mailbox that fails is reported in `errors` while other matches remain available. Pass a result’s `mailbox`, `folder`, and `id` (as `email_id`) to follow-up tools.

### get_email

Retrieve full email content including body text, HTML, headers, and attachment list.

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `email_id` | string | *(required)* | Email UID |
| `folder` | string | `INBOX` | Mailbox folder |

### send_email

Compose and send a new email.

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `to` | string/array | *(required)* | Recipient address(es) |
| `subject` | string | *(required)* | Subject line |
| `body` | string | *(required)* | Email body |
| `cc` | string/array | | CC address(es) |
| `bcc` | string/array | | BCC address(es) |
| `html` | boolean | `false` | Whether body is HTML |

### reply_email

Reply to an existing email. Automatically sets In-Reply-To and References headers.

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `email_id` | string | *(required)* | Email UID to reply to |
| `body` | string | *(required)* | Reply body |
| `folder` | string | `INBOX` | Folder containing original email |
| `reply_all` | boolean | `false` | Reply to all recipients |
| `html` | boolean | `false` | Whether body is HTML |

### draft_email

Save an email as a draft. Supports reply drafts with automatic header threading.

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `to` | string/array | *(required)* | Recipient address(es) |
| `subject` | string | *(required)* | Subject line |
| `body` | string | *(required)* | Email body |
| `cc` | string/array | | CC address(es) |
| `bcc` | string/array | | BCC address(es) |
| `html` | boolean | `false` | Whether body is HTML |
| `reply_to_id` | string | | Original email ID for reply drafts |
| `folder` | string | `INBOX` | Folder of original email (for replies) |

### delete_email

Delete an email by moving it to trash, or permanently delete it.

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `email_id` | string | *(required)* | Email UID |
| `folder` | string | `INBOX` | Mailbox folder |
| `permanent` | boolean | `false` | Permanently delete instead of trashing |

### move_email

Move an email from one folder to another.

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `email_id` | string | *(required)* | Email UID |
| `from_folder` | string | `INBOX` | Source folder |
| `to_folder` | string | *(required)* | Destination folder |

### mark_read

Change the read/unread status of an email.

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `email_id` | string | *(required)* | Email UID |
| `folder` | string | `INBOX` | Mailbox folder |
| `read` | boolean | `true` | `true` to mark read, `false` for unread |

### flag_email

Flag an email for follow-up with optional color.

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `email_id` | string | *(required)* | Email UID |
| `flag` | string | *(required)* | `follow-up`, `important`, `deadline`, or `none` |
| `folder` | string | `INBOX` | Mailbox folder |
| `color` | string | | `red`, `orange`, `yellow`, `green`, `blue`, `purple` |

Set `flag` to `none` to remove all flags.

### count_emails

Count emails matching filters without downloading message content. Responses spanning multiple mailboxes include the combined count and a `by_mailbox` breakdown.

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `folder` | string | `INBOX` | Folder name, logical role, or `all`/`*` for all folders except trash and junk |
| `last_days` | integer | | Only count from last N days |
| `unread_only` | boolean | `false` | Only count unread |

### list_folders

List folder names for the selected mailbox. When listing multiple mailboxes, the response includes primary mailbox folders at the top level and a `mailboxes` array with the results for each mailbox.

### create_folder

Create a new mailbox folder.

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `name` | string | *(required)* | Folder name |
| `parent` | string | | Parent folder for nesting (e.g. `Work/Projects`) |

### delete_folder

Delete a mailbox folder. Non-empty folders require explicit confirmation.

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `name` | string | *(required)* | Folder name |
| `force` | boolean | `false` | Delete even if folder contains emails |

System folders (INBOX, Sent, Trash) cannot be deleted.

### get_attachment

Download an email attachment by filename.

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `email_id` | string | *(required)* | Email UID |
| `filename` | string | *(required)* | Attachment filename |
| `folder` | string | `INBOX` | Mailbox folder |
| `save_path` | string | | Unavailable on the hosted server; omit to receive base64 |

---


## License

MIT; see [LICENSE](LICENSE).
