#![forbid(unsafe_code)]
mod auth;
mod config;
mod db;
mod http;
mod imap;
mod mcp;
mod mime;
mod publichttp;
mod smtp;
mod stdio;
mod store;
mod sync;
mod ui;

use mote::{log, rt, upload};
use std::{cell::Cell, env, io, net::TcpListener, rc::Rc, time::Duration};

pub const VERSION: &str = match option_env!("MAIL_VERSION") {
    Some(v) => v,
    None => "dev",
};

fn main() -> io::Result<()> {
    #[cfg(feature = "parity")]
    config::init()?;
    if env::args_os().nth(1).as_deref() == Some("stdio".as_ref()) {
        return stdio::run();
    }
    let url: &str =
        config::database(&config::setting("MAIL_POSTGRES_URI", "APP_DATABASE_URL"))?.leak();
    mote_pg::configure(url, 16);
    let addr = config::setting("MAIL_ADDR", "APP_LISTEN");
    let addr = if addr.is_empty() {
        "127.0.0.1:4290".into()
    } else if addr.starts_with(':') {
        format!("0.0.0.0{addr}")
    } else {
        addr
    };
    log::paths(|_| "");
    rt::shutdown_grace(30);
    let failure = Rc::new(Cell::new(None));
    let result = failure.clone();
    rt::run(async move {
        if let Err(e) = serve(url, addr).await {
            result.set(Some(io::Error::other(e.to_string())));
            rt::stop();
        }
    })?;
    failure.take().map_or(Ok(()), Err)
}

async fn serve(url: &str, addr: String) -> Result<(), Box<dyn std::error::Error>> {
    rt::timeout(Duration::from_secs(20), store::start(url)).await??;
    let auth = Rc::new(rt::timeout(Duration::from_secs(20), auth::Service::from_env()).await??);
    let state = sync::Service::new(auth.clone(), &env::var("MAIL_ENCRYPTION_KEY")?).await?;
    for scope in auth.connected_owners().await? {
        if auth::allowed(auth::mailbox_owner(&scope)) && state.start(&scope).await.is_err() {
            log::event("warn", "resume connected mailbox", &[])
        }
    }
    state.configure_push(&auth.base_url);
    let listener = rt::blocking(move || TcpListener::bind(addr)).await??;
    let service = state.clone();
    let handler = Box::leak(Box::new(
        async move |r: &mote::http::Req<'_>, c: &mut mote::http::Ctx| {
            http::handle(r, c, &service).await
        },
    ));
    let _live = rt::live();
    log::event("info", "mail server listening", &[]);
    let result = upload::serve_on(listener, upload::Limits::default(), http::take, handler).await;
    state.close().await?;
    Ok(result?)
}
