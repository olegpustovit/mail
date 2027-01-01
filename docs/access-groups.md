# Central app access integration

Mail's integration is locally qualified. Production has not been changed. Provider migration, reviewed seed grants, legacy verification, per-app cutover and the other apps remain requirements of the complete access-groups proposal.

## Configuration and identity

`MAIL_ID_ACCESS_ENABLED` defaults false and accepts only literal `true`/`false`. Enabling requires confidential `MAIL_ID_CLIENT_ID`/`MAIL_ID_CLIENT_SECRET`; public PKCE credentials alone cannot call the central endpoint. Access checking is configured before Mail starts any owner monitors, rules, scheduled jobs, push or prefetch loops.

A fresh decision precedes signed callback linking. Local verified-email admission (`@olegpustovit.com` or the existing exact owner address) remains in force. `identities` uniquely binds stable subject `_id` to the original mailbox owner email. A later verified email change does not move the mailbox to a different owner. No local-owner bypass exists.

New sessions, consent records, authorization codes, OAuth access and refresh credentials retain a private `subject` field. Enforced resolution requires both that field and the current stored binding; legacy records without it fail closed. The subject is not returned by account/client JSON. Long cookie/token expiration never renews central eligibility.

Before cutover, inventory legacy sessions and MCP grants without changing them. Have eligible users sign in again and explicitly authorize their clients to obtain bound credentials, or complete a separately reviewed migration with evidence of exact stable ownership. Do not silently infer old credential subjects from a caller's email. Owner jobs require a valid stored identity binding. Manual central grants do not fabricate verified-email proof for old ID accounts; the provider's legacy proof issue must be resolved before changing production behavior.

## Coverage and cancellation

| Boundary | Enforcement |
| --- | --- |
| ID callback | Fresh confidential decision before linking; Mail verifies issuer/signature/audience/nonce/verified email; local admission remains. |
| Browser/session controls | Bound-subject checks cover mail, sync, account, client and session APIs. Account connection validation uses a cancelable IMAP setup. Login, logout and health remain available with a blocked cookie. |
| OAuth | Fresh eligibility before consent/code issuance, code redemption and refresh. Existing client/resource/redirect/PKCE/single-use checks remain. Denied/unavailable refresh does not consume a valid credential. |
| MCP | Every bearer request validates its bound record, then retains a watched request context. Stateless Streamable HTTP propagates cancellation to the tool dependency and mail work. |
| Browser sync/download/remote image | Protected request owns the watched lifetime; sync heartbeat also checks the local session. Context cancellation stops streams and upstream work. A per-response write deadline also interrupts blocked socket writes; bootstrap checks cancellation between rows. |
| IMAP monitors | Owner's stored subject controls the entire monitor, including idle IDLE connections and reconciliation. Revocation/outage closes the wire; restoration starts a new monitor instead of reusing a canceled one. |
| Commands and SMTP | Borrowed IMAP commands terminate on context cancellation, even for legacy protocol calls that ignore context. Release waits for the abort callback before returning the serialized lane. SMTP closes its wire on cancellation. |
| Scheduled sends/snooze/folder recovery/rules | Check before dispatch/claim and watch active work. Denial/unavailability pauses without consuming attempts; deferred eligibility prevents one blocked owner starving other dispatchable owners. |
| Prefetch and push | Owner check precedes reading/downloading/delivering. Existing local active-session and account requirements remain; denial does not remove a subscription. |
| Outcome maintenance | Bounded cancellation-independent database finalization records uncertain/sent results to prevent duplicates. Post-send refresh re-enters owner enforcement; borrowed IMAP wires cannot escape cancellation for a Sent copy. A send with ambiguous acceptance remains `uncertain`, never automatically retried. |
| Independent maintenance and stdio | Schema/index/recovery metadata, retention cleanup and explicit root stdio configuration are service maintenance or independent machine use. Hosted iCloud credentials and account-owned OAuth grants remain human work. |

The helper permits at most 60 seconds of positive caching, measured from request start. Watched work starts with a fresh decision, then checks fresh every 25 seconds with a two-second total bound per attempt. This prevents an older near-expiry lease from adding an extra interval to active work. Failure/denial invalidates the old positive lease. Controlled-clock tests use the production intervals; no continued traffic is needed for cancellation. Already delivered messages or downloaded bytes cannot be recalled.

## Qualification

`make test` covers stable, foreign and missing bindings, typed 403/503 failures, watcher timeout and release, job pauses, and the production 25-second check interval with its two-second bound (`T_SLOW=1 mote t`). `make parity` signs in through a local provider and covers allow, deny and outage decisions, blocked-cookie logout, OAuth issuance, refresh and revocation.

The reports in `measurements/` were taken from the earlier Go server in November 2026.

Tests use a disposable PostgreSQL named by `APP_DATABASE_URL`. No test uses production accounts, grants, databases or iCloud delivery.

## Deployment and rollback

See [Deploy](../README.md#deploy) for the current release process. The standalone
real-iCloud sync parity check in `scripts/check-sync-parity.py` still applies to synchronization changes.

Install a supporting release in the existing mode before any later enforcement cutover. Complete the provider migration/verification and reviewed policy first, reconcile legacy credentials, then change only the intended app's protected flag and verify its full acceptance suite. Do not use flag-off or a pre-enforcement binary as a policy rollback. Restore a reviewed previous policy through a new audited revision while keeping checks enabled. Deployment state and binary backups are local operations records; retain them privately until the release is accepted.
