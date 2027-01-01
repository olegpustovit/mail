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
