use super::*;

#[test]
fn raw_headers_and_plain_body() {
    let message = parse(b"From: =?utf-8?Q?Andr=C3=A9?= <sender@example.com>\r\nTo: Team: a@one, b@two;\r\nDate: Sun, 02 Oct 2016 07:06:22 -0700 (PDT)\r\nSubject: =?iso-8859-1?Q?caf=E9?=\r\nMessage-ID: <a@test>\r\nIn-Reply-To: <b@test> <c@test>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nhello plain\r\n").unwrap();
    assert_eq!(message.from, "André <sender@example.com>");
    assert_eq!(message.to, ["a@one", "b@two"]);
    assert_eq!(message.subject, "café");
    assert_eq!(message.date, Some(1475417182));
    assert_eq!(message.date_offset, -25200);
    assert_eq!(parse_date("02-Oct-2016 07:06:22 -0700"), message.date);
    assert_eq!(message.message_id, "a@test");
    assert_eq!(message.references, ["b@test", "c@test"]);
    assert_eq!(message.body_plain, "hello plain\r\n");
    assert_eq!(message.snippet, "hello plain");
}

#[test]
fn related_images_with_either_disposition() {
    for disposition in ["inline", "attachment; filename=logo.png"] {
        let raw = format!(
            "MIME-Version: 1.0\r\nContent-Type: multipart/related; boundary=related\r\n\r\n--related\r\nContent-Type: text/html\r\n\r\n<img src=\"cid:logo@mail\">\r\n--related\r\nContent-Type: image/png\r\nContent-ID: <logo@mail>\r\nContent-Disposition: {disposition}\r\nContent-Transfer-Encoding: base64\r\n\r\naW1hZ2UtYnl0ZXM=\r\n--related--\r\n"
        );
        let m = parse(raw.as_bytes()).unwrap();
        assert_eq!(m.inline_images["logo@mail"], b"image-bytes");
        assert!(m.body_html.contains("cid:logo@mail"));
        assert_eq!(m.attachments.len(), usize::from(disposition != "inline"));
    }
}

#[test]
fn raw_multipart_and_filename_encodings() {
    let m = parse(b"Content-Type: multipart/mixed; boundary=mail\r\n\r\n--mail\r\nContent-Type: multipart/alternative; boundary=alt\r\n\r\n--alt\r\nContent-Type: text/plain\r\n\r\nplain alternative\r\n--alt\r\nContent-Type: text/html\r\n\r\n<b>html alternative</b>\r\n--alt--\r\n--mail\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename*0*=utf-8''r%C3;\r\n filename*1*=%A9sum%C3%A9.bin\r\nContent-Transfer-Encoding: base64\r\n\r\nAQIDBA==\r\n--mail\r\nContent-Type: application/pdf; name=\"=?UTF-8?Q?r=C3=A9sum=C3=A9.pdf?=\"\r\n\r\nPDF\r\n--mail--\r\n").unwrap();
    assert_eq!(m.body_plain, "plain alternative");
    assert_eq!(m.body_html, "<b>html alternative</b>");
    assert_eq!(m.attachments.len(), 2);
    assert_eq!(m.attachments[0].filename, "résumé.bin");
    assert_eq!(m.attachments[0].content, [1, 2, 3, 4]);
    assert_eq!(m.attachments[1].filename, "résumé.pdf");
}

#[test]
fn bounded_mime_and_invalid_encodings() {
    assert!(matches!(
        parse(&vec![0; MAX_MESSAGE_SIZE + 1]),
        Err(Error::TooLarge)
    ));
    let header = "Content-Type: multipart/mixed; boundary=x\r\n\r\n";
    assert!(parse(header.as_bytes()).is_err());
    let many = format!("{header}{}--x--\r\n", "--x\r\n\r\na\r\n".repeat(MAX_PARTS));
    assert!(matches!(parse(many.as_bytes()), Err(Error::TooComplex)));
    let mut nested = "\r\nbody".to_owned();
    for i in 0..=MAX_DEPTH {
        nested = format!(
            "Content-Type: multipart/mixed; boundary=x{i}\r\n\r\n--x{i}\r\n{nested}\r\n--x{i}--\r\n"
        );
    }
    assert!(matches!(parse(nested.as_bytes()), Err(Error::TooComplex)));
    assert!(parse(b"Content-Transfer-Encoding: bogus\r\n\r\nx").is_err());
}

#[test]
fn go_charset_fixtures() {
    // go-message 0.18.2 with charset.Reader: label, raw body hex, decoded UTF-8 hex.
    for line in include_str!("charsets.txt").lines() {
        let mut fields = line.split_whitespace();
        let label = fields.next().unwrap();
        let data = data_encoding::HEXLOWER
            .decode(fields.next().unwrap().as_bytes())
            .unwrap();
        let mut raw = format!("Content-Type: text/plain; charset={label}\r\n\r\n").into_bytes();
        raw.extend(data);
        let got = parse(&raw)
            .map(|m| data_encoding::HEXLOWER.encode(m.body_plain.as_bytes()))
            .unwrap_or_else(|_| "error".to_owned());
        assert_eq!(got, fields.next().unwrap(), "{label}");
    }
}

#[test]
fn single_envelope_mailbox() {
    assert_eq!(
        parse_address("\"Doe, Jane\" <jane@example.com>").unwrap(),
        Address {
            name: "Doe, Jane".into(),
            address: "jane@example.com".into()
        }
    );
    for bad in [
        "a@x, b@y",
        "x@z\r\nRCPT TO:<a@b>",
        "x@z NOTIFY=SUCCESS",
        "a@b@c",
        "a..b@test",
        "<a@b> SIZE=999",
        "bad\0@x",
        "x@z>",
    ] {
        assert!(parse_address(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn sync_metadata() {
    let info=sync_headers(b"References: <root@test>\r\n <parent@test>\r\nList-Id: Notes <notes.test>\r\nList-Unsubscribe: <https://notes.test/unsubscribe>\r\nContent-Type: Multipart/Mixed; boundary=x\r\n\r\n");
    assert!(info.has_attachments);
    assert_eq!(info.references.unwrap(), ["root@test", "parent@test"]);
    assert_eq!(info.list_id, "Notes <notes.test>");
    assert!(!sync_headers(b"Content-Type: multipart/alternative\r\n\r\n").has_attachments);
}

#[test]
fn partial_mime_snippet() {
    for (header, body, want) in [
        (
            "Content-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n",
            "SGVsbG8gd29ybGQ=",
            "Hello world",
        ),
        (
            "Content-Type: text/html; charset=utf-8\r\n\r\n",
            "<style>hide-me</style><p>Hello <b>world</b></p>",
            "Hello world",
        ),
        (
            "Content-Type: multipart/alternative; boundary=boundary\r\n\r\n",
            "--boundary\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nPartial preview without a closing MIME boundary",
            "Partial preview without a closing MIME boundary",
        ),
    ] {
        assert_eq!(sync_snippet(header.as_bytes(), body.as_bytes()), want);
    }
}

#[test]
fn rich_message_and_binary_attachment_round_trip() {
    let file = Attachment {
        filename: "résumé.bin".into(),
        mime_type: "application/octet-stream".into(),
        content: vec![0, 1, 255, 13, 10, 0],
    };
    let body = "<p>Hello &amp; <b>world</b></p><script>hidden</script>";
    let subject = "Привіт 🌍".repeat(16);
    let raw = encode(
        &[("Subject", &subject), ("Bcc", "draft@example.com")],
        body,
        true,
        std::slice::from_ref(&file),
    )
    .unwrap();
    assert!(raw.split(|&v| v == b'\n').all(|line| line.len() <= 999));
    let parsed = parse(&raw).unwrap();
    assert_eq!(parsed.subject, subject);
    assert_eq!(parsed.bcc, ["draft@example.com"]);
    assert_eq!(parsed.body_plain, "Hello & world\r\n\r\n");
    assert_eq!(parsed.body_html, body);
    assert_eq!(parsed.attachments, [file]);
    assert!(parsed.date.is_some());
}

#[test]
fn attachment_and_header_bounds() {
    for (name, kind, n) in [
        ("../escape", "text/plain", 0),
        ("safe", "bad type", 0),
        ("safe", "text/plain", MAX_ATTACHMENTS + 1),
        ("safe", "application/pdf\r\nBcc: other@x", 0),
        ("a\0.txt", "text/plain", 0),
    ] {
        let file = Attachment {
            filename: name.into(),
            mime_type: kind.into(),
            content: vec![0; n],
        };
        assert!(validate_attachments(&[file]).is_err());
    }
    assert!(validate_attachments(&vec![Attachment::default(); 31]).is_err());
    for (key, value) in [
        ("Subject", "test\r\nBcc: other@mail"),
        ("To\r\nFrom", "other@mail"),
        ("References", "<victim>\n"),
    ] {
        assert!(encode(&[(key, value)], "", false, &[]).is_err());
    }
}

#[test]
fn envelope_without_multipart_body() {
    let raw=b"Content-Type: multipart/mixed; boundary=mail\r\nFrom: Mira <m@test>\r\nSubject: Hello\r\n\r\n";
    assert!(parse(raw).is_err());
    let message = parse_headers(raw).unwrap();
    assert_eq!(message.subject, "Hello");
    assert_eq!(message.from, "Mira <m@test>");
}

#[test]
fn go_aliases_and_legacy_encoded_words() {
    let cases = include_str!("go-aliases.txt").lines();
    let mut count = 0;
    for (line, case) in include_str!("aliases.txt").lines().zip(cases) {
        let (input, expected) = case.split_once(' ').unwrap();
        let data = data_encoding::HEXLOWER.decode(input.as_bytes()).unwrap();
        let expected = data_encoding::HEXLOWER.decode(expected.as_bytes()).unwrap();
        for label in line.split_ascii_whitespace().skip(1) {
            let mut raw=format!("Subject: =?{label}?B?{}?=\r\nContent-Type: text/plain; charset=\"{label}\"\r\n\r\n",BASE64.encode(&data)).into_bytes();
            raw.extend(&data);
            let m = parse(&raw).unwrap();
            assert_eq!(m.body_plain.as_bytes(), expected, "{label} body");
            assert_eq!(m.subject.as_bytes(), expected, "{label} subject");
            count += 1;
        }
    }
    assert_eq!(count, 370);
    let raw=b"From: =?ibm850?Q?Caf=82=2C_Jane?= <jane@test>\r\nSubject: =?IBM037?B?wcLD?=\r\nMessage-ID: (note) <a@test>\r\nIn-Reply-To: <root@test> (note) <b@test> invalid\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"=?ibm850?Q?Caf=82.bin?=\"\r\n\r\nabc";
    let m = parse(raw).unwrap();
    assert_eq!(m.from, "Café, Jane <jane@test>");
    assert_eq!(m.subject, "ABC");
    assert_eq!(m.message_id, "a@test");
    assert_eq!(m.references, ["root@test", "b@test"]);
    assert_eq!(m.attachments[0].filename, "Café.bin");
}

#[test]
fn partial_base64_and_malformed_full_message() {
    let header = b"Content-Transfer-Encoding: base64\r\n\r\n";
    assert_eq!(sync_snippet(header, b"SGVsbG8"), "Hel");
    assert!(parse(&[&header[..], b"SGVsbG8"].concat()).is_err());
}

#[test]
fn quoted_local_parts_comments_and_extended_fallbacks() {
    for value in [r#""a b"@test"#, r#""a@b"@example.test"#] {
        assert_eq!(parse_address(value).unwrap().address, value);
    }
    assert_eq!(
        parse_address("x@test (Display Name)").unwrap().name,
        "Display Name"
    );
    for bad in [
        "<abc@x>,",
        "a@b;",
        r#""abc> TO:<x"@test"#,
        r#""abc" def"@test"#,
    ] {
        assert!(parse_address(bad).is_err(), "{bad}");
    }
    for params in [
        "filename=default.txt; filename*=utf-8''%C3%A9.txt",
        "filename*=utf-8''%C3%A9.txt; filename=default.txt",
        "filename=default.txt; filename*0*=utf-8''%C3;filename*1*=%A9.txt",
    ] {
        let raw = format!(
            "Content-Type: application/octet-stream\r\nContent-Disposition: attachment; {params}\r\n\r\ntext"
        );
        assert_eq!(
            parse(raw.as_bytes()).unwrap().attachments[0].filename,
            "é.txt"
        );
    }
}

#[test]
fn long_unbroken_subject_stays_within_the_header_limit() {
    let value = "x".repeat(950);
    let raw = encode(&[("Subject", &value)], "ok", false, &[]).unwrap();
    assert_eq!(parse_headers(&raw).unwrap().subject, value);
}
