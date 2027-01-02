use super::*;
use mote::rt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use store::{Delivery, sql};

const ZERO: &str = "0001-01-01T00:00:00Z";
const EPOCH: i64 = 946_684_800_000_000;
pub(super) fn now() -> Timestamp {
    Timestamp(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros() as i64
            - EPOCH,
    )
}
pub(super) fn stamp(ts: Timestamp) -> String {
    let mut out = vec![];
    mote::json::rfc3339(&mut out, ts.unix_micros());
    let mut s = String::from_utf8(out).unwrap();
    if s.contains('.') {
        s.pop();
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
        s.push('Z');
    }
    s
}
fn leap(y: i64) -> bool {
    y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)
}
pub(super) fn next_year(ts: Timestamp) -> Timestamp {
    let s = stamp(ts);
    let year = s[..4].parse::<i64>().unwrap();
    let extra = if &s[5..10] <= "02-29" {
        leap(year)
    } else {
        leap(year + 1)
    };
    Timestamp(ts.0 + (365 + i64::from(extra)) * 86_400_000_000)
}
impl Service {
    /// Accept Go RFC3339 timestamps; PostgreSQL stores whole microseconds.
    pub fn parse_timestamp(text: &str) -> Result<Timestamp> {
        let invalid = || Error::Invalid("invalid timestamp");
        // Matches a shape where 0 stands for any digit, and returns its numbers.
        fn take<const N: usize>(text: &mut &[u8], shape: &[u8]) -> Option<[i64; N]> {
            let (head, rest) = text.split_at_checked(shape.len())?;
            let (mut out, mut i) = ([0; N], 0);
            for (&b, &s) in head.iter().zip(shape) {
                if s == b'0' && b.is_ascii_digit() {
                    out[i] = out[i] * 10 + i64::from(b - b'0');
                } else if s == b && b != b'0' {
                    i += 1;
                } else {
                    return None;
                }
            }
            *text = rest;
            Some(out)
        }
        let mut rest = text.as_bytes();
        let [y, m, d, h, min, s] = take(&mut rest, b"0000-00-00T00:00:00").ok_or_else(invalid)?;
        let mut fraction = 0;
        if let [b'.' | b',', digits @ ..] = rest {
            let n = digits.iter().take_while(|b| b.is_ascii_digit()).count();
            if n == 0 {
                return Err(invalid());
            }
            for i in 0..6 {
                let digit = digits[..n].get(i).map_or(0, |b| i64::from(b - b'0'));
                fraction = fraction * 10 + digit;
            }
            rest = &digits[n..];
        }
        let (sign, [zone_h, zone_m]) = match rest {
            b"Z" => (1, [0, 0]),
            [sign @ (b'+' | b'-'), zone @ ..] if zone.len() == 5 => (
                if *sign == b'-' { -1 } else { 1 },
                take(&mut { zone }, b"00:00").ok_or_else(invalid)?,
            ),
            _ => return Err(invalid()),
        };
        let lengths = [
            31,
            28 + i64::from(leap(y)),
            31,
            30,
            31,
            30,
            31,
            31,
            30,
            31,
            30,
            31,
        ];
        if !(1..=12).contains(&m)
            || d == 0
            || d > lengths[m as usize - 1]
            || h > 23
            || min > 59
            || s > 59
            || zone_h > 23
            || zone_m > 59
        {
            return Err(invalid());
        }
        let prev = y - 1;
        let days = 365 * prev + prev.div_euclid(4) - prev.div_euclid(100)
            + prev.div_euclid(400)
            + lengths[..m as usize - 1].iter().sum::<i64>()
            + d
            - 1
            - 730119;
        let offset = sign * (zone_h * 60 + zone_m);
        Ok(Timestamp(
            (((days * 24 + h) * 60 + min - offset) * 60 + s) * 1_000_000 + fraction,
        ))
    }
}

pub(super) fn open(key: &[u8; 32], mut bytes: Vec<u8>) -> store::Result<Doc> {
    let invalid = store::Error::Invalid("invalid encrypted mail");
    let raw = auth::open(key, b"", &mut bytes).ok_or(invalid)?;
    Doc::parse(
        std::str::from_utf8(raw).map_err(|_| store::Error::Invalid("invalid encrypted mail"))?,
    )
}
fn files(d: &Doc) -> Result<Vec<mime::Attachment>> {
    let mut files = vec![];
    if let Some(raw) = d.raw("attachments")
        && raw != "null"
    {
        for f in Doc::array(raw)? {
            let bytes = mime::BASE64
                .decode(f.text("content").replace(['\r', '\n'], "").as_bytes())
                .map_err(|_| Error::Invalid("invalid attachment"))?;
            files.push(mime::Attachment {
                filename: f.text("filename"),
                mime_type: f.text("mimeType"),
                content: bytes,
            });
        }
        mime::validate_attachments(&files)?;
    }
    Ok(files)
}
fn number(d: &Doc, k: &str) -> Result<u32> {
    d.raw(k)
        .unwrap_or("0")
        .parse()
        .map_err(|_| Error::Invalid("invalid source mailbox identity"))
}
fn validate(mut d: Doc) -> Result<(Doc, Option<Timestamp>)> {
    let mut valid = true;
    mote::json::object(d.json().as_bytes(), |name, _| {
        valid &= matches!(
            name,
            "to" | "cc"
                | "bcc"
                | "subject"
                | "body"
                | "replyFolder"
                | "replyId"
                | "replyAll"
                | "sendAt"
                | "transactionId"
                | "draftId"
                | "draftFolder"
                | "draftValidity"
                | "replyValidity"
                | "from"
                | "html"
                | "automated"
                | "attachments"
        );
        valid
    });
    if !valid {
        return Err(Error::Invalid("unknown message field"));
    }
    for key in [
        "subject",
        "body",
        "replyFolder",
        "replyId",
        "transactionId",
        "draftId",
        "draftFolder",
        "from",
    ] {
        match d.raw(key) {
            None | Some("null") => d.set(key, ""),
            Some(s) if s.starts_with('"') => (),
            _ => return Err(Error::Invalid("invalid message field")),
        }
    }
    for key in ["replyAll", "html", "automated"] {
        match d.raw(key) {
            None | Some("null" | "false") => {
                if key == "automated" {
                    d.remove(key)
                } else {
                    d.set_raw(key, "false")?
                }
            }
            Some("true") => (),
            _ => return Err(Error::Invalid("invalid message field")),
        }
    }
    for key in ["to", "cc", "bcc", "attachments"] {
        if d.raw(key).is_none() {
            d.set_raw(key, "null")?;
        }
    }
    files(&d)?;
    for (folder, id, validity) in [
        ("replyFolder", "replyId", "replyValidity"),
        ("draftFolder", "draftId", "draftValidity"),
    ] {
        if matches!(d.raw(validity), None | Some("null")) {
            d.set_raw(validity, "0")?;
        }
        let validity = number(&d, validity)?;
        let uid = d.text(id);
        if !uid.is_empty()
            && (imap::parse_uid(&uid).is_err()
                || validity == 0
                || !super::moves::valid_folder(&d.text(folder)))
        {
            return Err(Error::Invalid("invalid source mailbox identity"));
        }
    }
    let mut addresses = d.strings("to")?;
    addresses.extend(d.strings("cc")?);
    addresses.extend(d.strings("bcc")?);
    if addresses.is_empty() && d.text("replyId").is_empty() {
        return Err(Error::Invalid("at least one recipient is required"));
    }
    let subject = d.text("subject");
    if addresses.len() > 100
        || subject.len() > 1000
        || subject.contains(['\n', '\r'])
        || d.text("body").len() > 1 << 20
    {
        return Err(Error::Invalid("invalid message size or subject"));
    }
    for addr in addresses {
        mime::parse_address(&addr).map_err(|_| Error::Invalid("invalid recipient"))?;
    }
    let send_at = match d.raw("sendAt") {
        None | Some("null") => None,
        _ => {
            let t = Service::parse_timestamp(&d.text("sendAt"))?;
            if t > next_year(now()) {
                return Err(Error::Invalid("schedule must be within one year"));
            }
            (t != Service::parse_timestamp(ZERO)?).then_some(t)
        }
    };
    if d.text("transactionId").len() > 100 {
        return Err(Error::Invalid("invalid transaction ID"));
    }
    Ok((d, send_at))
}
fn receipt(r: &sql::Outbox<'_>) -> Doc {
    let mut d = Doc::default();
    d.set("id", r.id);
    d.set("sendAt", &stamp(r.send_at));
    d.set("created", &stamp(r.created));
    d.set("status", r.status);
    if !r.error.is_empty() {
        d.set("error", r.error)
    }
    if !r.actor.is_empty() {
        d.set("actor", r.actor)
    }
    d
}
pub(super) async fn source_message(
    mail: &mut imap::Client<impl mote::client::Wire>,
    folder: &str,
    id: &str,
    validity: u32,
) -> Result<mime::Message> {
    if validity == 0 || mail.uid_validity(folder).await? != validity {
        return Err(Error::Invalid("mailbox generation changed"));
    }
    Ok(mail.message(folder, id, validity).await?.1)
}
fn outgoing(d: &Doc, from: String) -> Result<smtp::Outgoing> {
    let mut mail = smtp::Outgoing {
        from,
        to: d.strings("to")?,
        cc: d.strings("cc")?,
        bcc: d.strings("bcc")?,
        subject: d.text("subject"),
        body: d.text("body"),
        html: d.raw("html") == Some("true"),
        attachments: files(d)?,
        ..Default::default()
    };
    if d.raw("automated") == Some("true") {
        mail.headers
            .push(("Auto-Submitted".into(), "auto-generated".into()))
    }
    Ok(mail)
}
impl Service {
    pub async fn schedule(
        &self,
        owner: &str,
        account: &str,
        message: Doc,
        actor: &str,
    ) -> Result<Doc> {
        let (mut d, send_at) = rt::blocking(move || validate(message)).await??;
        let tx = d.text("transactionId");
        let id = if tx.is_empty() {
            auth::random()
        } else {
            store::outbox_key(owner, &tx)
        };
        let mut writer = store::write(owner).await;
        if self.account(owner).await? != account {
            return Err(Error::AccountChanged);
        }
        let mut saved = None;
        if writer
            .receipt(&mut *pg::get().await?, account, &id, |r| {
                saved = Some(receipt(&r))
            })
            .await?
        {
            return saved.ok_or(store::Error::Missing.into());
        }
        self.sender_identity(owner, &d.text("from")).await?;
        let send_at = if let Some(ts) = send_at {
            ts
        } else {
            let undo = self
                .preferences(owner)
                .await?
                .raw("undoSeconds")
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or_default();
            let ts = Timestamp(now().0 + undo * 1_000_000);
            d.set("sendAt", &stamp(ts));
            ts
        };
        if send_at < now() {
            return Err(Error::Invalid("send time must be in the future"));
        }
        {
            let mut db = pg::get().await?;
            store::check_rename(&mut db, owner, account).await?;
            store::remap_sources(&mut db, owner, account, &mut d).await?;
        }
        let key = *self.key();
        let encrypted = rt::blocking(move || {
            let raw = d.json();
            if raw.len() > 15 << 20 {
                return Err(Error::Invalid("encoded message exceeds storage limit"));
            }
            Ok(auth::seal(&key, b"", raw.as_bytes()))
        })
        .await??;
        writer
            .queue(
                &mut *pg::get().await?,
                account,
                store::Send {
                    id: &id,
                    actor,
                    send_at,
                    encrypted: &encrypted,
                },
                |r| saved = Some(receipt(&r)),
            )
            .await?;
        saved.ok_or(store::Error::Missing.into())
    }
    pub async fn outbox(&self, owner: &str) -> Result<Vec<Doc>> {
        let account = self.account(owner).await?;
        let mut rows = vec![];
        sql::outbox(&mut *pg::get().await?, owner, &account, |r| {
            rows.push((receipt(&r), r.payload.unwrap_or_default().to_owned()))
        })
        .await?;
        let key = *self.key();
        rt::blocking(move || {
            rows.into_iter()
                .map(|(mut receipt, cipher)| {
                    receipt.set_raw("message", &open(&key, cipher)?.json())?;
                    Ok(receipt)
                })
                .collect()
        })
        .await?
    }
    async fn stored_message(&self, owner: &str, account: &str, id: &str) -> Result<Doc> {
        let mut bytes = None;
        sql::outbox_message(&mut *pg::get().await?, id, owner, account, |r| {
            bytes = r.payload.map(<[u8]>::to_vec)
        })
        .await?;
        let bytes = bytes.ok_or(store::Error::Missing)?;
        let key = *self.key();
        Ok(rt::blocking(move || open(&key, bytes)).await??)
    }
    pub async fn outbox_message(&self, owner: &str, id: &str) -> Result<Doc> {
        self.stored_message(owner, &self.account(owner).await?, id)
            .await
    }
    pub async fn cancel_send(&self, owner: &str, id: &str) -> Result<()> {
        let account = self.account(owner).await?;
        if sql::cancel_send(&mut *pg::get().await?, id, owner, &account, |_| {}).await? == 0 {
            return Err(Error::Invalid(
                "send already started or is no longer pending",
            ));
        }
        Ok(())
    }
    pub async fn restore_uncertain(&self, owner: &str, id: &str) -> Result<Doc> {
        let account = self.account(owner).await?;
        let key = *self.key();
        let mut d = store::write(owner)
            .await
            .restore(&mut *pg::get().await?, &account, id, move |bytes| {
                open(&key, bytes)
            })
            .await?;
        d.set("transactionId", "");
        d.set("sendAt", ZERO);
        Ok(d)
    }
    pub(super) async fn clean_outbox(&self) -> Result<()> {
        sql::sweep_outbox(&mut *pg::get().await?).await?;
        Ok(())
    }
    pub(super) async fn deliver_next(&self) -> Result<()> {
        let mut due = None;
        sql::due_send(&mut *pg::get().await?, |r| {
            due = Some((r.id.to_owned(), r.owner.to_owned(), r.account.to_owned()))
        })
        .await?;
        let Some((id, owner, account)) = due else {
            return Ok(());
        };
        let mut claimed = None;
        let result = self
            .owner_work(&owner, async {
                if sql::claim_send(&mut *pg::get().await?, &id, |r| {
                    claimed = Some(r.actor.to_owned())
                })
                .await?
                    == 0
                {
                    return Ok(());
                }
                self.deliver(
                    &id,
                    &owner,
                    &account,
                    claimed.as_deref().unwrap_or_default(),
                )
                .await
            })
            .await;
        if claimed.is_none() {
            if matches!(result, Err(Error::AccessPaused)) {
                sql::pause_outbox(&mut *pg::get().await?, &id, &owner).await?;
                return Ok(());
            }
            return result;
        }
        let status = match &result {
            Ok(()) => Delivery::Sent,
            Err(Error::Store(store::Error::RenamePending)) => Delivery::RenamePending,
            Err(Error::Smtp(smtp::Error::SentCopy(_))) => Delivery::SentCopyFailed,
            Err(_) => Delivery::Uncertain,
        };
        rt::timeout(Duration::from_secs(10), async {
            store::finish_send(&mut *pg::get().await?, &id, &owner, status).await
        })
        .await??;
        if matches!(result, Err(Error::Store(store::Error::RenamePending))) {
            Ok(())
        } else {
            result
        }
    }
    async fn deliver(&self, id: &str, owner: &str, account: &str, actor: &str) -> Result<()> {
        let mut conn = self.acquire_bulk(owner).await?;
        if conn.address != account {
            return Err(Error::Invalid(
                "the linked iCloud account changed before delivery",
            ));
        }
        store::check_rename(&mut *pg::get().await?, owner, account)
            .await
            .map_err(|_| store::Error::RenamePending)?;
        // A rename can rewrite the encrypted sources while we wait for this slot.
        let d = self.stored_message(owner, account, id).await?;
        let from = self.sender_identity(owner, &d.text("from")).await?;
        conn.sender
            .set_aliases(vec![mime::parse_address(&from)?.address]);
        let (d, mut mail) = rt::blocking(move || outgoing(&d, from).map(|m| (d, m))).await??;
        let reply = d.text("replyId");
        if !reply.is_empty() {
            let folder = d.text("replyFolder");
            let original = source_message(
                &mut conn.mail,
                &folder,
                &reply,
                number(&d, "replyValidity")?,
            )
            .await?;
            mail.thread(&original);
        }
        let mut result = conn.send(mail).await;
        if !matches!(result, Ok(()) | Err(Error::Smtp(smtp::Error::SentCopy(_)))) {
            return result;
        }
        let draft = d.text("draftId");
        if !draft.is_empty() {
            let folder = d.text("draftFolder");
            let cleanup: Result<()> = async {
                let validity = number(&d, "draftValidity")?;
                match conn
                    .mail
                    .delete_email(&folder, &draft, validity, true)
                    .await
                {
                    Err(imap::Error::LocationChanged) => {
                        return Err(Error::Invalid("draft mailbox changed; saved copy retained"));
                    }
                    r => r?,
                }
                Ok(())
            }
            .await;
            if let Err(e) = cleanup {
                result = Err(smtp::Error::SentCopy(format!("remove sent draft: {e}")).into());
            }
        }
        drop(conn);
        let actor = if actor.is_empty() { "web" } else { actor };
        if !matches!(
            rt::timeout(
                Duration::from_secs(30),
                self.refresh(owner, actor, &d.text("transactionId"), &[])
            )
            .await,
            Ok(Ok(()))
        ) {
            return Err(smtp::Error::SentCopy("refresh sent mirror".into()).into());
        }
        result
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    pub(in crate::sync) async fn service(schema: &pg::test::Schema) -> Service {
        pg::configure(schema.url().to_owned().leak(), 3);
        let mut db = schema.connect().await.unwrap();
        pg::migrate(&mut db, crate::db::MIGRATIONS).await.unwrap();
        let key = [5; 32];
        let auth =
            auth::Service::new("https://mail.example.test", &mime::BASE64.encode(&key)).unwrap();
        crate::db::auth::save_primary(
            &mut db,
            "o",
            "me@example.test",
            &auth::seal(&key, b"o", b"fixture"),
            "gen",
        )
        .await
        .unwrap();
        Service::init(Rc::new(auth), key)
    }
    #[test]
    fn lost_smtp_checkpoint_never_requeues_and_restore_is_explicit() {
        pg::test::run(async |schema| {
            let s = service(schema).await;
            let mut db = schema.connect().await?;
            let send = Doc::parse(
                r#"{"to":["test@example.test"],"body":"private text","transactionId":"tx"}"#,
            )
            .unwrap();
            let start = now();
            let receipt = s
                .schedule("o", "me@example.test", send.clone(), "web")
                .await
                .unwrap();
            let id = receipt.text("id");
            assert_eq!(id, store::outbox_key("o", "tx"));
            assert!(
                Service::parse_timestamp(&receipt.text("sendAt")).unwrap().0
                    >= start.0 + 10_000_000
            );
            assert_eq!(sql::due_send(&mut db, |_| panic!()).await?, 0);
            db.batch("UPDATE mail_outbox SET send_at='epoch'").await?;
            assert_eq!(
                sql::claim_send(&mut db, &id, |r| {
                    assert_eq!(r.status, "sending");
                    assert!(!r.payload.unwrap().windows(7).any(|s| s == b"private"));
                })
                .await?,
                1
            );
            assert!(s.cancel_send("o", &id).await.is_err());
            let stored = s.outbox_message("o", &id).await.unwrap();
            smtp::tests::accept(outgoing(&stored, "me@example.test".into()).unwrap()).await;
            // DATA was accepted; no final status made it to PostgreSQL.
            store::start(schema.url()).await.unwrap();
            assert_eq!(
                s.schedule("o", "me@example.test", send, "web")
                    .await
                    .unwrap()
                    .text("status"),
                "uncertain"
            );
            assert_eq!(sql::due_send(&mut db, |_| panic!()).await?, 0);
            for _ in 0..2 {
                let m = s.restore_uncertain("o", &id).await.unwrap();
                assert_eq!(m.text("transactionId"), "");
                assert_eq!(m.text("sendAt"), ZERO);
                assert_eq!(m.text("body"), "private text");
            }
            assert!(s.outbox("o").await.unwrap().is_empty());
            assert_eq!(sql::claim_send(&mut db, &id, |_| panic!()).await?, 0);
            Ok(())
        });
    }
    #[test]
    fn go_encrypted_send_and_validation() -> Result<()> {
        let raw=data_encoding::BASE64URL_NOPAD.decode(b"BAQEBAQEBAQEBAQE9C492-T29NPSRpuHiTAbBpCL0uBIKxBPgj883Wgyqv-D6u4dOK_L6CqiOSAbvPecu1uQT43cu8YQGTdG0w").unwrap();
        let (d, ts) = validate(open(&[5; 32], raw.clone())?)?;
        assert_eq!(d.text("body"), "Go mail");
        assert_eq!(d.raw("bcc"), Some("null"));
        assert_eq!(ts, None);
        assert!(open(&[4; 32], raw).is_err());
        for raw in [
            "{}",
            r#"{"to":["bad"]}"#,
            r#"{"to":["a@example.com"],"subject":"hi\r\nBcc: other@example.com"}"#,
            r#"{"replyId":"42","replyFolder":"INBOX"}"#,
            r#"{"draftId":"42","draftFolder":"Drafts"}"#,
            r#"{"replyId":"42bad","replyFolder":"INBOX","replyValidity":7}"#,
            r#"{"to":["a@example.com"],"attachments":[{"filename":"bad/file","mimeType":"text/plain","content":"QQ=="}]}"#,
        ] {
            assert!(validate(Doc::parse(raw)?).is_err(), "{raw}");
        }
        Ok(())
    }
    #[test]
    fn timestamp_roundtrip_and_schedule_bounds() -> Result<()> {
        let parse = Service::parse_timestamp;
        assert_eq!(parse("2000-01-01T00:00:00Z")?, Timestamp(0));
        assert_eq!(parse("1999-12-31T23:00:00-01:00")?, Timestamp(0));
        assert_eq!(
            parse("2000-01-01T02:00:00.123456789+02:00")?,
            Timestamp(123456)
        );
        for raw in [ZERO, "2024-02-29T04:05:06.1Z", "2027-01-01T00:00:00Z"] {
            assert_eq!(stamp(parse(raw)?), raw);
        }
        assert_eq!(
            stamp(next_year(parse("2024-02-29T00:00:00Z")?)),
            "2025-03-01T00:00:00Z"
        );
        for bad in [
            "",
            "2026-02-29T00:00:00Z",
            "2026-13-40T00:00:00Z",
            "2026-02-01T25:00:00Z",
        ] {
            assert!(parse(bad).is_err())
        }
        Ok(())
    }
}
