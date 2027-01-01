use super::*;
use std::collections::HashMap;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FolderInfo {
    pub name: String,
    pub role: String,
    pub delimiter: String,
    pub attributes: Vec<String>,
    pub uid_validity: u32,
    pub uid_next: u32,
    pub highest_mod_seq: u64,
    pub total: u32,
    pub unread: u32,
    pub permanent_flags: Vec<String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StorageQuota {
    pub used: i64,
    pub limit: i64,
}

// Modified UTF-7 uses UTF-16BE, comma instead of slash, no padding, and &- for &.
pub(super) fn mailbox(s: &str) -> Result<String> {
    if s.is_empty() || s.len() > 1000 || s.contains(['\r', '\n', '\0']) {
        return Err(Error::Invalid("invalid mailbox".into()));
    }
    let mut name = String::new();
    let mut encoded = Vec::new();
    for c in s.chars().chain([' ']) {
        if (' '..='~').contains(&c) {
            if !encoded.is_empty() {
                name.push('&');
                name.push_str(&mime::BASE64_NOPAD.encode(&encoded).replace('/', ","));
                name.push('-');
                encoded.clear();
            }
            name.push(c);
            if c == '&' {
                name.push('-')
            }
        } else {
            for u in c.encode_utf16(&mut [0; 2]) {
                encoded.extend(u.to_be_bytes())
            }
        }
    }
    name.pop();
    quote(&name)
}
fn decode(v: &Value) -> Result<String> {
    let invalid = || Error::Protocol("invalid mailbox name");
    let mut s = std::str::from_utf8(v.bytes()).map_err(|_| invalid())?;
    if s.len() > 4096 {
        return Err(Error::Limit("mailbox"));
    }
    let mut out = String::new();
    while let Some((prefix, rest)) = s.split_once('&') {
        out.push_str(prefix);
        let (part, tail) = rest.split_once('-').ok_or_else(invalid)?;
        if part.is_empty() {
            out.push('&')
        } else {
            let raw = mime::BASE64_NOPAD
                .decode(part.replace(',', "/").as_bytes())
                .map_err(|_| invalid())?;
            if raw.len() % 2 != 0 {
                return Err(invalid());
            }
            for c in char::decode_utf16(
                raw.as_chunks::<2>()
                    .0
                    .iter()
                    .map(|p| u16::from_be_bytes([p[0], p[1]])),
            ) {
                out.push(c.map_err(|_| invalid())?)
            }
        }
        s = tail;
    }
    out.push_str(s);
    if out.is_empty() || out.len() > 1000 || out.contains(['\r', '\n', '\0']) {
        return Err(invalid());
    }
    Ok(out)
}

impl Provider {
    pub fn folder_role(self, name: &str, attrs: &[String]) -> String {
        for attr in attrs {
            if let Some(role) = attr.strip_prefix('\\') {
                let role = role.to_ascii_lowercase();
                if matches!(
                    role.as_str(),
                    "inbox" | "drafts" | "sent" | "archive" | "junk" | "trash" | "snoozed"
                ) {
                    return role;
                }
            }
        }
        let name = name.to_ascii_lowercase();
        match name.as_str() {
            "inbox" | "archive" | "snoozed" => name,
            _ if self == Provider::Gmail => String::new(),
            "drafts" | "sent" | "junk" | "trash" => name,
            "sent messages" => "sent".into(),
            "spam" => "junk".into(),
            "deleted messages" => "trash".into(),
            _ => String::new(),
        }
    }
}
impl FolderInfo {
    fn set(&mut self, key: &Value, value: &Value) -> Result<()> {
        match key.text().to_ascii_uppercase().as_str() {
            "UIDVALIDITY" => self.uid_validity = value.number()?,
            "UIDNEXT" => self.uid_next = value.number()?,
            "HIGHESTMODSEQ" => self.highest_mod_seq = value.number()?,
            "MESSAGES" => self.total = value.number()?,
            "UNSEEN" => self.unread = value.number()?,
            "PERMANENTFLAGS" => self.permanent_flags = value.flags(),
            _ => (),
        }
        Ok(())
    }
    fn status(row: &Row) -> Result<Self> {
        let [name, Value::List(items)] = row.data.as_slice() else {
            return Err(Error::Protocol("invalid STATUS"));
        };
        let mut f = Self {
            name: decode(name)?,
            ..Self::default()
        };
        for pair in items.as_chunks::<2>().0 {
            f.set(&pair[0], &pair[1])?;
        }
        if f.uid_validity == 0 {
            return Err(Error::Protocol("missing UIDVALIDITY"));
        }
        Ok(f)
    }
    fn selected(&mut self, row: &Row) -> Result<()> {
        if row.kind == "EXISTS" {
            self.total = row.num;
        }
        if row.kind == "OK"
            && let [key, value, ..] = row.data.as_slice()
            && !key.is("UNSEEN")
        {
            self.set(key, value)?;
        }
        Ok(())
    }
}
impl<W: Wire> Client<W> {
    pub(super) async fn select_for_mail(&mut self, name: &str) -> Result<FolderInfo> {
        self.select(name)
            .await
            .map_err(|e| e.context(format_args!("failed to select folder {name}")))
    }
    pub async fn select(&mut self, name: &str) -> Result<FolderInfo> {
        self.select_qresync(name, 0, 0).await
    }
    pub async fn select_qresync(
        &mut self,
        name: &str,
        validity: u32,
        mod_seq: u64,
    ) -> Result<FolderInfo> {
        if self.closed() {
            return Err(Error::Closed);
        }
        if self.mode == Mode::Sync
            && self.selected.name == name
            && self.selected.uid_validity != 0
            && (validity == 0 || validity == self.selected.uid_validity)
        {
            return Ok(self.selected.clone());
        }
        self.open(name, self.mode == Mode::Sync, validity, mod_seq)
            .await
    }
    pub(super) async fn open(
        &mut self,
        name: &str,
        read_only: bool,
        validity: u32,
        mod_seq: u64,
    ) -> Result<FolderInfo> {
        let verb = if read_only { "EXAMINE" } else { "SELECT" };
        let mut cmd = format!("{verb} {}", mailbox(name)?);
        if self.qresync && validity != 0 && mod_seq != 0 {
            cmd.push_str(&format!(" (QRESYNC ({validity} {mod_seq}))"));
        } else if self.mode == Mode::Sync && self.cond_store() {
            cmd.push_str(" (CONDSTORE)");
        }
        self.selected = FolderInfo {
            name: name.to_owned(),
            ..Default::default()
        };
        let mut info = self.selected.clone();
        let mut exists = false;
        let reply = self
            .run(&cmd, None, |_, row| {
                exists |= row.kind == "EXISTS";
                info.selected(&row)
            })
            .await;
        self.selected = FolderInfo::default();
        info.selected(&reply?)?;
        if !exists {
            return Err(Error::Protocol("missing EXISTS"));
        }
        if info.uid_validity == 0 {
            return Err(Error::Protocol("missing UIDVALIDITY"));
        }
        self.selected = info.clone();
        Ok(info)
    }
    fn status_items(&self) -> &'static str {
        if self.cond_store() {
            "MESSAGES UNSEEN UIDNEXT UIDVALIDITY HIGHESTMODSEQ"
        } else {
            "MESSAGES UNSEEN UIDNEXT UIDVALIDITY"
        }
    }
    async fn read_status(&mut self, name: &str, items: &str) -> Result<FolderInfo> {
        let mut result = None;
        self.run(
            &format!("STATUS {} ({items})", mailbox(name)?),
            None,
            |_, r| {
                if r.kind == "STATUS" {
                    let f = FolderInfo::status(&r)?;
                    if f.name == name
                        || name.eq_ignore_ascii_case("INBOX") && f.name.eq_ignore_ascii_case(name)
                    {
                        result = Some(f);
                    }
                }
                Ok(())
            },
        )
        .await?;
        let mut f = result.ok_or(Error::Protocol("missing STATUS"))?;
        f.role = self.provider.folder_role(name, &[]);
        if self.selected.name == name && f.uid_validity != self.selected.uid_validity {
            self.selected = FolderInfo::default()
        }
        Ok(f)
    }
    pub async fn status(&mut self, name: &str) -> Result<FolderInfo> {
        self.read_status(name, self.status_items()).await
    }
    pub async fn uid_validity(&mut self, name: &str) -> Result<u32> {
        self.read_status(name, "UIDVALIDITY")
            .await
            .map(|f| f.uid_validity)
            .map_err(|e| e.context("read mailbox UIDVALIDITY"))
    }
    async fn list(&mut self, status: bool, all: bool) -> Result<Vec<FolderInfo>> {
        let combined = status && self.supports("LIST-STATUS");
        let mut cmd = String::from("LIST \"\" \"*\"");
        let mut options = Vec::new();
        if self.mode == Mode::Sync && self.supports("SPECIAL-USE") {
            options.push("SPECIAL-USE".to_string());
        }
        if combined {
            options.push(format!("STATUS ({})", self.status_items()));
        }
        if !options.is_empty() {
            cmd.push_str(&format!(" RETURN ({})", options.join(" ")));
        }
        let mut rows = Vec::new();
        let mut stats = HashMap::new();
        let provider = self.provider;
        self.run(&cmd, None, |_, row| {
            if rows.len() + stats.len() > 65536 {
                return Err(Error::Limit("folders"));
            }
            if row.kind == "LIST" {
                let [attrs, delim, name, ..] = row.data.as_slice() else {
                    return Err(Error::Protocol("invalid LIST"));
                };
                let attributes = attrs.canonical(&[
                    r"\NonExistent",
                    r"\Noinferiors",
                    r"\Noselect",
                    r"\HasChildren",
                    r"\HasNoChildren",
                    r"\Marked",
                    r"\Unmarked",
                    r"\Subscribed",
                    r"\Remote",
                    r"\All",
                    r"\Archive",
                    r"\Drafts",
                    r"\Flagged",
                    r"\Junk",
                    r"\Sent",
                    r"\Trash",
                    r"\Important",
                ]);
                // RFC 5258: \NonExistent implies \Noselect. Gmail sends only the former for "[Gmail]".
                if !all && (has(&attributes, r"\Noselect") || has(&attributes, r"\NonExistent")) {
                    return Ok(());
                }
                let name = decode(name)?;
                let role = provider.folder_role(&name, &attributes);
                rows.push(FolderInfo {
                    name,
                    role,
                    attributes,
                    delimiter: delim.text().into(),
                    ..Default::default()
                });
            } else if combined && row.kind == "STATUS" {
                let f = FolderInfo::status(&row)?;
                stats.insert(f.name.clone(), f);
            }
            Ok(())
        })
        .await?;
        if status {
            if combined {
                rows.retain(|f| stats.contains_key(&f.name))
            }
            for row in &mut rows {
                let f = if combined {
                    stats.get(&row.name).unwrap().clone()
                } else {
                    self.status(&row.name).await?
                };
                *row = FolderInfo {
                    role: std::mem::take(&mut row.role),
                    attributes: std::mem::take(&mut row.attributes),
                    delimiter: std::mem::take(&mut row.delimiter),
                    ..f
                };
            }
        }
        if self.mode == Mode::Sync {
            rows.sort_by(|a, b| (a.role != "inbox", &a.name).cmp(&(b.role != "inbox", &b.name)))
        }
        Ok(rows)
    }
    pub async fn folders(&mut self) -> Result<Vec<FolderInfo>> {
        self.list(false, false).await
    }
    pub async fn folder_statuses(&mut self) -> Result<Vec<FolderInfo>> {
        self.list(true, false).await
    }
    pub async fn list_folders(&mut self) -> Result<Vec<String>> {
        Ok(self
            .list(false, true)
            .await
            .map_err(|e| e.context("failed to list folders"))?
            .into_iter()
            .map(|f| f.name)
            .collect())
    }
    pub async fn quota(&mut self) -> Result<Option<StorageQuota>> {
        if !self.supports("QUOTA") {
            return Ok(None);
        }
        let mut quota = None;
        self.run("GETQUOTAROOT INBOX", None, |_, row| {
            if row.kind == "QUOTA"
                && quota.is_none()
                && let [_, Value::List(items)] = row.data.as_slice()
            {
                let bytes = |x: &Value| {
                    x.number::<i64>()?
                        .checked_mul(1024)
                        .ok_or(Error::Limit("quota"))
                };
                for t in items.as_chunks::<3>().0 {
                    if t[0].is("STORAGE") {
                        quota = Some(StorageQuota {
                            used: bytes(&t[1])?,
                            limit: bytes(&t[2])?,
                        });
                        break;
                    }
                }
            }
            Ok(())
        })
        .await?;
        Ok(quota)
    }
    pub async fn create_folder(&mut self, name: &str, parent: &str) -> Result<()> {
        let path = if parent.is_empty() {
            name.to_owned()
        } else {
            format!("{parent}/{name}")
        };
        self.command(&format!("CREATE {}", mailbox(&path)?))
            .await
            .map_err(|e| e.context(format_args!("failed to create folder {path}")))
            .map(|_| ())
    }
    pub async fn rename_folder(&mut self, from: &str, to: &str) -> Result<()> {
        if from.eq_ignore_ascii_case("INBOX") || mailbox(from).is_err() || mailbox(to).is_err() {
            return Err(Error::Invalid("invalid mailbox rename".into()));
        }
        self.command(&format!("RENAME {} {}", mailbox(from)?, mailbox(to)?))
            .await
            .map(|_| ())
    }
    pub async fn delete_folder(&mut self, name: &str, force: bool) -> Result<(bool, usize)> {
        let count = self
            .count_emails(name, &EmailFilters::default())
            .await
            .map_err(|e| e.context(format_args!("failed to access folder {name}")))?;
        if count > 0 && !force {
            return Err(Error::FolderNotEmpty {
                name: name.into(),
                count,
            });
        }
        self.command(&format!("DELETE {}", mailbox(name)?))
            .await
            .map_err(|e| e.context(format_args!("failed to delete folder {name}")))?;
        Ok((count == 0, count))
    }
}
