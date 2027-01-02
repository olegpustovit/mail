use super::*;
use folders::mailbox;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Location {
    pub folder: String,
    pub id: String,
    pub validity: u32,
}
#[derive(Debug, Default)]
pub struct DraftOptions {
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub html: bool,
    pub reply_to_id: String,
    pub folder: String,
    pub replace_id: String,
    pub replace_validity: u32,
    pub reply_validity: u32,
    pub attachments: Vec<mime::Attachment>,
}
const COLORS: [&str; 7] = ["red", "orange", "yellow", "green", "blue", "purple", "gray"];
const BITS: [&str; 3] = ["$MailFlagBit0", "$MailFlagBit1", "$MailFlagBit2"];
const CLEAR: &str = "$MailFlagBit0 $MailFlagBit1 $MailFlagBit2 $FollowUp $Important $Deadline $FlagRed $FlagOrange $FlagYellow $FlagGreen $FlagBlue $FlagPurple $FlagGray";
pub fn flag_color(flags: &[String]) -> &'static str {
    if !has(flags, r"\Flagged") {
        return "";
    }
    let mut index = 0;
    for (i, key) in BITS.iter().enumerate() {
        if has(flags, key) {
            index |= 1 << i
        }
    }
    COLORS.get(index).copied().unwrap_or("red")
}
fn keywords(kind: &str, color: &str) -> Result<String> {
    let key = match kind {
        "none" => return Ok(String::new()),
        "follow-up" => "$FollowUp",
        "important" => "$Important",
        "deadline" => "$Deadline",
        _ => return Err(Error::Invalid(format!("invalid flag type: {kind}"))),
    };
    let mut flags = vec![r"\Flagged", key];
    if !color.is_empty() {
        let index = COLORS
            .iter()
            .position(|&s| s == color)
            .ok_or_else(|| Error::Invalid(format!("invalid color: {color}")))?;
        for (i, key) in BITS.iter().enumerate() {
            if index & (1 << i) != 0 {
                flags.push(key)
            }
        }
    }
    Ok(flags.join(" "))
}
fn marker_key(marker: &str) -> Result<String> {
    let key = marker.to_ascii_lowercase();
    if key.len() > 100
        || !key.starts_with("$terminalmail_")
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"$_-".contains(&b))
    {
        return Err(Error::Invalid("invalid relocation".into()));
    }
    Ok(key)
}
fn supports_marker(f: &FolderInfo, key: &str) -> bool {
    let flags = &f.permanent_flags;
    flags.is_empty() || has(flags, r"\*") || has(flags, key)
}
fn require_validity(folder: &FolderInfo, expected: u32) -> Result<()> {
    if expected == 0 || folder.uid_validity != expected {
        Err(Error::LocationChanged)
    } else {
        Ok(())
    }
}
fn sent_folder(rows: &[FolderInfo]) -> Result<&str> {
    if let Some(sent) = rows.iter().find(|f| has(&f.attributes, r"\Sent")) {
        return Ok(&sent.name);
    }
    for name in [
        "Sent Messages",
        "Sent",
        "Sent Items",
        "INBOX.Sent Messages",
        "INBOX.Sent",
    ] {
        if let Some(sent) = rows.iter().find(|f| f.name.eq_ignore_ascii_case(name)) {
            return Ok(&sent.name);
        }
    }
    Err(Error::Invalid("sent mailbox not found".into()))
}
impl<W: Wire> Client<W> {
    /// UIDs are only valid with their UIDVALIDITY. Every command that changes messages by UID
    /// goes through here: it runs only while this connection holds `folder` selected with the
    /// expected generation, as reported by its own SELECT or an untagged UIDVALIDITY since.
    fn held(&self, folder: &str, validity: u32) -> Result<()> {
        let s = &self.selected;
        if validity == 0 || s.name != folder || s.uid_validity != validity {
            return Err(Error::LocationChanged);
        }
        Ok(())
    }
    async fn uid_write(&mut self, at: (&str, u32), cmd: &str) -> Result<Row> {
        self.held(at.0, at.1)?;
        let reply = self.command(cmd).await?;
        // A renumbering announced during the command leaves its effect unknown.
        self.held(at.0, at.1)?;
        Ok(reply)
    }
    async fn store(&mut self, at: (&str, u32), uid: u32, add: bool, flags: &str) -> Result<()> {
        let op = if add { '+' } else { '-' };
        self.uid_write(at, &format!("UID STORE {uid} {op}FLAGS.SILENT ({flags})"))
            .await
            .map(|_| ())
    }
    async fn select_at(&mut self, folder: &str, validity: u32) -> Result<()> {
        require_validity(&self.select_for_mail(folder).await?, validity)
    }
    pub async fn mark_read(
        &mut self,
        folder: &str,
        id: &str,
        validity: u32,
        read: bool,
    ) -> Result<()> {
        let uid = parse_uid(id)?;
        self.select_at(folder, validity).await?;
        self.store((folder, validity), uid, read, r"\Seen")
            .await
            .map_err(|e| e.context("failed to mark email"))
    }
    pub async fn flag_email(
        &mut self,
        folder: &str,
        id: &str,
        validity: u32,
        kind: &str,
        color: &str,
    ) -> Result<()> {
        let flags = keywords(kind, color)?;
        let uid = parse_uid(id)?;
        self.select_at(folder, validity).await?;
        let at = (folder, validity);
        let clear = if flags.is_empty() {
            format!(r"{CLEAR} \Flagged")
        } else {
            CLEAR.into()
        };
        self.store(at, uid, false, &clear)
            .await
            .map_err(|e| e.context("clear previous flag color"))?;
        if !flags.is_empty() {
            self.store(at, uid, true, &flags)
                .await
                .map_err(|e| e.context("set flags"))?;
        }
        Ok(())
    }
    /// Only UID EXPUNGE (RFC 4315) is used, so messages another client marked \Deleted stay.
    async fn expunge(&mut self, at: (&str, u32), uid: u32) -> Result<()> {
        if !self.supports("UIDPLUS") {
            return Err(Error::Invalid(
                "server does not support safe permanent deletion (UIDPLUS required)".into(),
            ));
        }
        self.store(at, uid, true, r"\Deleted").await?;
        self.uid_write(at, &format!("UID EXPUNGE {uid}"))
            .await
            .map(|_| ())
    }
    async fn special_use(&mut self, attr: &str) -> Result<String> {
        self.folders()
            .await
            .map_err(|e| e.context("list Gmail mailboxes"))?
            .into_iter()
            .find(|f| has(&f.attributes, attr))
            .map(|f| f.name)
            .ok_or_else(|| Error::Invalid(format!("Gmail mailbox with attribute {attr} not found")))
    }
    pub async fn delete_email(
        &mut self,
        folder: &str,
        id: &str,
        validity: u32,
        permanent: bool,
    ) -> Result<()> {
        let uid = parse_uid(id)?;
        if permanent {
            self.select_at(folder, validity).await?;
            return self.expunge((folder, validity), uid).await;
        }
        let trash = if self.provider == Provider::Gmail {
            self.special_use(r"\Trash").await?
        } else if self
            .list_folders()
            .await?
            .iter()
            .any(|f| f == "Deleted Messages")
        {
            "Deleted Messages".into()
        } else {
            "Trash".into()
        };
        self.move_email(folder, &trash, id, validity).await
    }
    pub async fn move_email(
        &mut self,
        from: &str,
        to: &str,
        id: &str,
        validity: u32,
    ) -> Result<()> {
        let key = format!("$TerminalMail_{}", mime::uuid()?);
        let dest = self
            .relocate(
                &Location {
                    folder: from.into(),
                    id: id.into(),
                    validity,
                },
                to,
                &key,
            )
            .await
            .map_err(|e| e.context("failed to move email"))?;
        self.clear_move_marker(&dest, &key).await
    }
    async fn exists(&mut self, uid: u32) -> Result<bool> {
        Ok(self.search(&format!("UID {uid}")).await? == [uid])
    }
    // iCloud SEARCH KEYWORD can miss markers which FETCH FLAGS returns.
    async fn marker_uid(&mut self, uid: Option<u32>, key: &str) -> Result<Option<u32>> {
        let set = uid.map_or_else(|| "1:*".into(), |u| u.to_string());
        let mut matched = None;
        self.run(&format!("UID FETCH {set} (UID FLAGS)"), None, |_, row| {
            if row.kind != "FETCH" {
                return Ok(());
            }
            let fields = row.fields();
            if field(fields, "FLAGS").list().iter().any(|f| f.is(key)) {
                let n = field(fields, "UID").number::<u32>()?;
                if n == 0
                    || uid.is_some_and(|u| u != n)
                    || matched.replace(n).is_some_and(|u| u != n)
                {
                    return Err(Error::LocationChanged);
                }
            }
            Ok(())
        })
        .await?;
        Ok(matched)
    }
    async fn find_marker(&mut self, to: &str, key: &str) -> Result<Option<Location>> {
        let info = self.open(to, true, 0, 0).await?;
        if info.total != 0
            && let Some(uid) = self.marker_uid(None, key).await?
        {
            return Ok(Some(Location {
                folder: to.into(),
                id: uid.to_string(),
                validity: info.uid_validity,
            }));
        }
        if !supports_marker(&info, key) {
            return Err(Error::MarkerUnsupported);
        }
        Ok(None)
    }
    async fn finish_copy(&mut self, from: &Location, uid: u32) -> Result<()> {
        require_validity(&self.select(&from.folder).await?, from.validity)?;
        if !self.exists(uid).await? {
            return Ok(());
        }
        if !self.supports("UIDPLUS") {
            return Err(Error::MarkerUnsupported);
        }
        self.expunge((&from.folder, from.validity), uid).await
    }
    /// A retry must reuse the persisted marker. The destination is checked before any COPY.
    pub async fn relocate(&mut self, from: &Location, to: &str, marker: &str) -> Result<Location> {
        let key = marker_key(marker)?;
        let uid = parse_uid(&from.id)?;
        let same = from.folder == to
            || (from.folder.eq_ignore_ascii_case("INBOX") && to.eq_ignore_ascii_case("INBOX"));
        if let Some(dest) = self.find_marker(to, &key).await? {
            if same {
                if dest.validity != from.validity || parse_uid(&dest.id)? != uid {
                    return Err(Error::LocationChanged);
                }
                return Ok(from.clone());
            }
            self.finish_copy(from, uid).await?;
            return Ok(dest);
        }
        let source = self.select(&from.folder).await?;
        require_validity(&source, from.validity)?;
        let can_move = self.supports("MOVE");
        let mut marked = supports_marker(&source, &key);
        if !self.supports("UIDPLUS") && (!marked || (!same && !can_move)) {
            return Err(Error::MarkerUnsupported);
        }
        if !self.exists(uid).await? {
            return Err(Error::LocationChanged);
        }
        if marked {
            self.store((&from.folder, from.validity), uid, true, &key)
                .await
                .map_err(|e| e.context("mark relocation"))?;
            marked = self.marker_uid(Some(uid), &key).await? == Some(uid);
        }
        if !marked && !self.supports("UIDPLUS") {
            return Err(Error::MarkerUnsupported);
        }
        if same {
            return Ok(from.clone());
        }
        let moving = can_move && marked;
        let verb = if moving { "MOVE" } else { "COPY" };
        let reply = self
            .uid_write(
                (&from.folder, from.validity),
                &format!("UID {verb} {uid} {}", mailbox(to)?),
            )
            .await
            .map_err(|e| {
                e.context("relocate message (destination will be checked before retry)")
            })?;
        let dest = if marked {
            self.find_marker(to, &key).await?.ok_or_else(|| {
                Error::Invalid("moved message destination could not be confirmed".into())
            })?
        } else {
            // Junk can discard keywords. COPYUID must confirm this exact UID and generation
            // before a source deletion. Losing the COPY reply may leave a duplicate, not a loss.
            let [code, validity, src, dst] = reply.data.as_slice() else {
                return Err(Error::Invalid(
                    "moved message destination could not be confirmed: server sent no COPYUID"
                        .into(),
                ));
            };
            if !code.is("COPYUID") || src.number::<u32>()? != uid {
                return Err(Error::LocationChanged);
            }
            let id = parse_uid(dst.text())?;
            let validity = validity.number()?;
            require_validity(&self.select(to).await?, validity)?;
            if let Err(e) = self.store((to, validity), id, true, &key).await
                && !matches!(e, Error::Server(_))
            {
                return Err(e);
            }
            Location {
                folder: to.into(),
                id: id.to_string(),
                validity,
            }
        };
        if !moving {
            self.finish_copy(from, uid).await?
        }
        Ok(dest)
    }
    pub async fn clear_move_marker(&mut self, location: &Location, marker: &str) -> Result<()> {
        let key = marker_key(marker)?;
        let uid = parse_uid(&location.id)?;
        require_validity(&self.select(&location.folder).await?, location.validity)?;
        self.store((&location.folder, location.validity), uid, false, &key)
            .await
    }
    async fn append(&mut self, folder: &str, flag: &str, raw: &[u8]) -> Result<()> {
        if raw.len() > MAX_MESSAGE {
            return Err(Error::MessageTooLarge);
        }
        // Omitting INTERNALDATE instructs the server to use the current time.
        self.run(
            &format!("APPEND {} ({flag}) {{{}}}", mailbox(folder)?, raw.len()),
            Some(raw),
            |_, _| Ok(()),
        )
        .await
        .map(|_| ())
    }
    pub async fn save_sent(&mut self, raw: &[u8]) -> Result<()> {
        let folders = self
            .folders()
            .await
            .map_err(|e| e.context("list Sent mailbox"))?;
        self.append(sent_folder(&folders)?, r"\Seen", raw)
            .await
            .map_err(|e| e.context("append Sent copy"))
    }
    async fn draft_folder(&mut self) -> Result<String> {
        if self.provider == Provider::Gmail {
            return self.special_use(r"\Drafts").await;
        }
        let all = self.list_folders().await?;
        Ok(["Drafts", "INBOX.Drafts", "[Gmail]/Drafts"]
            .into_iter()
            .find(|s| all.iter().any(|v| v == s))
            .unwrap_or("Drafts")
            .into())
    }
    pub async fn save_draft(
        &mut self,
        from: &str,
        to: &[String],
        subject: &str,
        body: &str,
        opts: DraftOptions,
    ) -> Result<String> {
        if subject.contains(['\n', '\r']) {
            return Err(Error::Invalid("subject contains a line break".into()));
        }
        for addr in std::iter::once(from).chain(
            to.iter()
                .chain(&opts.cc)
                .chain(&opts.bcc)
                .map(String::as_str),
        ) {
            if addr.contains(['\n', '\r']) {
                return Err(Error::Invalid("address contains a line break".into()));
            }
            mime::parse_address(addr)
                .map_err(|e| Error::Invalid(format!("invalid draft address: {e}")))?;
        }
        let previous = (!opts.replace_id.is_empty())
            .then(|| parse_uid(&opts.replace_id))
            .transpose()?;
        mime::validate_attachments(&opts.attachments)?;
        let drafts = self.draft_folder().await?;
        if previous.is_some()
            && opts.replace_validity != 0
            && self.select(&drafts).await?.uid_validity != opts.replace_validity
        {
            return Err(Error::Invalid(
                "draft mailbox changed; refresh before replacing".into(),
            ));
        }
        let mut headers = vec![("From", from.to_string()), ("To", to.join(", "))];
        if !opts.cc.is_empty() {
            headers.push(("Cc", opts.cc.join(", ")))
        }
        if !opts.bcc.is_empty() {
            headers.push(("Bcc", opts.bcc.join(", ")))
        }
        let mut subject = subject.to_owned();
        if !opts.reply_to_id.is_empty() {
            let folder = if opts.folder.is_empty() {
                "INBOX"
            } else {
                &opts.folder
            };
            let email = self
                .email_at(folder, &opts.reply_to_id, opts.reply_validity)
                .await
                .map_err(|e| {
                    if matches!(e, Error::LocationChanged) {
                        Error::Invalid("reply mailbox changed; refresh before saving".into())
                    } else {
                        e
                    }
                })?;
            subject = email.subject;
            if !subject.to_ascii_lowercase().starts_with("re:") {
                subject.insert_str(0, "Re: ")
            }
            if !email.message_id.is_empty() {
                let mut refs = email.references;
                refs.push(email.message_id.clone());
                headers.push(("In-Reply-To", email.message_id));
                headers.push(("References", refs.join(" ")));
            }
        }
        headers.push(("Subject", subject));
        let id = mime::uuid()?;
        let message_id = match self.provider {
            Provider::Gmail => format!("<{id}@{}>", self.provider.host()),
            Provider::ICloud => format!("<{id}.{}@mcp-icloud-email>", self.username),
        };
        headers.push(("Message-ID", message_id.clone()));
        let body = body.to_owned();
        let raw = rt::blocking(move || {
            let headers: Vec<_> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
            mime::encode(&headers, &body, opts.html, &opts.attachments)
        })
        .await??;
        self.append(&drafts, r"\Draft", &raw)
            .await
            .map_err(|e| e.context("failed to append draft"))?;
        let current = self
            .select(&drafts)
            .await
            .map_err(|e| e.context("select draft folder after save"))?;
        let found = self
            .search(&format!("HEADER Message-ID {}", quote(&message_id)?))
            .await;
        let uid = match found.as_deref() {
            Ok([uid]) => *uid,
            _ => {
                return Err(Error::Invalid(format!(
                    "draft saved but its UID could not be confirmed: {}",
                    found
                        .err()
                        .map_or_else(|| "<nil>".into(), |e| e.to_string())
                )));
            }
        };
        if let Some(old) = previous
            && old != uid
        {
            // Without the generation the old UID may name another message: keep it.
            let result = if current.uid_validity != opts.replace_validity {
                Err(Error::LocationChanged)
            } else {
                self.expunge((&drafts, opts.replace_validity), old).await
            };
            if let Err(source) = result {
                return Err(Error::DraftSaved {
                    id: uid.to_string(),
                    source: Box::new(source),
                });
            }
        }
        Ok(uid.to_string())
    }
}
