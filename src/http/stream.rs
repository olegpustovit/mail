use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as URL};
use flate2::{Compression, write::GzEncoder};
use mote::http::Out;
use std::{io::Write, time::Instant};

fn history_cursor(value: &str) -> Option<(Option<Timestamp>, String)> {
    if value.is_empty() {
        return Some((None, String::new()));
    }
    let raw = URL.decode(value).ok()?;
    if raw.len() > 1024 {
        return None;
    }
    let d = Doc::parse(std::str::from_utf8(&raw).ok()?).ok()?;
    let date = Service::parse_timestamp(&d.text("date")).ok()?;
    let key = d.text("key");
    if key.is_empty() || date.unix_micros() == -62_135_596_800_000_000 {
        return None;
    }
    Some((Some(date), key))
}
fn next_cursor(d: &Doc) -> String {
    URL.encode(format!(
        r#"{{"date":{},"key":{}}}"#,
        quote(&d.text("date")),
        quote(&d.text("key"))
    ))
}
fn resume(last: Option<&str>, query: &str) -> Result<i64> {
    match last.filter(|v| !v.is_empty()).unwrap_or(query) {
        "" => Ok(0),
        v => v
            .parse()
            .ok()
            .filter(|n| *n >= 0)
            .ok_or_else(|| bad("invalid_sync_cursor")),
    }
}
impl Mail<'_> {
    pub(super) async fn history(&self, c: &mut Ctx, q: &Params) -> Result<Reply> {
        let (before, key) =
            history_cursor(q.get("before")).ok_or_else(|| bad("invalid_history_cursor"))?;
        let page = self
            .s
            .history(self.scope, self.account, (before, &key), PAGE, HISTORY)
            .await?;
        let mut w = Writer::new(c, false);
        let (s, scope, account) = self.streamed();
        Ok(Reply {
            status: 200,
            ctype: "application/json",
            extra: "",
            body: Body::Stream(Box::pin(async move {
                w.send(br#"{"messages":["#.to_vec()).await?;
                let (rows, last) = w.pages(&s, &scope, &account, page, 2000, HISTORY).await?;
                let next = last.as_ref().map(next_cursor).unwrap_or_default();
                let tail = format!(r#"],"next":"{next}","complete":{}}}"#, rows < 2000);
                w.finish(tail.into()).await
            })),
        })
    }
    pub(super) async fn bootstrap(&self, r: &Req<'_>, c: &mut Ctx) -> Result<Reply> {
        self.s.start(self.scope).await?;
        let batch = self.s.bootstrap(self.scope, self.account).await?;
        let prefs = self.s.preferences(self.scope).await?;
        // The changes after batch.cursor follow on the stream, so later pages may already hold them.
        let page = self
            .s
            .history(self.scope, self.account, (None, ""), PAGE, BOOTSTRAP)
            .await?;
        let gzip = r
            .header("Accept-Encoding")
            .is_some_and(|s| s.contains("gzip"));
        if gzip {
            c.header("Content-Encoding", "gzip");
            c.header("Vary", "Accept-Encoding")
        }
        let mut w = Writer::new(c, gzip);
        let (s, scope, account) = self.streamed();
        Ok(Reply {
            status: 200,
            ctype: "application/x-ndjson",
            extra: "",
            body: Body::Stream(Box::pin(async move {
                w.send(head(&batch, &prefs)).await?;
                w.pages(&s, &scope, &account, page, 2000, BOOTSTRAP).await?;
                w.finish(ready(batch.cursor)).await
            })),
        })
    }
    fn streamed(&self) -> (Service, String, String) {
        (self.s.clone(), self.scope.into(), self.account.into())
    }
    pub(super) async fn stream(&self, r: &Req<'_>, c: &mut Ctx, q: &Params) -> Result<Reply> {
        let watch = self.s.watch(self.scope)?;
        let cursor = resume(r.header("Last-Event-ID"), q.get("cursor"))?;
        self.s.start(self.scope).await?;
        let missing = self
            .s
            .history_missing(self.scope, self.account, cursor)
            .await?;
        let out = c.stream();
        let s = self.s.clone();
        let scope = self.scope.to_owned();
        let account = self.account.to_owned();
        let token = auth::session_cookie(r).unwrap_or_default().to_owned();
        c.header("Cache-Control", "no-store, no-transform");
        c.header("X-Accel-Buffering", "no");
        Ok(Reply {
            status: 200,
            ctype: "text/event-stream",
            extra: "",
            body: Body::Stream(Box::pin(async move {
                let _watch = watch;
                if missing {
                    return out.send(b"event: reset\ndata: {}\n\n").await;
                }
                events(&out, &s, &scope, &account, &token, cursor).await
            })),
        })
    }
}
async fn events(
    out: &Out,
    s: &Service,
    scope: &str,
    account: &str,
    token: &str,
    mut cursor: i64,
) -> io::Result<()> {
    out.send(b": connected\n\n").await?;
    let period = Duration::from_secs(15);
    let mut tick = Instant::now() + period;
    while !rt::draining() && !s.stopped() {
        // Observe the topic before the query, so a commit during the query cannot be lost.
        let topic = s.changed(scope);
        let mut seen = topic.seq();
        let Ok(changes) = s.changes(scope, account, cursor).await else {
            break;
        };
        let full = changes.len() == 1000;
        for (seq, data) in changes {
            out.send(format!("id: {seq}\nevent: change\ndata: {data}\n\n").as_bytes())
                .await?;
            cursor = seq;
        }
        if Instant::now() < tick {
            if full {
                continue;
            }
            match rt::timeout(
                tick.saturating_duration_since(Instant::now()),
                topic.next(&mut seen, out),
            )
            .await
            {
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(_) => (),
            }
        }
        if s.auth().session_token(token).await.as_deref().ok() != Some(auth::mailbox_owner(scope)) {
            return out.send(b"event: auth_required\ndata: {}\n\n").await;
        }
        if s.account(scope).await.as_deref().ok() != Some(account) {
            return out.send(b"event: account_changed\ndata: {}\n\n").await;
        }
        out.send(b": heartbeat\n\n").await?;
        tick += period;
    }
    Ok(())
}
// Messages held in memory at a time, whatever the size of the mailbox.
const PAGE: usize = 250;
const HISTORY: (&str, &str) = (",", "");
const BOOTSTRAP: (&str, &str) = (r#"{"type":"msg","message":"#, "}\n");

fn head(batch: &sync::Bootstrap, prefs: &Doc) -> Vec<u8> {
    let mut out = format!(
        "{{\"type\":\"bootstrap\",\"syncId\":{},\"status\":{},\"prefs\":{}}}\n",
        batch.cursor,
        batch.status.public_json(),
        prefs.public_json()
    );
    for d in &batch.folders {
        out.push_str(r#"{"type":"folder","folder":"#);
        out.push_str(&d.public_json());
        out.push_str("}\n");
    }
    out.into()
}
fn ready(cursor: i64) -> Vec<u8> {
    format!("{{\"type\":\"ready\",\"syncId\":{cursor}}}\n").into()
}
struct Writer {
    out: Out,
    gzip: Option<GzEncoder<Vec<u8>>>,
}
impl Writer {
    fn new(c: &Ctx, gzip: bool) -> Self {
        Self {
            out: c.stream(),
            gzip: gzip.then(|| GzEncoder::new(Vec::new(), Compression::fast())),
        }
    }
    async fn send(&mut self, mut data: Vec<u8>) -> io::Result<()> {
        if let Some(mut gz) = self.gzip.take() {
            let (gz, packed) = rt::blocking(move || {
                gz.write_all(&data)?;
                let packed = std::mem::take(gz.get_mut());
                io::Result::Ok((gz, packed))
            })
            .await??;
            self.gzip = Some(gz);
            data = packed;
        }
        for chunk in data.chunks(64 << 10) {
            self.out.send(chunk).await?
        }
        Ok(())
    }
    async fn finish(mut self, tail: Vec<u8>) -> io::Result<()> {
        self.send(tail).await?;
        if let Some(gz) = self.gzip.take() {
            self.out.send(&gz.finish()?).await?
        }
        Ok(())
    }
    /// Sends pages until limit, holding no database connection while the client reads.
    async fn pages(
        &mut self,
        s: &Service,
        scope: &str,
        account: &str,
        mut page: sync::Page,
        limit: usize,
        wrap: (&str, &str),
    ) -> io::Result<(usize, Option<Doc>)> {
        let mut rows = 0;
        let mut last = None;
        while page.rows > 0 {
            let mut json = std::mem::take(&mut page.json);
            if rows == 0 && wrap == HISTORY {
                json[0] = b' ' // no comma before the first
            }
            rows += page.rows;
            let d = page.last().map_err(io::Error::other)?;
            self.send(json).await?;
            if page.rows < PAGE || rows >= limit {
                return Ok((rows, Some(d)));
            }
            let date = Service::parse_timestamp(&d.text("date")).map_err(io::Error::other)?;
            page = s
                .history(scope, account, (Some(date), &d.text("key")), PAGE, wrap)
                .await
                .map_err(io::Error::other)?;
            last = Some(d);
        }
        Ok((rows, last))
    }
}
pub(super) fn array(c: &Ctx, head: &'static str, docs: Vec<Doc>, tail: String) -> Reply {
    let items = docs.into_iter().enumerate().map(|(i, d)| {
        let mut item = d.public_json();
        if i != 0 {
            item.insert(0, ',')
        }
        item
    });
    let lines = std::iter::once(head.to_owned())
        .chain(items)
        .chain(std::iter::once(tail));
    Reply {
        status: 200,
        ctype: "application/json",
        extra: "",
        body: Body::Stream(Box::pin(write_lines(c.stream(), lines))),
    }
}
async fn write_lines(
    out: Out,
    lines: impl Iterator<Item = String> + Send + 'static,
) -> io::Result<()> {
    let mut lines = lines.peekable();
    loop {
        let (remaining, bytes) = rt::blocking(move || {
            let mut chunk = Vec::new();
            for line in lines.by_ref() {
                chunk.extend_from_slice(line.as_bytes());
                chunk.push(b'\n');
                if chunk.len() >= 64 << 10 {
                    break;
                }
            }
            let more = lines.peek().is_some();
            (more.then_some(lines), chunk)
        })
        .await?;
        for chunk in bytes.chunks(64 << 10) {
            out.send(chunk).await?
        }
        let Some(more) = remaining else { return Ok(()) };
        lines = more;
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gzip_ndjson_crosses_multiple_worker_chunks() {
        use std::{io::Read, net::TcpListener};
        async fn handler(_: &Req<'_>, c: &mut Ctx) -> Reply {
            let mut w = Writer::new(c, true);
            Reply {
                status: 200,
                ctype: "application/x-ndjson",
                extra: "",
                body: Body::Stream(Box::pin(async move {
                    let batch = sync::Bootstrap {
                        cursor: 12,
                        folders: vec![],
                        status: Doc::default(),
                    };
                    w.send(head(&batch, &Doc::default())).await?;
                    let raw = format!(r#"{{"subject":"{}","_owner":"secret"}}"#, "a".repeat(4096));
                    for _ in 0..3 {
                        let mut page = Vec::new();
                        for _ in 0..14 {
                            page.extend_from_slice(BOOTSTRAP.0.as_bytes());
                            store::write_public(&mut page, &raw).unwrap();
                            page.extend_from_slice(BOOTSTRAP.1.as_bytes());
                        }
                        w.send(page).await?;
                    }
                    w.finish(ready(batch.cursor)).await
                })),
            }
        }
        rt::run(async {
            let addr = mote::test::address();
            let listener = TcpListener::bind(addr).unwrap();
            rt::spawn(async move {
                upload::serve_on(listener, upload::Limits::default(), take, &handler)
                    .await
                    .unwrap()
            });
            let mut res = mote::client::send(
                rt::Io::connect(addr).await.unwrap(),
                b"GET / HTTP/1.1\r\nHost: local\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
            let mut bytes = Vec::new();
            while let Some(chunk) = res.next().await.unwrap() {
                bytes.extend_from_slice(chunk)
            }
            let mut text = String::new();
            flate2::read::GzDecoder::new(bytes.as_slice())
                .read_to_string(&mut text)
                .unwrap();
            assert_eq!(text.lines().count(), 44);
            assert!(!text.contains("secret"));
            assert!(text.lines().all(|s| mote::json::valid(s.as_bytes())));
            assert_eq!(
                text.lines().last().unwrap(),
                r#"{"type":"ready","syncId":12}"#
            );
            rt::stop();
        })
        .unwrap()
    }
    #[test]
    fn cursors_and_private_fields() {
        assert_eq!(resume(Some("13"), "bad").unwrap(), 13);
        assert_eq!(resume(Some(""), "7").unwrap(), 7);
        assert_eq!(resume(None, "").unwrap(), 0);
        assert!(resume(Some("-1"), "4").is_err());
        assert!(history_cursor("bad").is_none());
        let d =
            Doc::parse(r#"{"key":"key","date":"2024-01-02T12:01:00Z","_owner":"secret"}"#).unwrap();
        let (time, key) = history_cursor(&next_cursor(&d)).unwrap();
        assert_eq!(key, "key");
        assert_eq!(time.unwrap().unix_micros(), 1704196860000000);
        let batch = sync::Bootstrap {
            cursor: 3,
            folders: vec![d],
            status: Doc::default(),
        };
        let lines = String::from_utf8(head(&batch, &Doc::default())).unwrap();
        assert_eq!(lines.lines().count(), 2);
        assert!(
            lines
                .lines()
                .all(|l| mote::json::valid(l.as_bytes()) && !l.contains("secret"))
        );
    }
}
