//! Single-account MCP on stdin/stdout. No database or hosted identity is initialized.
use crate::{auth, imap, mcp, mime, smtp};
use mote::rt;
use std::{
    cell::RefCell,
    collections::HashMap,
    env,
    fs::File,
    io::{self, BufRead, Read, Write},
    ops::{Deref, DerefMut},
    rc::Rc,
};

struct Session {
    email: String,
    password: String,
    sender: smtp::Client,
    idle: RefCell<Option<imap::Client>>,
    /// UIDVALIDITY of each (folder, UID) this session returned; writes are checked against it.
    seen: RefCell<HashMap<(String, String), u32>>,
}
thread_local! {static SESSION:RefCell<Option<Rc<Session>>>=const{RefCell::new(None)};}
fn session() -> Result<Rc<Session>, String> {
    SESSION
        .with(|s| s.borrow().clone())
        .ok_or_else(|| "iCloud account unavailable".into())
}
pub(crate) fn info() -> Result<auth::Mailbox, String> {
    Ok(auth::Mailbox {
        address: session()?.email.clone(),
        provider: "icloud".into(),
        id: String::new(),
        scope: String::new(),
    })
}
pub(crate) struct Mailbox {
    session: Rc<Session>,
    client: Option<imap::Client>,
}
impl Deref for Mailbox {
    type Target = imap::Client;
    fn deref(&self) -> &Self::Target {
        self.client.as_ref().unwrap()
    }
}
impl DerefMut for Mailbox {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.client.as_mut().unwrap()
    }
}
impl Drop for Mailbox {
    fn drop(&mut self) {
        if let Some(client) = self.client.take().filter(|c| !c.closed()) {
            self.session.idle.replace(Some(client));
        }
    }
}
pub(crate) async fn open() -> Result<Box<Mailbox>, String> {
    let session = session()?;
    let idle = session.idle.take();
    let client = match idle {
        Some(client) => client,
        None => imap::Client::connect(
            imap::Provider::ICloud,
            &session.email,
            &session.password,
            imap::Mode::Command,
        )
        .await
        .map_err(|e| e.to_string())?,
    };
    Ok(Box::new(Mailbox {
        session,
        client: Some(client),
    }))
}
fn select_folders(name: &str, items: Vec<imap::FolderInfo>) -> Vec<String> {
    if name == "*" || name.eq_ignore_ascii_case("all") {
        return items
            .into_iter()
            .filter(|f| !matches!(f.role.as_str(), "trash" | "junk"))
            .map(|f| f.name)
            .collect();
    }
    let found = items
        .iter()
        .find(|f| f.name == name)
        .or_else(|| items.iter().find(|f| f.name.eq_ignore_ascii_case(name)))
        .or_else(|| items.iter().find(|f| f.role.eq_ignore_ascii_case(name)));
    vec![found.map_or_else(|| name.into(), |f| f.name.clone())]
}
impl Mailbox {
    async fn search_folders(&mut self, name: &str) -> imap::Result<Vec<String>> {
        match name.to_ascii_lowercase().as_str() {
            "all" | "*" | "sent" | "drafts" | "archive" | "trash" | "junk" => {
                Ok(select_folders(name, self.folders().await?))
            }
            _ => Ok(vec![name.into()]),
        }
    }
    pub async fn search_emails(
        &mut self,
        folder: &str,
        query: &str,
        filters: &imap::EmailFilters,
    ) -> imap::Result<(Vec<imap::Email>, usize)> {
        let folders = self.search_folders(folder).await?;
        let found = self.search_folder_page(&folders, query, filters).await?;
        found.0.iter().for_each(|e| self.remember(e));
        Ok(found)
    }
    fn remember(&self, e: &imap::Email) {
        let mut seen = self.session.seen.borrow_mut();
        if seen.len() >= 100_000 {
            seen.clear()
        }
        seen.insert((e.folder.clone(), e.id.clone()), e.uid_validity);
    }
    pub async fn get_email(&mut self, folder: &str, id: &str) -> imap::Result<imap::Email> {
        let e = self.deref_mut().get_email(folder, id).await?;
        self.remember(&imap::Email {
            folder: folder.into(),
            id: id.into(),
            uid_validity: e.uid_validity,
            ..Default::default()
        });
        Ok(e)
    }
    /// A UID this session never returned has no known generation and is refused.
    pub async fn stored_validity(&mut self, folder: &str, id: &str) -> imap::Result<u32> {
        let key = (folder.to_owned(), id.to_owned());
        self.session
            .seen
            .borrow()
            .get(&key)
            .copied()
            .filter(|&v| v != 0)
            .ok_or(imap::Error::LocationChanged)
    }
    pub async fn count_emails(
        &mut self,
        folder: &str,
        filters: &imap::EmailFilters,
    ) -> imap::Result<usize> {
        let mut total = 0;
        for name in self.search_folders(folder).await? {
            total += self.deref_mut().count_emails(&name, filters).await?;
        }
        Ok(total)
    }
    pub async fn send_email(&mut self, mail: smtp::Outgoing) -> Result<(), smtp::Error> {
        // Transfer the IMAP lease to Sent filing, which can finish after the caller leaves.
        let mut lease = Self {
            session: self.session.clone(),
            client: self.client.take(),
        };
        let save: smtp::SaveSent = Box::new(move |raw| {
            Box::pin(async move { lease.save_sent(&raw).await.map_err(|e| e.to_string()) })
        });
        self.session.sender.send(mail, Some(save)).await
    }
    pub async fn reply_to_email(
        &mut self,
        original: &imap::Email,
        all: bool,
        mail: smtp::Outgoing,
    ) -> Result<(), smtp::Error> {
        let message = mime::Message {
            from: original.from.clone(),
            to: original.to.clone(),
            cc: original.cc.clone(),
            subject: original.subject.clone(),
            message_id: original.message_id.clone(),
            references: original.references.clone(),
            ..Default::default()
        };
        self.send_email(self.session.sender.reply(&message, all, mail))
            .await
    }
}

const MAX_LINE: usize = 12 << 20;
fn line(input: impl BufRead) -> io::Result<Vec<u8>> {
    let mut raw = Vec::new();
    input
        .take(MAX_LINE as u64 + 1)
        .read_until(b'\n', &mut raw)?;
    if raw.len() > MAX_LINE {
        return Err(io::Error::other("MCP request too large"));
    }
    Ok(raw)
}
async fn serve(session: Rc<Session>) -> io::Result<()> {
    SESSION.with(|s| s.replace(Some(session.clone())));
    open()
        .await
        .map_err(io::Error::other)?
        .list_folders()
        .await
        .map_err(io::Error::other)?;
    loop {
        let line = rt::blocking(|| line(io::stdin().lock())).await??;
        if line.is_empty() {
            break;
        }
        let reply = mcp::stdio_line(&line).await?;
        if !reply.is_empty() {
            rt::blocking(move || {
                let mut out = io::stdout().lock();
                out.write_all(&reply)?;
                out.flush()
            })
            .await??;
        }
    }
    if let Some(mut mail) = session.idle.take() {
        let _ = mail.close().await;
    }
    Ok(())
}

pub fn run() -> io::Result<()> {
    let mut file = String::new();
    if let Ok(input) = File::open(".env") {
        input.take(65537).read_to_string(&mut file)?;
        if file.len() > 65536 {
            return Err(io::Error::other(".env is too large"));
        }
    }
    let mut vars = dotenv(&file).unwrap_or_default();
    let mut get = |key: &str| {
        env::var(key)
            .ok()
            .or_else(|| vars.remove(key))
            .filter(|s| !s.is_empty())
    };
    let email = get("ICLOUD_EMAIL")
        .ok_or_else(|| io::Error::other("ICLOUD_EMAIL environment variable is required"))?;
    let password=get("ICLOUD_PASSWORD").ok_or_else(||io::Error::other("ICLOUD_PASSWORD environment variable is required (use app-specific password from appleid.apple.com)"))?;
    let sender =
        smtp::Client::new("icloud", email.clone(), password.clone()).map_err(io::Error::other)?;
    let done = Rc::new(RefCell::new(Ok(())));
    let result = done.clone();
    rt::shutdown_grace(60);
    rt::run(async move {
        let session = Rc::new(Session {
            email,
            password,
            sender,
            idle: RefCell::new(None),
            seen: RefCell::default(),
        });
        let status = serve(session).await;
        SESSION.with(|s| s.take());
        result.replace(status).ok();
        rt::stop();
    })?;
    done.replace(Ok(()))
}

// Like godotenv.Load: file variables can refer to earlier assignments, but never
// override the process environment. Avoid global environment mutation after startup.
fn dotenv(file: &str) -> Option<HashMap<String, String>> {
    let file = file.replace("\r\n", "\n");
    let mut rest = file.as_str();
    let mut vars = HashMap::<String, String>::new();
    let mut budget = 1usize << 20;
    while !rest.trim_start().is_empty() {
        rest = rest.trim_start();
        if rest.starts_with('#') {
            rest = rest.split_once('\n').map_or("", |(_, tail)| tail);
            continue;
        }
        rest = rest
            .strip_prefix("export")
            .filter(|s| s.starts_with([' ', '\t']))
            .unwrap_or(rest)
            .trim_start();
        let (key, value) = rest.split_once(['=', ':'])?;
        let key = key.trim_end_matches([' ', '\t']);
        if key.is_empty()
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.".contains(&b))
        {
            return None;
        }
        rest = value.trim_start_matches([' ', '\t']);
        let quote = rest.chars().next().filter(|c| matches!(c, '\'' | '"'));
        let value = if let Some(q) = quote {
            let start = &rest[1..];
            let end = start
                .match_indices(q)
                .find(|(i, _)| !start[..*i].ends_with('\\'))?
                .0;
            rest = &start[end + 1..];
            &start[..end]
        } else {
            let (line, tail) = rest.split_once('\n').unwrap_or((rest, ""));
            rest = tail;
            let end = line
                .rmatch_indices('#')
                .find(|(i, _)| line[..*i].ends_with([' ', '\t']))
                .map_or(line.len(), |(i, _)| i);
            line[..end].trim()
        };
        let mut expanded = String::new();
        let mut chars = value.chars().peekable();
        while let Some(c) = chars.next() {
            if quote != Some('\'')
                && c == '\\'
                && (quote == Some('"') || chars.peek() == Some(&'$'))
            {
                expanded.push(match chars.next() {
                    Some('r') => '\r',
                    Some('n') => '\n',
                    other => other.unwrap_or('\\'),
                });
            } else if quote != Some('\'') && c == '$' {
                let brace = chars.next_if_eq(&'{').is_some();
                let mut name = String::new();
                while let Some(ch) =
                    chars.next_if(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_')
                {
                    name.push(ch)
                }
                if name.is_empty() {
                    expanded.push('$');
                    if brace {
                        expanded.push('{')
                    }
                } else {
                    if brace {
                        chars.next_if_eq(&'}');
                    }
                    if let Some(v) = vars.get(&name) {
                        expanded.push_str(v)
                    }
                }
            } else {
                expanded.push(c)
            }
            if expanded.len() > budget {
                return None;
            }
        }
        budget -= expanded.len();
        vars.insert(key.into(), expanded);
    }
    Some(vars)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn env_file_supports_exports_comments_and_quotes() {
        let vars=dotenv("# example\r\nexport USER = hello\nICLOUD_EMAIL: $USER@example.test # comment\nICLOUD_PASSWORD='a #$USER'\nMORE=\"$USER\\nsecond\"\n").unwrap();
        assert_eq!(vars["ICLOUD_EMAIL"], "hello@example.test");
        assert_eq!(vars["ICLOUD_PASSWORD"], "a #$USER");
        assert_eq!(vars["MORE"], "hello\nsecond");
        assert!(dotenv("ICLOUD_PASSWORD='missing").is_none());
    }
    #[test]
    fn local_search_resolves_roles_and_excludes_trash_and_junk() {
        let items = || {
            [
                ("Sent Messages", "sent"),
                ("Sent", ""),
                ("INBOX", "inbox"),
                ("Deleted Messages", "trash"),
                ("Spam", "junk"),
            ]
            .map(|(name, role)| imap::FolderInfo {
                name: name.into(),
                role: role.into(),
                ..Default::default()
            })
            .to_vec()
        };
        assert_eq!(select_folders("sent", items()), ["Sent"]);
        assert_eq!(select_folders("trash", items()), ["Deleted Messages"]);
        assert_eq!(
            select_folders("*", items()),
            ["Sent Messages", "Sent", "INBOX"]
        );
    }
}
