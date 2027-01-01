//! Common middleware for the browser, OAuth, and the stateless MCP transport.
mod input;
mod mail;
mod state;
mod stream;
#[cfg(test)]
mod tests;
use crate::{
    auth::{self, Params, decode, plain, quote, reply},
    imap, mcp, mime, smtp,
    store::{self, Doc, Timestamp},
    sync::{self, Service},
};
use mote::{
    http::{Body, Ctx, Reply, Req},
    rt, upload,
};
use std::{io, time::Duration};

const MAX_BODY: usize = 20 << 20;
const MAX_MCP: usize = 12 << 20;
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; font-src 'self' data:; img-src 'self' data: blob:; connect-src 'self'; frame-src 'self' blob:; worker-src 'self'; manifest-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'";
fn protected(path: &str) -> bool {
    path == "/mcp" || path.starts_with("/api/mail/") || path.starts_with("/api/sync/")
}
pub fn take(_: &Req<'_>) -> upload::Take {
    // collect enforces the route limit after authentication, so even 413 gets Mail headers.
    upload::Take::Stream(u64::MAX)
}
fn secure(c: &mut Ctx, res: &Reply, static_404: bool) {
    for (name, value) in [
        ("X-Content-Type-Options", "nosniff"),
        ("Referrer-Policy", "no-referrer"),
        ("X-Frame-Options", "DENY"),
        ("Cache-Control", "no-store"),
        ("Content-Security-Policy", CSP),
    ] {
        if static_404 && name == "Cache-Control" {
            continue;
        }
        // Consent, event streams and the image proxy set their own stricter policy.
        if ![c.head.as_slice(), res.extra.as_bytes()]
            .iter()
            .any(|head| {
                head.split(|&b| b == b'\n').any(|line| {
                    line.get(name.len()) == Some(&b':')
                        && line[..name.len()].eq_ignore_ascii_case(name.as_bytes())
                })
            })
        {
            c.header(name, value)
        }
    }
}
fn json(c: &mut Ctx, status: u16, body: impl Into<Vec<u8>>) -> Reply {
    c.out = body.into();
    c.out.push(b'\n');
    reply(status, "application/json")
}
fn docs(values: &[Doc]) -> String {
    let mut out = String::from("[");
    for d in values {
        if out.len() > 1 {
            out.push(',')
        }
        out.push_str(&d.public_json())
    }
    out.push(']');
    out
}
#[derive(Debug)]
struct Failure(u16, String);
type Result<T> = std::result::Result<T, Failure>;
fn error(status: u16, reason: &str) -> Failure {
    Failure(status, reason.into())
}
fn bad(reason: &str) -> Failure {
    error(400, reason)
}
impl From<sync::Error> for Failure {
    fn from(_: sync::Error) -> Self {
        mote::log::event("error", "web mail operation", &[]);
        error(502, "mail_operation_failed_try_refreshing")
    }
}
impl Failure {
    fn respond(self, c: &mut Ctx) -> Reply {
        if self.0 == 409 && matches!(self.1.as_str(), CHANGED | ACCOUNT_CHANGED) {
            c.header("X-Mail-Account-Changed", "1")
        }
        json(c, self.0, format!(r#"{{"error":{}}}"#, quote(&self.1)))
    }
}
const CHANGED: &str = "account_changed_reload_before_retrying";
const ACCOUNT_CHANGED: &str = "icloud_account_changed_reload_before_retrying";

pub async fn handle(r: &Req<'_>, c: &mut Ctx, s: &Service) -> Reply {
    #[cfg(all(feature = "count", debug_assertions))]
    if r.method == "GET" && r.path == "/debug/allocs" {
        let res = plain(c, 200, &mote::count::allocations().to_string());
        secure(c, &res, false);
        return res;
    }
    if s.stopped() {
        let res = plain(c, 503, "Mail access unavailable");
        secure(c, &res, false);
        return res;
    }
    let body;
    let with_body;
    let r = if !protected(r.path) && !c.upload.is_empty() {
        body = match collect(c, MAX_BODY).await {
            Ok(v) => v,
            Err(res) => {
                secure(c, &res, false);
                return res;
            }
        };
        with_body = r.with_body(&body);
        &with_body
    } else {
        r
    };
    let mut static_404 = false;
    let res = if protected(r.path) {
        Box::pin(protect(r, c, s)).await
    } else if let Some(res) = Box::pin(s.auth().handle(r, c, s)).await {
        res
    } else if matches!(r.method, "GET" | "HEAD") && r.path == "/healthz" {
        json(
            c,
            200,
            format!(
                r#"{{"status":"ok","version":{},"access_enforced":{}}}"#,
                quote(crate::VERSION),
                s.auth().access_enabled()
            ),
        )
    } else if matches!(r.method, "GET" | "HEAD") && r.path == "/healthz/sync" {
        match rt::timeout(Duration::from_secs(2), s.sync_health()).await {
            Ok(Ok(h)) => json(
                c,
                if h.last_progress_age_sec > 180 {
                    503
                } else {
                    200
                },
                format!(
                    r#"{{"lastProgressAgeSec":{},"phase":{},"reconnects1h":{}}}"#,
                    h.last_progress_age_sec,
                    quote(&h.phase),
                    h.reconnects_1h
                ),
            ),
            _ => error(503, "sync_unavailable").respond(c),
        }
    } else if matches!(r.path, "/api/mail" | "/api/sync") {
        c.header(
            "Location",
            &format!(
                "{}/{}{}",
                r.path,
                if r.query.is_empty() { "" } else { "?" },
                r.query
            ),
        );
        reply(301, "")
    } else {
        let res = mcp::static_file(r, c);
        static_404 = res.status == 404;
        res
    };
    secure(c, &res, static_404);
    res
}
fn actor(method: &str, path: &str, prefetch: &str, token: Option<&str>) -> String {
    let mut name = if method == "GET" && path == "/api/mail/message" && prefetch == "1" {
        "prefetch:web"
    } else {
        "web"
    }
    .to_owned();
    if let Some(token) = token {
        name.push(':');
        name.push_str(&auth::hash(token)[..12]);
    }
    name
}
fn denied(c: &mut Ctx, e: auth::Error, base: &str) -> Reply {
    match e {
        auth::Error::AccessDenied => plain(c, 403, "Mail access denied"),
        auth::Error::AccessUnavailable => plain(c, 503, "Mail access unavailable"),
        _ => {
            c.header("WWW-Authenticate",&format!(r#"Bearer resource_metadata="{base}/.well-known/oauth-protected-resource", scope="mail""#));
            plain(c, 401, "authentication required")
        }
    }
}
async fn protect(r: &Req<'_>, c: &mut Ctx, s: &Service) -> Reply {
    let auth = s.auth();
    let base = &auth.base_url;
    if r.header("Host") != base.strip_prefix("https://") {
        return plain(c, 403, "forbidden host");
    }
    if r.headers("Origin")
        .any(|v| !v.is_empty() && v != base.as_bytes())
    {
        return plain(c, 403, "forbidden origin");
    }
    let q = Params::query(r.query);
    let mcp = r.path == "/mcp";
    let principal = if mcp {
        auth.authenticate_client(r).await
    } else {
        auth.session(r).await.map(|owner| {
            (
                owner,
                actor(r.method, r.path, q.get("prefetch"), auth::session_cookie(r)),
            )
        })
    };
    let (owner, actor) = match principal {
        Ok(v) => v,
        Err(e) => return denied(c, e, base),
    };
    let work = async {
        if mcp {
            let body = match collect(c, MAX_MCP).await {
                Ok(v) => v,
                Err(e) => return e,
            };
            return Box::pin(mcp::handle(&r.with_body(&body), c, s, &owner, &actor)).await;
        }
        let mailbox = match bind(r, s, &owner).await {
            Ok(v) => v,
            Err(e) => return e.respond(c),
        };
        let mail = Mail {
            s,
            scope: &mailbox.scope,
            account: &mailbox.address,
            actor: &actor,
        };
        Box::pin(mail.route(r, c, &q))
            .await
            .unwrap_or_else(|e| e.respond(c))
    };
    let mut res = match Box::pin(auth.watch_access(&owner, work)).await {
        Ok(res) => res,
        Err(e) => {
            c.out.clear();
            c.head.clear();
            return denied(
                c,
                if matches!(e, auth::Error::AccessDenied) {
                    e
                } else {
                    auth::Error::AccessUnavailable
                },
                base,
            );
        }
    };
    // MCP materializes an SSE event in c.out. Keep slow event and large JSON writes guarded too.
    if matches!(res.body, Body::Out) && (res.ctype == "text/event-stream" || c.out.len() > 64 << 10)
    {
        let data = std::mem::take(&mut c.out);
        res.body = mail::sized(c, data);
    }
    if let Body::Stream(stream) = res.body {
        let service = s.clone();
        res.body = Body::Stream(Box::pin(async move {
            service
                .auth()
                .watch_access(&owner, stream)
                .await
                .map_err(|_| io::ErrorKind::PermissionDenied)?
        }));
    }
    res
}
async fn collect(c: &mut Ctx, limit: usize) -> std::result::Result<upload::Collected, Reply> {
    match rt::timeout(Duration::from_secs(30), c.upload.collect(limit))
        .await
        .and_then(|v| v)
    {
        Ok(v) => Ok(v),
        Err(e) => Err(match upload::status(&e) {
            413 if limit == MAX_MCP => plain(c, 413, "request body exceeds 12582912 bytes"),
            413 | 400 => bad("invalid_json").respond(c),
            status => reply(status, ""),
        }),
    }
}
async fn bind(r: &Req<'_>, s: &Service, owner: &str) -> Result<auth::Mailbox> {
    if owner.is_empty() || r.header("X-Mail-Owner") != Some(owner) {
        return Err(error(403, CHANGED));
    }
    let account = r.header("X-Mail-Account").unwrap_or_default();
    let b = match s.auth().mailbox(owner, account).await {
        Ok(b) if b.id == r.header("X-Mail-Mailbox").unwrap_or_default() => b,
        Ok(_) | Err(auth::Error::MailboxNotFound) => return Err(error(409, CHANGED)),
        Err(_) => return Err(error(503, "account_unavailable")),
    };
    if auth::mailbox_owner(&b.scope) != owner {
        return Err(error(403, CHANGED));
    }
    if s.account(&b.scope).await.as_deref().ok() != Some(account) || b.address != account {
        return Err(error(409, ACCOUNT_CHANGED));
    }
    if r.method != "GET"
        && (r.header("Origin") != Some(&s.auth().base_url)
            || r.header("Content-Type").and_then(|s| s.split(';').next())
                != Some("application/json"))
    {
        return Err(error(403, "invalid_origin_or_content_type"));
    }
    Ok(b)
}
struct Mail<'a> {
    s: &'a Service,
    scope: &'a str,
    account: &'a str,
    actor: &'a str,
}
impl Mail<'_> {
    async fn open(&self) -> Result<sync::Mailbox> {
        let m = self
            .s
            .mailbox(self.scope, self.actor)
            .await
            .map_err(|_| error(502, "mailbox_unavailable_check_connection"))?;
        if m.address() != self.account
            || self.s.account(self.scope).await.as_deref().ok() != Some(self.account)
        {
            return Err(error(409, ACCOUNT_CHANGED));
        }
        Ok(m)
    }
    async fn route(&self, r: &Req<'_>, c: &mut Ctx, q: &Params) -> Result<Reply> {
        let path = r
            .path
            .strip_prefix("/api/mail/")
            .unwrap_or_else(|| &r.path[5..]);
        if r.path.starts_with("/api/sync/") && !matches!(path, "sync/stream" | "sync/bootstrap") {
            return Ok(plain(c, 404, "404 page not found"));
        }
        let parts: Vec<_> = path
            .split('/')
            .map(|s| decode(s, false).unwrap_or_default())
            .collect();
        let p: Vec<_> = parts.iter().map(String::as_str).collect();
        if p.contains(&"") {
            return Ok(plain(c, 404, "404 page not found"));
        }
        let get = "GET, HEAD";
        let methods = match p.as_slice() {
            [
                "folders" | "messages" | "message" | "attachment" | "search" | "activity" | "rules"
                | "operations",
            ]
            | ["thread", _]
            | ["sync", "history" | "bootstrap" | "stream"] => get,
            ["mutate" | "remote-image" | "send" | "draft"]
            | ["activity", _, "undo"]
            | ["rules", "preview" | "apply"]
            | ["rules", "jobs", _, "retry"]
            | ["operations", _, _]
            | ["outbox", _, "restore"] => "POST",
            ["preferences"] => "GET, HEAD, PATCH, PUT",
            ["outbox" | "push"] => "GET, HEAD, POST",
            ["outbox" | "push", _] => "DELETE",
            _ => return Ok(plain(c, 404, "404 page not found")),
        };
        if !methods.split(", ").any(|m| m == r.method) {
            c.header("Allow", methods);
            return Ok(plain(c, 405, "Method Not Allowed"));
        }
        let method = if r.method == "HEAD" { "GET" } else { r.method };
        match (method, p.as_slice()) {
            ("GET", ["sync", "stream"]) => self.stream(r, c, q).await,
            ("GET", ["sync", "bootstrap"]) => self.bootstrap(r, c).await,
            ("GET", ["sync", "history"]) => self.history(c, q).await,
            ("GET", ["folders" | "messages" | "message" | "attachment" | "search"]) => {
                Box::pin(self.read(c, p[0], q)).await
            }
            ("POST", ["send" | "draft" | "outbox"]) => {
                let mut body = match collect(c, MAX_BODY).await {
                    Ok(body) => body,
                    Err(res) => return Ok(res),
                };
                let kind = p[0].to_owned();
                // Revocation drops the caller, but the worker still owns the bytes and their charge.
                let parsed = mote::task::spawn(async move {
                    let data = body.take_bytes();
                    let parsed = rt::blocking(move || input::compose(&data, &kind)).await;
                    drop(body);
                    parsed
                })
                .join()
                .await
                .ok()
                .and_then(std::result::Result::ok)
                .ok_or_else(|| error(503, "mail_state_unavailable"))??;
                Box::pin(self.compose(c, parsed)).await
            }
            _ => {
                let body = match collect(c, if method == "GET" { MAX_BODY } else { 1 << 20 }).await
                {
                    Ok(body) => body,
                    Err(res) => return Ok(res),
                };
                match p.as_slice() {
                    ["mutate"] => Box::pin(self.mutate(c, &body)).await,
                    ["remote-image"] => mail::remote(c, &body).await,
                    _ => Box::pin(self.state(r, c, method, &p, &body)).await,
                }
            }
        }
    }
}
