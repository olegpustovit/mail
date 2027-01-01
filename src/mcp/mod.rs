//! The HTTP route authenticates before collecting the body. Stdio has its own local session.
mod catalog;
mod search;
#[cfg(test)]
mod tests;
mod tools;
mod wire;

use crate::{auth, imap, smtp, stdio, store::Doc, sync};
use catalog::TOOLS;
use mote::{
    http::{Ctx, Reply, Req},
    rt, task,
};
use mote_mcp::{Call, Server, ToolResult};
use std::{rc::Rc, time::Duration};
pub use wire::static_file;

type Result<T> = std::result::Result<T, String>;
const MISSING: &str = "mailbox not found; use list_mailboxes to see connected addresses";
const INTERNAL: &str = "internal tool error";

pub(crate) struct Caller {
    service: sync::Service,
    owner: String,
    actor: String,
}
enum Account {
    Hosted(sync::Mailbox),
    Local(Box<stdio::Mailbox>),
}

// Command and hosted mailboxes have matching signatures but different error types.
macro_rules! command {
    ($account:expr, $method:ident($($arg:expr),* $(,)?)) => {
        match $account {
            Account::Hosted(m)=>m.$method($($arg),*).await,
            Account::Local(m)=>m.$method($($arg),*).await.map_err(sync::Error::from),
        }
    };
}
use command;

fn server() -> Server<Caller> {
    Server::new_typed("Terminal Mail Server", crate::VERSION, &TOOLS).legacy_versions()
}

pub async fn handle(
    r: &Req<'_>,
    c: &mut Ctx,
    state: &sync::Service,
    owner: &str,
    actor: &str,
) -> Reply {
    let caller = Caller {
        service: state.clone(),
        owner: owner.into(),
        actor: actor.into(),
    };
    let mut reply = server()
        .allow_origin(&state.auth().base_url)
        .handle_authenticated(r, c, caller)
        .await;
    if reply.status == 200 && !c.out.is_empty() {
        wire::legacy(&mut c.out, r.body);
        c.out.splice(..0, b"event: message\ndata: ".iter().copied());
        c.out.extend_from_slice(b"\n\n");
        reply.ctype = "text/event-stream";
        reply.extra = "cache-control: no-cache, no-transform\r\n";
    } else if reply.status == 202 {
        reply.ctype = "";
    }
    reply
}

pub(crate) async fn stdio_line(line: &[u8]) -> std::io::Result<Vec<u8>> {
    thread_local! {static STDIO:Rc<Server<Caller>>=Rc::new(server());}
    let mut out = STDIO.with(Rc::clone).stdio_line(line).await?;
    if !out.is_empty() {
        out.pop();
        wire::legacy(&mut out, line);
        out.push(b'\n');
    }
    Ok(out)
}

fn error(e: sync::Error) -> String {
    match e {
        sync::Error::Auth(auth::Error::Database(_))
        | sync::Error::Store(crate::store::Error::Db(_)) => INTERNAL.into(),
        _ => e.to_string(),
    }
}

async fn open(caller: Option<&Caller>, info: &auth::Mailbox) -> Result<Account> {
    let Some(c) = caller else {
        return stdio::open().await.map(Account::Local);
    };
    let m = c
        .service
        .mailbox(&info.scope, &c.actor)
        .await
        .map_err(error)?;
    if !m.address().eq_ignore_ascii_case(&info.address) {
        return Err(
            "mailbox account changed; use list_mailboxes to refresh connected addresses".into(),
        );
    }
    Ok(Account::Hosted(m))
}

fn select(boxes: &mut Vec<auth::Mailbox>, selector: &str, across: bool) -> Result<()> {
    if !across || !(selector.is_empty() || selector == "*" || selector.eq_ignore_ascii_case("all"))
    {
        if !selector.is_empty() {
            boxes.retain(|b| b.address.eq_ignore_ascii_case(selector));
        }
        boxes.truncate(1);
    }
    if boxes.is_empty() {
        return Err(MISSING.into());
    }
    Ok(())
}

fn tag(doc: &mut Doc, info: &auth::Mailbox) {
    doc.set("mailbox", &info.address);
    if !info.provider.is_empty() {
        doc.set("provider", &info.provider)
    }
}
fn number(doc: &mut Doc, key: &str, n: usize) {
    doc.set_raw(key, &n.to_string()).unwrap();
}
fn flag(doc: &mut Doc, key: &str, on: bool) {
    doc.set_raw(key, if on { "true" } else { "false" }).unwrap();
}
fn folder(args: &Doc, key: &str) -> String {
    let name = args.text(key);
    if name.is_empty() {
        "INBOX".into()
    } else {
        name
    }
}
fn list(boxes: &[auth::Mailbox], owner: &str) -> String {
    let mut out = Doc::default();
    number(&mut out, "count", boxes.len());
    let rows = boxes
        .iter()
        .map(|b| {
            let mut row = Doc::default();
            row.set("address", &b.address);
            row.set("provider", &b.provider);
            if b.scope == owner {
                flag(&mut row, "primary", true)
            }
            row
        })
        .collect::<Vec<_>>();
    out.set_docs("mailboxes", &rows);
    out.json()
}

async fn run(name: &'static str, call: Call<Caller>) -> ToolResult {
    let work = dispatch(name, call.subject, call.args.raw());
    match rt::timeout(Duration::from_secs(60), work).await {
        Ok(Ok(text)) => ToolResult::text(text),
        Ok(Err(message)) => ToolResult::error(message),
        Err(_) => ToolResult::error(match name {
            "send_email" => unknown("send email"),
            "reply_email" => unknown("send reply"),
            "draft_email" => unknown("save draft"),
            "move_email" => unknown("move email"),
            _ => "context deadline exceeded".into(),
        }),
    }
}
fn unknown(action: &str) -> String {
    format!(
        "{action} outcome is unknown because the operation timed out or was canceled; check the mailbox before retrying"
    )
}

async fn dispatch(name: &'static str, caller: Option<Caller>, raw: &str) -> Result<String> {
    let args = Doc::parse(raw).map_err(|_| "invalid arguments")?;
    tools::validate(&args)?;
    let mail = if matches!(name, "draft_email" | "send_email") {
        Some(tools::outgoing(&args)?)
    } else {
        None
    };
    let across = matches!(name, "list_folders" | "count_emails" | "search_emails");
    let query = across
        .then(|| search::Query::new(name, &args))
        .transpose()?;
    let (owner, mut boxes) = match &caller {
        Some(c) => {
            if c.owner.is_empty() {
                return Err("unauthorized".into());
            }
            let boxes = c
                .service
                .auth()
                .mailboxes(&c.owner)
                .await
                .map_err(|e| error(e.into()))?;
            (c.owner.as_str(), boxes)
        }
        None => ("", vec![stdio::info()?]),
    };
    if name == "list_mailboxes" {
        return Ok(list(&boxes, owner));
    }
    select(&mut boxes, &args.text("mailbox"), across).map_err(|s| search::failure(name, s))?;
    if let Some(mut query) = query {
        query.filters.sort_by_date = caller.is_some();
        return query.across(caller.as_ref(), owner, &boxes).await;
    }
    let info = boxes.remove(0);
    let mut account = open(caller.as_ref(), &info).await?;
    if matches!(name, "get_email" | "get_attachment") {
        return tools::read(name, &args, &info, &mut account).await;
    }
    // Dropping the request must not abandon SMTP DATA, Sent filing or an IMAP mutation.
    finish(async move { tools::write(name, args, info, account, mail).await }).await
}
async fn finish(work: impl Future<Output = Result<String>> + 'static) -> Result<String> {
    let live = rt::live();
    task::spawn(async move {
        let _live = live;
        work.await
    })
    .join()
    .await
    .map_err(|_| INTERNAL)?
}
