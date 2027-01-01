//! One IMAP response at a time. Literal bytes are never scanned for protocol syntax.
use super::{Error, MAX_MESSAGE, Result};
use mote::client::Wire;

const MAX_LINE: usize = 1 << 20;
const MAX_FRAME: usize = 24 << 20;
const MAX_DEPTH: usize = 32;
const MAX_TOKENS: usize = 65536;

#[derive(Debug)]
pub(super) enum Value {
    Bytes(Vec<u8>),
    List(Vec<Value>),
    Nil,
}
impl Value {
    pub fn bytes(&self) -> &[u8] {
        match self {
            Self::Bytes(b) => b,
            _ => &[],
        }
    }
    pub fn text(&self) -> &str {
        std::str::from_utf8(self.bytes()).unwrap_or_default()
    }
    pub fn is(&self, name: &str) -> bool {
        self.bytes().eq_ignore_ascii_case(name.as_bytes())
    }
    pub fn list(&self) -> &[Value] {
        match self {
            Self::List(items) => items,
            _ => &[],
        }
    }
    pub fn flags(&self) -> Vec<String> {
        const FLAGS: &[&str] = &[
            r"\Seen",
            r"\Answered",
            r"\Flagged",
            r"\Deleted",
            r"\Draft",
            "$Forwarded",
            "$MDNSent",
            "$Junk",
            "$NotJunk",
            "$Phishing",
            "$Important",
        ];
        self.canonical(FLAGS)
    }
    pub fn canonical(&self, known: &[&str]) -> Vec<String> {
        self.list()
            .iter()
            .map(|v| {
                known
                    .iter()
                    .copied()
                    .find(|k| v.is(k))
                    .unwrap_or_else(|| v.text())
                    .to_owned()
            })
            .collect()
    }
    pub fn number<T: std::str::FromStr>(&self) -> Result<T> {
        if !self.bytes().iter().all(u8::is_ascii_digit) {
            return Err(Error::Protocol("invalid number"));
        }
        self.text()
            .parse()
            .map_err(|_| Error::Protocol("invalid number"))
    }
}

pub(super) fn field<'a>(items: &'a [Value], name: &str) -> &'a Value {
    items
        .as_chunks::<2>()
        .0
        .iter()
        .find(|kv| kv[0].is(name))
        .map_or(&Value::Nil, |kv| &kv[1])
}

#[derive(Debug, Default)]
pub(super) struct Row {
    pub tag: String,
    pub kind: String,
    pub num: u32,
    pub data: Vec<Value>,
    pub text: String,
    // Include token storage so many tiny atoms cannot bypass command budgets.
    pub size: usize,
}
impl Row {
    pub fn code(&self, name: &str) -> bool {
        self.data.first().is_some_and(|x| x.is(name))
    }
    pub fn fields(&self) -> &[Value] {
        self.data.first().map_or(&[], Value::list)
    }
}

pub(super) struct Reader<W> {
    pub io: W,
    buf: Vec<u8>,
    pos: usize,
}
impl<W: Wire> Reader<W> {
    pub fn new(io: W) -> Self {
        Self {
            io,
            buf: Vec::new(),
            pos: 0,
        }
    }
    pub fn buffered(&self) -> bool {
        self.pos < self.buf.len()
    }
    pub async fn fill(&mut self) -> Result<()> {
        if self.pos > 0 {
            self.buf.drain(..self.pos);
            if self.buf.capacity() > 65536 && self.buf.len() < 8192 {
                self.buf.shrink_to(8192)
            }
            self.pos = 0;
        }
        if self.io.read(&mut self.buf, 60).await? == 0 {
            return Err(Error::Closed);
        }
        Ok(())
    }
    async fn line(&mut self) -> Result<&[u8]> {
        let mut scanned = 0;
        loop {
            let unread = &self.buf[self.pos..];
            let cap = if unread
                .get(..9)
                .is_some_and(|v| v.eq_ignore_ascii_case(b"* SEARCH "))
            {
                16 << 20
            } else {
                MAX_LINE
            };
            if let Some(n) = unread[scanned..].iter().position(|&b| b == b'\n') {
                let end = self.pos + scanned + n;
                if scanned + n > cap {
                    return Err(Error::Limit("line"));
                }
                let start = self.pos;
                self.pos = end + 1;
                return self.buf[start..end]
                    .strip_suffix(b"\r")
                    .ok_or(Error::Protocol("expected CRLF"));
            }
            scanned = unread.len();
            if scanned > cap {
                return Err(Error::Limit("line"));
            }
            self.fill().await?;
        }
    }
    async fn literal(&mut self, n: usize) -> Result<Value> {
        let mut bytes = Vec::with_capacity(n.min(8192));
        while bytes.len() < n {
            if !self.buffered() {
                self.fill().await?;
            }
            let len = (self.buf.len() - self.pos).min(n - bytes.len());
            bytes.extend_from_slice(&self.buf[self.pos..self.pos + len]);
            self.pos += len;
        }
        Ok(Value::Bytes(bytes))
    }
    pub async fn row(&mut self) -> Result<Row> {
        let mut line = self.line().await?;
        let mut row = Row {
            size: line.len() + 2,
            ..Row::default()
        };
        row.tag = word(&mut line)?.into();
        if row.tag == "+" {
            return Ok(row);
        }
        let mut kind = word(&mut line)?;
        if kind.as_bytes()[0].is_ascii_digit() {
            row.num = kind
                .parse()
                .map_err(|_| Error::Protocol("invalid sequence number"))?;
            kind = word(&mut line)?;
        }
        row.kind = kind.to_ascii_uppercase();
        // Human-readable status text can contain arbitrary quotes, parentheses or braces.
        if matches!(
            row.kind.as_str(),
            "OK" | "NO" | "BAD" | "BYE" | "PREAUTH" | "SEARCH"
        ) {
            if line.starts_with(b"[")
                && let Some(n) = line.iter().position(|&b| b == b']')
            {
                let mut parser = Parser::default();
                if parser.parse(&line[1..n])?.is_some() {
                    return Err(Error::Protocol("literal in status"));
                }
                row.data = parser.finish()?;
                line = line[n + 1..].trim_ascii_start();
            }
            if row.kind == "SEARCH" && !line.is_ascii() {
                return Err(Error::Protocol("invalid SEARCH results"));
            }
            row.text = String::from_utf8_lossy(line).into_owned();
            return Ok(row);
        }
        let mut parser = Parser::default();
        while let Some(n) = parser.parse(line)? {
            if n > MAX_MESSAGE + 1 {
                return Err(Error::MessageTooLarge);
            }
            // Only a full RFC 822 message needs the 20 MiB allowance.
            if n > MAX_LINE
                && !parser
                    .items
                    .last()
                    .is_some_and(|v| v.is("BODY[]") || v.is("BODY[]<0>"))
            {
                return Err(Error::Limit("metadata literal"));
            }
            row.size += n;
            if row.size > MAX_FRAME {
                return Err(Error::Limit("response"));
            }
            parser.items.push(self.literal(n).await?);
            line = self.line().await?;
            row.size += line.len() + 2;
            if row.size > MAX_FRAME {
                return Err(Error::Limit("response"));
            }
        }
        row.size += parser.tokens * size_of::<Value>();
        row.data = parser.finish()?;
        Ok(row)
    }
}

fn word<'a>(line: &mut &'a [u8]) -> Result<&'a str> {
    let n = line.iter().position(|&b| b == b' ').unwrap_or(line.len());
    if n == 0 || n > 128 || !line[..n].iter().all(u8::is_ascii_graphic) {
        return Err(Error::Protocol("invalid tag or response type"));
    }
    let (a, b) = line.split_at(n);
    *line = b.trim_ascii_start();
    Ok(std::str::from_utf8(a).unwrap())
}

#[derive(Default)]
struct Parser {
    items: Vec<Value>,
    stack: Vec<Vec<Value>>,
    tokens: usize,
}
impl Parser {
    fn finish(self) -> Result<Vec<Value>> {
        if !self.stack.is_empty() {
            return Err(Error::Protocol("unclosed list"));
        }
        Ok(self.items)
    }
    fn parse(&mut self, mut s: &[u8]) -> Result<Option<usize>> {
        while !s.is_empty() {
            s = s.trim_ascii_start();
            if s.is_empty() {
                break;
            }
            self.tokens += 1;
            if self.tokens > MAX_TOKENS {
                return Err(Error::Limit("response tokens"));
            }
            match s[0] {
                b'(' => {
                    if self.stack.len() == MAX_DEPTH {
                        return Err(Error::Limit("nesting"));
                    }
                    self.stack.push(std::mem::take(&mut self.items));
                    s = &s[1..];
                }
                b')' => {
                    let mut outer = self.stack.pop().ok_or(Error::Protocol("unexpected )"))?;
                    outer.push(Value::List(std::mem::take(&mut self.items)));
                    self.items = outer;
                    s = &s[1..];
                }
                b'"' => {
                    let mut v = Vec::new();
                    s = &s[1..];
                    loop {
                        let (&b, rest) = s
                            .split_first()
                            .ok_or(Error::Protocol("unterminated quoted string"))?;
                        s = rest;
                        match b {
                            b'"' => break,
                            b'\\' if matches!(s.first(), Some(b'"' | b'\\')) => {
                                v.push(s[0]);
                                s = &s[1..];
                            }
                            // iCloud sometimes leaves ordinary backslashes unescaped.
                            _ => v.push(b),
                        }
                    }
                    self.items.push(Value::Bytes(v));
                }
                b'{' => {
                    let n = s[1..]
                        .strip_suffix(b"}")
                        .ok_or(Error::Protocol("invalid literal"))?;
                    let n = n.strip_suffix(b"+").unwrap_or(n);
                    if n.is_empty() || n.len() > 10 || !n.iter().all(u8::is_ascii_digit) {
                        return Err(Error::Protocol("invalid literal length"));
                    }
                    return Ok(Some(
                        std::str::from_utf8(n)
                            .unwrap()
                            .parse()
                            .map_err(|_| Error::Limit("literal"))?,
                    ));
                }
                _ => {
                    // A BODY section including HEADER.FIELDS (...) is a single FETCH key.
                    let start = if s.get(..5).is_some_and(|v| v.eq_ignore_ascii_case(b"BODY[")) {
                        s.iter()
                            .position(|&b| b == b']')
                            .ok_or(Error::Protocol("invalid BODY section"))?
                            + 1
                    } else {
                        0
                    };
                    let len = s[start..]
                        .iter()
                        .position(|b| matches!(b, b' ' | b'(' | b')'))
                        .map_or(s.len(), |i| start + i);
                    let atom = &s[..len];
                    self.items.push(if atom.eq_ignore_ascii_case(b"NIL") {
                        Value::Nil
                    } else {
                        Value::Bytes(atom.into())
                    });
                    s = &s[len..];
                }
            }
        }
        Ok(None)
    }
}
