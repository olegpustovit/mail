//! Use the same HTML5 tokenizer for plaintext alternatives, previews and the UGC filter.
use html5ever::tokenizer::{
    BufferQueue, StartTag, Token, TokenSink, TokenSinkResult, Tokenizer, states::RawKind,
};
use std::cell::RefCell;

struct Sink<F>(RefCell<F>);

impl<F: FnMut(Token)> TokenSink for Sink<F> {
    type Handle = ();
    fn process_token(&self, token: Token, _: u64) -> TokenSinkResult<()> {
        let mut next = TokenSinkResult::Continue;
        if let Token::TagToken(tag) = &token
            && tag.kind == StartTag
        {
            next = match tag.name.as_ref() {
                "title" | "textarea" => TokenSinkResult::RawData(RawKind::Rcdata),
                "style" | "xmp" | "iframe" | "noembed" | "noframes" | "noscript" => {
                    TokenSinkResult::RawData(RawKind::Rawtext)
                }
                "script" => TokenSinkResult::RawData(RawKind::ScriptData),
                "plaintext" => TokenSinkResult::Plaintext,
                _ => TokenSinkResult::Continue,
            };
        }
        (self.0.borrow_mut())(token);
        next
    }
}

fn tokens(source: &str, consume: impl FnMut(Token)) {
    let input = BufferQueue::default();
    input.push_back(source.into());
    let parser = Tokenizer::new(Sink(RefCell::new(consume)), Default::default());
    let _ = parser.feed(&input);
    parser.end();
}

fn hidden(name: &str) -> bool {
    matches!(
        name,
        "frame"
            | "frameset"
            | "iframe"
            | "noembed"
            | "noframes"
            | "noscript"
            | "nostyle"
            | "object"
            | "script"
            | "style"
            | "title"
    )
}

fn text(source: &str, preview: bool) -> String {
    let mut out = String::new();
    let mut skip = 0usize;
    tokens(source, |token| match token {
        Token::TagToken(tag) => {
            let name = tag.name.as_ref();
            if preview {
                out.push(' ');
            }
            if !tag.self_closing
                && (if preview {
                    matches!(name, "script" | "style")
                } else {
                    hidden(name)
                })
            {
                if tag.kind == StartTag {
                    skip += 1
                } else {
                    skip = skip.saturating_sub(1)
                }
            }
        }
        Token::CharacterTokens(s) if skip == 0 => out.push_str(&s),
        Token::NullCharacterToken if skip == 0 => out.push('\u{fffd}'),
        _ => {}
    });
    out
}

pub(super) fn plain(body: &str) -> String {
    let source = body
        .replace("</p>", "\n\n")
        .replace("<br>", "\n")
        .replace("<br/>", "\n");
    text(&source, false)
}

pub(super) fn preview(body: &str) -> String {
    text(body, true)
}

use super::remote;
use crate::publichttp;
use ego_tree::iter::Edge;
use fluent_uri::{
    IriRef,
    pct_enc::{EStr, encoder::Query},
};
use regex_lite::Regex;
use scraper::{Html, Node};
use std::{collections::HashMap, fmt::Write, sync::LazyLock};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Content {
    pub html: String,
    pub remote_images: Vec<RemoteImage>,
    pub trackers_stripped: usize,
}
#[derive(Debug, PartialEq, Eq)]
pub struct RemoteImage {
    pub id: String,
    pub url: String,
}

const MAX_HTML: usize = 20 << 20;
const MAX_NODES: usize = 500_000;

fn escape(out: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '\'' => out.push_str("&#39;"),
            '"' => out.push_str("&#34;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#13;"),
            _ => out.push(c),
        }
    }
}
fn attr(out: &mut String, k: &str, v: &str) {
    write!(out, " {k}=\"").unwrap();
    escape(out, v);
    out.push('"');
}
fn allowed(tag: &str) -> bool {
    matches!(
        tag,
        "article"
            | "aside"
            | "details"
            | "figure"
            | "section"
            | "summary"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "hgroup"
            | "blockquote"
            | "br"
            | "div"
            | "hr"
            | "p"
            | "span"
            | "wbr"
            | "a"
            | "map"
            | "area"
            | "img"
            | "abbr"
            | "acronym"
            | "cite"
            | "code"
            | "dfn"
            | "em"
            | "figcaption"
            | "mark"
            | "s"
            | "samp"
            | "strong"
            | "sub"
            | "sup"
            | "var"
            | "q"
            | "time"
            | "b"
            | "i"
            | "pre"
            | "small"
            | "strike"
            | "tt"
            | "u"
            | "bdi"
            | "bdo"
            | "rp"
            | "rt"
            | "ruby"
            | "del"
            | "ins"
            | "ol"
            | "ul"
            | "li"
            | "dl"
            | "dt"
            | "dd"
            | "table"
            | "caption"
            | "col"
            | "colgroup"
            | "thead"
            | "tr"
            | "td"
            | "th"
            | "tbody"
            | "tfoot"
            | "meter"
            | "progress"
    )
}
fn void(tag: &str) -> bool {
    matches!(tag, "br" | "hr" | "wbr" | "img" | "area" | "col")
}
fn word(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-')
}
fn paragraph(value: &str) -> bool {
    value
        .chars()
        .all(|c| word(c) || c.is_ascii_whitespace() || "',[]!./\\()".contains(c))
}
fn integer(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn allowed_attr(tag: &str, key: &str, v: &str) -> bool {
    static NUMBER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[-+]?[0-9]*\.?[0-9]+([eE][-+]?[0-9]+)?$").unwrap());
    static ISO: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[0-9]{4}(-[0-9]{2}(-[0-9]{2}([ T][0-9]{2}(:[0-9]{2}){1,2}(.[0-9]{1,6})?Z?([+\-][0-9]{2}:[0-9]{2})?)?)?)?$").unwrap()
    });
    let one_of = |options: &str| options.split(' ').any(|opt| opt.eq_ignore_ascii_case(v));
    match (tag, key) {
        (_, "dir") => one_of("rtl ltr"),
        (_, "lang") => v
            .as_bytes()
            .windows(2)
            .any(|p| p.iter().all(u8::is_ascii_alphabetic)),
        (_, "id") => v
            .bytes()
            .any(|b| b.is_ascii_alphanumeric() || b":-_.".contains(&b)),
        (_, "title")
        | ("area" | "img", "alt")
        | ("table", "summary")
        | ("td" | "th", "abbr")
        | ("del" | "ins", "cite") => paragraph(v),
        ("details", "open") => v.is_empty() || v.eq_ignore_ascii_case("open"),
        ("a" | "area", "href") | ("img", "src") | ("blockquote" | "q", "cite") => true,
        ("map", "name") => !v.is_empty() && v.chars().all(word),
        ("img", "usemap") => v
            .strip_prefix('#')
            .is_some_and(|s| !s.is_empty() && s.chars().all(word)),
        ("area", "coords") => v.contains(',') && v.split(',').all(integer),
        ("area", "shape") => one_of("default circle rect poly"),
        ("area", "rel") | ("td" | "th", "headers") => {
            !v.is_empty() && v.chars().all(|c| word(c) || c.is_ascii_whitespace())
        }
        ("time" | "del" | "ins", "datetime") => ISO.is_match(v),
        ("ol" | "ul" | "li", "type") => one_of("circle disc square a i 1"),
        ("li", "value") | ("colgroup" | "col", "span") | ("td" | "th", "colspan" | "rowspan") => {
            integer(v)
        }
        ("img" | "table" | "col" | "colgroup" | "td" | "th", "height" | "width") => {
            integer(v.strip_suffix('%').unwrap_or(v))
        }
        ("img", "align") => {
            one_of("left right top texttop middle absmiddle baseline bottom absbottom")
        }
        ("col" | "colgroup" | "thead" | "tr" | "td" | "th" | "tbody" | "tfoot", "align") => {
            one_of("center justify left right char")
        }
        ("col" | "colgroup" | "thead" | "tr" | "td" | "th" | "tbody" | "tfoot", "valign") => {
            one_of("baseline bottom middle top")
        }
        ("td" | "th", "scope") => {
            let v = v.to_ascii_lowercase();
            v.contains("row") || v.contains("col")
        }
        ("td" | "th", "nowrap") => true,
        ("meter", "min" | "low" | "high" | "optimum") | ("meter" | "progress", "value" | "max") => {
            NUMBER.is_match(v)
        }
        _ => false,
    }
}

fn safe_url(raw: &str) -> Option<(String, bool)> {
    let value = raw.trim();
    if value.is_empty() || value.len() > 8192 || value.bytes().any(|b| b <= 32 || b == 127) {
        return None;
    }
    let iri = IriRef::parse(value).ok()?;
    let external = iri.authority().is_some_and(|a| !a.as_str().is_empty());
    let mut url = iri.to_uri_ref().into_string();
    if let Some(s) = iri.scheme() {
        let scheme = s.as_str().to_ascii_lowercase();
        if !matches!(scheme.as_str(), "mailto" | "http" | "https" | "cid") {
            return None;
        }
        url[..scheme.len()].make_ascii_lowercase();
    }
    Some((url, external))
}

fn filtered_attrs(
    tag: &str,
    attrs: Vec<html5ever::Attribute>,
) -> Vec<(html5ever::LocalName, String)> {
    let mut clean = Vec::new();
    let mut link = None;
    for a in attrs {
        let k = a.name.local.as_ref();
        if !allowed_attr(tag, k, &a.value) {
            continue;
        }
        let value = if matches!(k, "href" | "src" | "cite") {
            let Some((url, external)) = safe_url(&a.value) else {
                continue;
            };
            if k == "href" {
                link = Some(external);
            }
            url
        } else {
            a.value.to_string()
        };
        clean.push((a.name.local, value));
    }
    if let Some(external) = link {
        let target = tag == "a" && external;
        let mut rel = "nofollow noreferrer".to_owned();
        if target {
            rel.push_str(" noopener");
        }
        if let Some((_, v)) = clean.iter_mut().find(|(k, _)| k.as_str() == "rel") {
            for token in rel.split_whitespace() {
                if !v.contains(token) {
                    v.push(' ');
                    v.push_str(token);
                }
            }
        } else {
            clean.push(("rel".into(), rel));
        }
        if target {
            clean.push(("target".into(), "_blank".into()));
        }
    }
    clean
}

// Match bluemonday's token policy before HTML5 tree construction. No raw element,
// foreign namespace or original markup is ever passed to the second parser.
fn sanitize(source: &str) -> Option<String> {
    if source.len() > MAX_HTML
        || source
            .bytes()
            .filter(|b| *b == b'<')
            .take(MAX_NODES + 1)
            .count()
            > MAX_NODES
    {
        return None;
    }
    let mut skip = 0usize;
    let mut omitted = Vec::new();
    let mut out = String::new();
    let mut opens = Vec::new();
    let mut failed = false;
    tokens(source, |token| {
        if failed {
            return;
        }
        match token {
            Token::TagToken(tag) => {
                let name = tag.name.as_ref();
                let start = tag.kind == StartTag;
                if hidden(name) && !tag.self_closing {
                    if start {
                        skip += 1;
                    } else {
                        skip = skip.saturating_sub(1);
                    }
                }
                if skip != 0 || !allowed(name) {
                    return;
                }
                if !start {
                    if omitted.last() == Some(&tag.name) {
                        omitted.pop();
                        return;
                    }
                    if let Some(index) = opens.iter().rposition(|t| t == &tag.name) {
                        opens.truncate(index);
                    }
                    write!(out, "</{name}>").unwrap();
                    return;
                }
                let mut attrs = filtered_attrs(name, tag.attrs);
                if attrs.is_empty()
                    && matches!(
                        name,
                        "a" | "map" | "area" | "img" | "bdo" | "meter" | "progress"
                    )
                {
                    if !tag.self_closing {
                        omitted.push(tag.name);
                    }
                    return;
                }
                if !void(name) {
                    opens.push(tag.name.clone());
                    if opens.len() > 512 {
                        failed = true;
                        return;
                    }
                }
                if matches!(
                    name,
                    "a" | "b"
                        | "code"
                        | "em"
                        | "i"
                        | "s"
                        | "small"
                        | "strike"
                        | "strong"
                        | "tt"
                        | "u"
                ) {
                    attrs.sort_unstable_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
                }
                write!(out, "<{name}").unwrap();
                for (k, v) in attrs {
                    attr(&mut out, &k, &v);
                }
                out.push('>');
            }
            Token::CharacterTokens(s) if skip == 0 => escape(&mut out, &s),
            Token::NullCharacterToken if skip == 0 => out.push('\u{fffd}'),
            _ => {}
        }
        if out.len() > MAX_HTML {
            failed = true;
        }
    });
    (!failed).then_some(out)
}

fn query_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.replace('+', "%20");
    Some(EStr::<Query>::new(&s)?.decode().to_bytes().into_owned())
}
fn query_append(out: &mut String, bytes: &[u8]) {
    for &b in bytes {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else if b == b' ' {
            out.push('+');
        } else {
            write!(out, "%{b:02X}").unwrap();
        }
    }
}
fn strip_parameters(raw: &str) -> String {
    let (main, fragment) = raw
        .split_once('#')
        .map_or((raw, ""), |(s, _)| (s, &raw[s.len()..]));
    let Some((path, query)) = main.split_once('?') else {
        return raw.to_owned();
    };
    let mut keep = Vec::new();
    let mut changed = false;
    for param in query
        .split('&')
        .filter(|s| !s.is_empty() && !s.contains(';'))
    {
        let (key, value) = param.split_once('=').unwrap_or((param, ""));
        let (Some(key), Some(value)) = (query_decode(key), query_decode(value)) else {
            continue;
        };
        let lower = key.to_ascii_lowercase();
        if lower.starts_with(b"utm_")
            || matches!(&lower[..], b"fbclid" | b"gclid" | b"mc_eid" | b"mkt_tok")
        {
            changed = true;
        } else {
            keep.push((key, value));
        }
    }
    if !changed {
        return raw.to_owned();
    }
    keep.sort_by(|a, b| a.0.cmp(&b.0));
    let mut result = path.to_owned();
    for (i, (key, value)) in keep.iter().enumerate() {
        result.push(if i == 0 { '?' } else { '&' });
        query_append(&mut result, key);
        result.push('=');
        query_append(&mut result, value);
    }
    result.push_str(fragment);
    result
}

/// The only reader-HTML entry point. Returns inert placeholders, never live remote URLs in src.
pub fn message_content(source: &str, strip: bool, inline: &HashMap<String, Vec<u8>>) -> Content {
    let Some(clean) = sanitize(source) else {
        return Content::default();
    };
    let doc = Html::parse_document(&clean);
    let Some(body) = doc
        .root_element()
        .child_elements()
        .find(|el| el.value().name() == "body")
    else {
        return Content::default();
    };
    let mut content = Content::default();
    let mut room = MAX_HTML;
    let out = &mut content.html;
    for edge in body.traverse() {
        if out.len() > 2 * MAX_HTML {
            return Content::default();
        }
        let (node, start) = match edge {
            Edge::Open(n) => (n, true),
            Edge::Close(n) => (n, false),
        };
        match node.value() {
            Node::Text(s) if start => escape(out, s),
            Node::Element(el) if allowed(el.name()) => {
                let name = el.name();
                if !start {
                    if !void(name) {
                        write!(out, "</{name}>").unwrap();
                    }
                    continue;
                }
                if name == "img"
                    && strip
                    && ["width", "height"]
                        .iter()
                        .any(|k| matches!(el.attr(k), Some("0" | "1" | "2")))
                {
                    content.trackers_stripped += 1;
                    continue;
                }
                write!(out, "<{name}").unwrap();
                for (k, v) in el.attrs() {
                    if k == "src" {
                        continue;
                    }
                    if name == "a" && k == "href" && strip {
                        attr(out, k, &strip_parameters(v));
                    } else {
                        attr(out, k, v);
                    }
                }
                if name == "img"
                    && let Some(src) = el.attr("src")
                {
                    if let Some(local) = remote::cid(src, inline, &mut room) {
                        attr(out, "src", &local);
                    } else if publichttp::endpoint(src, false).is_ok() {
                        let url = if strip {
                            strip_parameters(src)
                        } else {
                            src.to_owned()
                        };
                        let id = content.remote_images.len().to_string();
                        attr(out, "data-remote-id", &id);
                        content.remote_images.push(RemoteImage { id, url });
                    }
                }
                out.push_str(if void(name) { "/>" } else { ">" });
                if name == "pre"
                    && node
                        .first_child()
                        .and_then(|n| n.value().as_text())
                        .is_some_and(|s| s.starts_with('\n'))
                {
                    out.push('\n');
                }
            }
            _ => {}
        }
    }
    content
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_differential() {
        // Go 1.26: StrictPolicy plaintext, UGCPolicy + mailhttp.messageContent(strip=true).
        for (i, line) in include_str!("go-html.tsv").lines().enumerate() {
            let mut fields = line.split('\t');
            let source = fields.next().unwrap();
            assert_eq!(
                plain(source).replace('\n', "\\n"),
                fields.next().unwrap(),
                "plaintext case {}",
                i + 1
            );
            let content = message_content(source, true, &HashMap::new());
            assert_eq!(content.html, fields.next().unwrap(), "HTML case {}", i + 1);
            assert_eq!(
                content.trackers_stripped.to_string(),
                fields.next().unwrap(),
                "pixel case {}",
                i + 1
            );
            assert_eq!(
                content
                    .remote_images
                    .iter()
                    .map(|im| im.url.as_str())
                    .collect::<Vec<_>>(),
                fields.collect::<Vec<_>>(),
                "image case {}",
                i + 1
            );
        }
    }

    #[test]
    fn embedded_cids_are_local_rasters_only() {
        let data=super::super::BASE64.decode(b"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aDXkAAAAASUVORK5CYII=").unwrap();
        let inline = HashMap::from([
            ("logo@mail".into(), data),
            ("active".into(), b"<svg onload='bad()'/>".to_vec()),
        ]);
        let result = message_content(
            r#"<img src="cid:logo%40mail" onerror="bad()"><img src="cid:active"><img src="cid:absent">"#,
            false,
            &inline,
        );
        assert!(result.remote_images.is_empty());
        assert!(result.html.contains("data:image/png;base64,"));
        for bad in ["onerror", "svg", "cid:"] {
            assert!(!result.html.contains(bad));
        }
    }

    #[test]
    fn tracking_preferences_and_private_images() {
        let source = r#"<p>Hello</p><img src="https://images.example/banner.png?utm_source=mail&amp;token=keep"><img src="https://tracker.example/pixel" width="1" height="1"><a href="https://example.com/path?utm_campaign=mail&amp;fbclid=id&amp;q=keep">Visit</a><img srcset="https://other.example/a 2x" src="https://other.example/a"><img src="https://127.0.0.1/secret">"#;
        let result = message_content(source, true, &HashMap::new());
        assert_eq!(result.trackers_stripped, 1);
        assert_eq!(result.remote_images.len(), 2);
        assert_eq!(
            result.remote_images[0].url,
            "https://images.example/banner.png?token=keep"
        );
        for bad in ["src=\"https:", "srcset", "fbclid", "utm_"] {
            assert!(!result.html.contains(bad));
        }
        assert!(
            result
                .html
                .contains("href=\"https://example.com/path?q=keep\"")
        );
        let unstripped = message_content(source, false, &HashMap::new());
        assert_eq!(unstripped.trackers_stripped, 0);
        assert_eq!(unstripped.remote_images.len(), 3);
        assert!(unstripped.remote_images[0].url.contains("utm_source"));
    }
}
