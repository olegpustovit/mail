use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, Default)]
pub struct EmailFilters {
    pub before_uid: u32,
    pub expected_validity: u32,
    pub advanced: bool,
    pub sort_by_date: bool,
    pub last_days: u32,
    pub since: Option<i64>,
    pub before: Option<i64>,
    pub unread_only: bool,
    pub limit: usize,
    pub offset: usize,
}
#[derive(Debug, Default)]
pub struct SearchPage {
    pub messages: Vec<Email>,
    pub total: usize,
    pub next_uid: u32,
    pub uid_validity: u32,
}
#[derive(Debug, Default)]
pub struct Query {
    terms: Vec<(String, String)>,
}
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
fn ymd(t: i64) -> Result<String> {
    if !(-62135596800..=253402300799).contains(&t) {
        return Err(Error::Invalid("invalid search date".into()));
    }
    let mut s = Vec::new();
    mote::json::rfc3339(&mut s, t * 1_000_000);
    Ok(String::from_utf8(s[..10].to_vec()).unwrap())
}
fn imap_date(s: &str) -> Option<String> {
    if s.len() != 10
        || !s.bytes().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
    {
        return None;
    }
    let m = s[5..7].parse::<usize>().ok()?;
    Some(format!(
        "{}-{}-{}",
        &s[8..],
        MONTHS.get(m.checked_sub(1)?)?,
        &s[..4]
    ))
}
fn valid_date(s: &str) -> bool {
    let Some(date) = imap_date(s) else {
        return false;
    };
    mime::parse_date(&format!("{date} 00:00:00 +0000"))
        .and_then(|t| ymd(t).ok())
        .as_deref()
        == Some(s)
}
impl Query {
    pub fn parse(raw: &str) -> Result<Self> {
        if raw.len() > 1000 || raw.contains(['\r', '\n', '\0']) {
            return Err(Error::Invalid("invalid search query".into()));
        }
        let mut q = Self::default();
        static TOKENS: std::sync::LazyLock<regex_lite::Regex> =
            std::sync::LazyLock::new(|| regex_lite::Regex::new(r#"(?:[^\s"]+|"[^"]*")+"#).unwrap());
        for token in TOKENS.find_iter(raw).map(|m| m.as_str()) {
            let (key, value) = token.split_once(':').unwrap_or(("", token));
            let key = key.to_lowercase();
            let mut value = value.trim_matches('"').to_owned();
            if key == "is" || key == "has" {
                value.make_ascii_lowercase()
            }
            match key.as_str() {
                "after" | "before" if !valid_date(&value) => {
                    return Err(Error::Invalid("search dates must use YYYY-MM-DD".into()));
                }
                "is" if !matches!(value.as_str(), "read" | "unread" | "flagged") => {
                    return Err(Error::Invalid("unknown is: search filter".into()));
                }
                "has" if value != "attachment" => {
                    return Err(Error::Invalid("unknown has: search filter".into()));
                }
                _ => (),
            }
            if !value.is_empty() {
                q.terms.push((key, value))
            }
        }
        Ok(q)
    }
    pub fn includes_folder(&self, name: &str, role: &str) -> bool {
        let mut scoped = false;
        for (k, v) in &self.terms {
            if k != "in" {
                continue;
            }
            scoped = true;
            if v != "all"
                && v != "anywhere"
                && v.to_lowercase() != name.to_lowercase()
                && !v.eq_ignore_ascii_case(role)
            {
                return false;
            }
        }
        scoped || !matches!(role, "trash" | "junk")
    }
    pub fn matches_metadata(&self, email: &Email) -> bool {
        self.terms.iter().all(|(key, value)| {
            let contains = |s: &str| s.to_lowercase().contains(&value.to_lowercase());
            match key.as_str() {
                "from" => contains(&email.from),
                "to" => contains(&email.to.join(" ")),
                "subject" => contains(&email.subject),
                "has" => !email.attachments.is_empty(),
                "is" => match value.as_str() {
                    "unread" => email.unread,
                    "read" => !email.unread,
                    _ => !email.flag_color.is_empty(),
                },
                "after" | "before" => {
                    let day = email
                        .date
                        .and_then(|t| ymd(t).ok())
                        .unwrap_or_else(|| "0001-01-01".into());
                    (key == "before") == (&day < value)
                }
                _ => true,
            }
        })
    }
    fn criteria(&self, filters: &EmailFilters) -> Result<String> {
        let mut parts = Vec::new();
        if filters.before_uid > 1 {
            parts.push(format!("UID 1:{}", filters.before_uid - 1))
        }
        let since = filters.since.or_else(|| {
            (filters.last_days != 0).then(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64
                    - i64::from(filters.last_days) * 86400
            })
        });
        for (k, v) in [("SINCE", since), ("BEFORE", filters.before)] {
            if let Some(t) = v {
                parts.push(format!("{k} {}", imap_date(&ymd(t)?).unwrap()))
            }
        }
        if filters.unread_only {
            parts.push("UNSEEN".into())
        }
        for (k, v) in &self.terms {
            match k.as_str() {
                "from" | "to" | "subject" => {
                    parts.push(format!("{} {}", k.to_ascii_uppercase(), quote(v)?))
                }
                "is" => parts.push(
                    match v.as_str() {
                        "unread" => "UNSEEN",
                        "read" => "SEEN",
                        _ => "FLAGGED",
                    }
                    .into(),
                ),
                "in" | "has" | "after" | "before" => (),
                _ => parts.push(format!("TEXT {}", quote(v)?)),
            }
        }
        if parts.is_empty() {
            parts.push("ALL".into())
        }
        let mut result = parts.join(" ");
        if !result.is_ascii() {
            result.insert_str(0, "CHARSET UTF-8 ")
        }
        Ok(result)
    }
}

pub fn compare_email_date(a: &Email, b: &Email) -> std::cmp::Ordering {
    b.date
        .cmp(&a.date)
        .then_with(|| (&a.mailbox, &a.folder, &a.id).cmp(&(&b.mailbox, &b.folder, &b.id)))
}
fn date_page(rows: &mut Vec<Email>, filters: &EmailFilters) {
    rows.sort_by(compare_email_date);
    rows.drain(..filters.offset.min(rows.len()));
    if filters.limit > 0 {
        rows.truncate(filters.limit)
    }
}
impl<W: Wire> Client<W> {
    pub(super) async fn search(&mut self, criteria: &str) -> Result<Vec<u32>> {
        let mut result = None;
        self.run(&format!("UID SEARCH {criteria}"), None, |_, r| {
            if matches!(r.kind.as_str(), "SEARCH" | "ESEARCH") && result.replace(r).is_some() {
                return Err(Error::Protocol("duplicate SEARCH response"));
            }
            Ok(())
        })
        .await?;
        let r = result.ok_or(Error::Protocol("missing SEARCH response"))?;
        let large = r.size > 65536 || r.kind == "ESEARCH";
        let parse = move || {
            let mut ids = Vec::new();
            if r.kind == "SEARCH" {
                for id in r.text.split_ascii_whitespace() {
                    if id.eq_ignore_ascii_case("(MODSEQ") {
                        break;
                    }
                    if ids.len() == MAX_UIDS {
                        return Err(Error::Limit("UIDs"));
                    }
                    ids.push(parse_uid(id)?);
                }
            } else {
                if !r.data.iter().any(|v| v.is("UID")) {
                    return Err(Error::Protocol("missing UID in ESEARCH"));
                }
                if let Some(pair) = r.data.windows(2).find(|kv| kv[0].is("ALL")) {
                    ids = events::expand(&events::ranges(pair[1].text())?)?;
                }
            }
            ids.sort_unstable();
            ids.dedup();
            Ok(ids)
        };
        if large {
            rt::blocking(parse).await?
        } else {
            parse()
        }
    }
    pub async fn uids(&mut self, folder: &str) -> Result<Vec<u32>> {
        self.select(folder).await?;
        self.search("ALL").await
    }
    pub async fn count_emails(&mut self, folder: &str, filters: &EmailFilters) -> Result<usize> {
        let criteria = Query::default().criteria(&EmailFilters {
            before_uid: 0,
            ..*filters
        })?;
        self.select_for_mail(folder).await?;
        Ok(self
            .search(&criteria)
            .await
            .map_err(|e| e.context("failed to search emails"))?
            .len())
    }
    pub async fn search_page(
        &mut self,
        folder: &str,
        query: &str,
        filters: &EmailFilters,
    ) -> Result<SearchPage> {
        if query.len() > 65536 {
            return Err(Error::Invalid("invalid search query".into()));
        }
        let mut plan = Query::default();
        if filters.advanced {
            plan = Query::parse(query)?
        } else if !query.is_empty() {
            plan.terms.push((String::new(), query.to_owned()))
        }
        let criteria = plan.criteria(filters)?;
        let validity = self.select_for_mail(folder).await?.uid_validity;
        if filters.expected_validity != 0 && filters.expected_validity != validity {
            return Err(Error::LocationChanged);
        }
        let mut page = SearchPage {
            uid_validity: validity,
            ..Default::default()
        };
        if filters.before_uid == 1 {
            return Ok(page);
        }
        let ids = self
            .search(&criteria)
            .await
            .map_err(|e| e.context("failed to search emails"))?;
        page.total = ids.len();
        if filters.offset >= ids.len() {
            return Ok(page);
        }
        let mut slice = ids.as_slice();
        if !filters.sort_by_date {
            let end = ids.len() - filters.offset;
            let start = if filters.limit > 0 {
                end.saturating_sub(filters.limit)
            } else {
                0
            };
            slice = &ids[start..end];
            if start > 0 {
                page.next_uid = slice[0]
            }
        }
        let mut retained = 0;
        for chunk in slice.chunks(200) {
            let rows = self
                .batch(chunk, 0, fetch::Fetch::Search)
                .await
                .map_err(|e| e.context("failed to fetch messages"))?;
            for mail in rows {
                if !filters.advanced || plan.matches_metadata(&mail) {
                    retained += mail.metadata_bytes();
                    if retained > MAX_RESULT_BYTES {
                        return Err(Error::Limit("SEARCH results"));
                    }
                    page.messages.push(mail);
                }
            }
            if filters.sort_by_date
                && filters.limit != 0
                && page.messages.len()
                    > filters
                        .limit
                        .saturating_add(filters.offset)
                        .saturating_mul(2)
            {
                date_page(
                    &mut page.messages,
                    &EmailFilters {
                        offset: 0,
                        limit: filters.limit + filters.offset,
                        ..*filters
                    },
                );
                retained = page.messages.iter().map(Email::metadata_bytes).sum();
            }
        }
        if filters.sort_by_date {
            date_page(&mut page.messages, filters)
        }
        Ok(page)
    }
    pub async fn search_emails(
        &mut self,
        folder: &str,
        query: &str,
        filters: &EmailFilters,
    ) -> Result<(Vec<Email>, usize)> {
        let page = self.search_page(folder, query, filters).await?;
        Ok((page.messages, page.total))
    }
    pub async fn search_folder_page(
        &mut self,
        folders: &[String],
        query: &str,
        filters: &EmailFilters,
    ) -> Result<(Vec<Email>, usize)> {
        let mut f = *filters;
        if folders.len() > 1 {
            f.offset = 0;
            f.sort_by_date = true;
            if f.limit > 0 {
                f.limit = f.limit.saturating_add(filters.offset)
            }
        }
        let mut rows = Vec::new();
        let mut total = 0;
        let mut retained = 0;
        for folder in folders {
            let (mut mail, count) = self.search_emails(folder, query, &f).await?;
            for e in &mut mail {
                e.folder = folder.clone();
                retained += e.metadata_bytes();
                if retained > MAX_RESULT_BYTES {
                    return Err(Error::Limit("SEARCH results"));
                }
            }
            rows.extend(mail);
            total += count;
            if folders.len() > 1 && f.limit != 0 {
                date_page(&mut rows, &f);
                retained = rows.iter().map(Email::metadata_bytes).sum()
            }
        }
        if folders.len() > 1 {
            date_page(&mut rows, filters)
        }
        Ok((rows, total))
    }
}
