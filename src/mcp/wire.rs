use super::*;
use crate::ui;
use mote::http::Body;

// Keep Go SDK discovery and error conventions without touching text returned by a tool.
pub(super) fn legacy(out: &mut Vec<u8>, request: &[u8]) {
    const SUCCESS: &[u8] = br#","isError":false}}"#;
    if out.ends_with(SUCCESS) {
        out.truncate(out.len() - SUCCESS.len());
        out.extend_from_slice(b"}}");
        return;
    }
    if out.len() > 65536 {
        return;
    }
    let Ok(mut envelope) = Doc::parse(std::str::from_utf8(out).unwrap_or_default()) else {
        return;
    };
    let Some(mut result) = envelope.raw("result").and_then(|r| Doc::parse(r).ok()) else {
        return;
    };
    if result.raw("resultType").is_some() {
        return;
    }
    if let Some(tools) = result.raw("tools") {
        let mut tools = Doc::array(tools).unwrap();
        for tool in &mut tools {
            tool.remove("title");
            let mut annotations = Doc::parse(tool.raw("annotations").unwrap()).unwrap();
            annotations.remove("openWorldHint");
            tool.set_raw("annotations", &annotations.json()).unwrap();
        }
        result.set_docs("tools", &tools);
        result.set("cacheScope", "public");
        number(&mut result, "ttlMs", 0);
    } else if result.raw("serverInfo").is_some() {
        result
            .set_raw(
                "capabilities",
                r#"{"logging":{},"tools":{"listChanged":true}}"#,
            )
            .unwrap();
    } else if result.raw("isError") == Some("true") {
        let Ok(mut content) = Doc::array(result.raw("content").unwrap_or("")) else {
            return;
        };
        let Some(item) = content.first_mut() else {
            return;
        };
        let Some(reason) = validation(&item.text("text"), request) else {
            return;
        };
        item.set("text", &format!("{PREFIX}{reason}"));
        result.set_docs("content", &content);
    } else {
        return;
    }
    envelope.set_raw("result", &result.json()).unwrap();
    *out = envelope.json().into_bytes();
}

const PREFIX: &str = "validating \"arguments\": validating root: ";
pub(super) fn property(key: &str, reason: &str) -> String {
    format!("{PREFIX}validating /properties/{key}: {reason}")
}
fn validation(reason: &str, request: &[u8]) -> Option<String> {
    let names = |prefix: &str| {
        reason
            .split("; ")
            .filter_map(|s| s.strip_prefix(prefix))
            .collect::<Vec<_>>()
            .join(" ")
    };
    if reason.starts_with("missing argument ") {
        return Some(format!(
            "required: missing properties: [{}]",
            names("missing argument ")
        ));
    }
    if reason.starts_with("unknown argument ") {
        return Some(format!(
            "unexpected additional properties [{}]",
            names("unknown argument ")
        ));
    }
    let (key, want) = reason
        .strip_prefix("argument \"")?
        .split_once("\" must be ")?;
    let request = Doc::parse(std::str::from_utf8(request).ok()?).ok()?;
    let params = Doc::parse(request.raw("params")?).ok()?;
    let args = Doc::parse(params.raw("arguments")?).ok()?;
    let raw = args.raw(key)?;
    let (actual, value) = match raw.as_bytes().first()? {
        b'"' => ("string", args.text(key)),
        b'[' => ("array", raw.into()),
        b'{' => ("object", raw.into()),
        b't' | b'f' => ("boolean", raw.into()),
        b'n' => ("null", "<nil>".into()),
        _ if raw.parse::<i64>().is_ok() => ("integer", raw.into()),
        _ => ("number", raw.into()),
    };
    Some(format!(
        "validating /properties/{key}: type: {value} has type {actual:?}, want {want:?}"
    ))
}

// mote owns the compressed bytes; Mail owns its no-store policy and file-only routes.
pub fn static_file(r: &Req<'_>, c: &mut Ctx) -> Reply {
    let empty = |status| Reply {
        status,
        ctype: "",
        extra: "",
        body: Body::Static(b""),
    };
    if !matches!(r.method, "GET" | "HEAD") {
        return empty(405);
    }
    if r.path.ends_with("/index.html") {
        let location = if r.query.is_empty() {
            "./".into()
        } else {
            format!("./?{}", r.query)
        };
        c.header("location", &location);
        return empty(301);
    }
    let mut reply = if r.path == "/" {
        ui::serve(r)
    } else if let Some(file) = ui::serve_file(r) {
        file
    } else {
        return Reply {
            status: 404,
            ctype: "text/plain; charset=utf-8",
            extra: "",
            body: Body::Static(b"404 page not found\n"),
        };
    };
    if r.path == "/manifest.webmanifest" {
        reply.ctype = "text/plain; charset=utf-8";
    } else if r.path.ends_with(".ttf") {
        reply.ctype = "font/ttf";
    }
    for line in reply.extra.lines() {
        if let Some(encoding) = line.strip_prefix("content-encoding: ") {
            c.header("content-encoding", encoding);
            c.header("vary", "accept-encoding");
        }
    }
    reply.extra = "accept-ranges: bytes\r\ncache-control: no-store\r\n";
    reply
}
