use super::*;
use imap::{Email, EmailFilters};

pub(super) struct Query {
    name: &'static str,
    folder: String,
    text: String,
    pub filters: EmailFilters,
}
#[derive(Default)]
struct Page {
    total: usize,
    messages: Vec<Email>,
    folders: Vec<String>,
}

pub(super) fn failure(name: &str, e: String) -> String {
    match name {
        "count_emails" => format!("failed to count emails: {e}"),
        "list_folders" => format!("failed to list folders: {e}"),
        _ => e,
    }
}

// Hosted searches compare instants in the mirror; normalize RFC3339 offsets to UTC.
fn date(key: &str, raw: &str) -> Result<Option<i64>> {
    if raw.is_empty() {
        return Ok(None);
    }
    let bad = |tail: &str, part: &str| {
        format!(
            "invalid {key} format: parsing time {raw:?} as \"2006-01-02T15:04:05Z07:00\": cannot parse {tail:?} as {part:?} (use ISO 8601 format like '2024-01-15T14:30:00Z')"
        )
    };
    let range = |unit: &str| {
        format!(
            "invalid {key} format: parsing time {raw:?}: {unit} out of range (use ISO 8601 format like '2024-01-15T14:30:00Z')"
        )
    };
    let mut rest = raw;
    let mut fields = [0; 6];
    for (i, (part, separator)) in [
        ("2006", "-"),
        ("01", "-"),
        ("02", "T"),
        ("15", ":"),
        ("04", ":"),
        ("05", ""),
    ]
    .into_iter()
    .enumerate()
    {
        let digits = rest
            .get(..part.len())
            .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
            .ok_or_else(|| bad(rest, part))?;
        fields[i] = digits.parse::<usize>().unwrap();
        rest = &rest[digits.len()..];
        rest = rest
            .strip_prefix(separator)
            .ok_or_else(|| bad(rest, separator))?;
    }
    let [y, m, d, h, min, s] = fields;
    if h > 23 {
        return Err(range("hour"));
    }
    if min > 59 {
        return Err(range("minute"));
    }
    if s > 59 {
        return Err(range("second"));
    }
    if rest.starts_with(['.', ',']) && rest.as_bytes().get(1).is_some_and(u8::is_ascii_digit) {
        rest = rest[1..].trim_start_matches(|c: char| c.is_ascii_digit());
    }
    let mut offset = 0;
    if rest != "Z" {
        if rest.len() != 6
            || !rest.is_ascii()
            || !rest.starts_with(['+', '-'])
            || !rest[3..].starts_with(':')
            || !rest[1..3]
                .bytes()
                .chain(rest[4..].bytes())
                .all(|b| b.is_ascii_digit())
        {
            return Err(bad(rest, "Z07:00"));
        }
        if &rest[1..3] > "24" {
            return Err(range("time zone offset hour"));
        }
        if &rest[4..] > "60" {
            return Err(range("time zone offset minute"));
        }
        offset = (rest[1..3].parse::<i64>().unwrap() * 60 + rest[4..].parse::<i64>().unwrap()) * 60;
        if rest.starts_with('-') {
            offset = -offset;
        }
    }
    if !(1..=12).contains(&m) {
        return Err(range("month"));
    }
    let leap = y.is_multiple_of(4) && (!y.is_multiple_of(100) || y.is_multiple_of(400));
    let months = [
        31,
        if leap { 29 } else { 28 },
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
    if !(1..=months[m - 1]).contains(&d) {
        return Err(range("day"));
    }
    let years = y as i64 - 1;
    let days =
        years * 365 + years.div_euclid(4) - years.div_euclid(100) + years.div_euclid(400) - 719162;
    Ok(Some(
        (days + (months[..m - 1].iter().sum::<usize>() + d - 1) as i64) * 86400
            + (h * 3600 + min * 60 + s) as i64
            - offset,
    ))
}

fn numeric(args: &Doc, key: &str, default: usize, min: usize) -> Result<usize> {
    let Some(raw) = args.raw(key) else {
        return Ok(default);
    };
    let n = raw.parse::<f64>().map_err(|_| "invalid number")?;
    if n < min as f64 || (key == "limit" && n > 200.) {
        let why = if n < min as f64 {
            format!("minimum: {n}/1 is less than {min}.000000")
        } else {
            format!("maximum: {n}/1 is greater than 200.000000")
        };
        return Err(wire::property(key, &why));
    }
    if key == "last_days" && n >= i64::MAX as f64 {
        return Err("last_days is too large".into());
    }
    Ok((n as usize).min(i64::MAX as usize))
}

impl Query {
    pub fn new(name: &'static str, args: &Doc) -> Result<Self> {
        let searching = name == "search_emails";
        let days = numeric(args, "last_days", if searching { 30 } else { 0 }, 1)?;
        let since = date("since", &args.text("since"))?;
        let filters = EmailFilters {
            last_days: if since.is_some() {
                0
            } else {
                days.try_into().map_err(|_| "last_days is too large")?
            },
            unread_only: args.raw("unread_only") == Some("true"),
            since,
            before: date("before", &args.text("before"))?,
            limit: numeric(args, "limit", if searching { 50 } else { 0 }, 1)?,
            offset: numeric(args, "offset", 0, 0)?,
            ..Default::default()
        };
        Ok(Self {
            name,
            folder: folder(args, "folder"),
            text: args.text("query"),
            filters,
        })
    }
    fn page(&self, multiple: bool) -> EmailFilters {
        let mut f = self.filters;
        if multiple {
            f.limit = f.limit.saturating_add(f.offset).min(i64::MAX as usize);
            f.offset = 0;
        }
        f
    }
    async fn one(
        &self,
        caller: Option<&Caller>,
        info: &auth::Mailbox,
        multiple: bool,
    ) -> Result<Page> {
        let mut m = open(caller, info).await?;
        let mut page = Page::default();
        match self.name {
            "list_folders" => {
                page.folders = command!(&mut m, list_folders()).map_err(error)?;
                page.total = page.folders.len();
            }
            "count_emails" => {
                page.total =
                    command!(&mut m, count_emails(&self.folder, &self.filters)).map_err(error)?
            }
            _ => {
                let filters = self.page(multiple);
                (page.messages, page.total) =
                    command!(&mut m, search_emails(&self.folder, &self.text, &filters))
                        .map_err(|e| format!("failed to search emails: {}", error(e)))?;
            }
        }
        Ok(page)
    }
    pub async fn across(
        &self,
        caller: Option<&Caller>,
        owner: &str,
        boxes: &[auth::Mailbox],
    ) -> Result<String> {
        // Bounded parallelism, with every read owned by (and cancelled with) the request.
        let mut pages = Vec::with_capacity(boxes.len());
        let mut retained = 0usize;
        for chunk in boxes.chunks(2) {
            let first = self.one(caller, &chunk[0], boxes.len() > 1);
            if let Some(second) = chunk.get(1) {
                let (a, b) = Box::pin(task::both(first, self.one(caller, second, true))).await;
                pages.extend([a, b]);
            } else {
                pages.push(first.await);
            }
            for page in pages[pages.len() - chunk.len()..].iter().flatten() {
                retained += page
                    .messages
                    .iter()
                    .map(Email::metadata_bytes)
                    .sum::<usize>()
                    + page.folders.iter().map(String::capacity).sum::<usize>();
                if retained > 128 << 20 {
                    return Err("mailbox results exceed size limit".into());
                }
            }
        }
        self.merge(owner, boxes, pages)
    }
    fn merge(
        &self,
        owner: &str,
        boxes: &[auth::Mailbox],
        pages: Vec<Result<Page>>,
    ) -> Result<String> {
        if pages.iter().all(Result::is_err) {
            return Err(failure(
                self.name,
                pages
                    .into_iter()
                    .filter_map(Result::err)
                    .collect::<Vec<_>>()
                    .join("\n"),
            ));
        }
        let mut out = Doc::default();
        let mut rows = vec![];
        let mut errors = Doc::default();
        let mut messages = vec![];
        let mut total = 0;
        let mut partial = false;
        for (info, page) in boxes.iter().zip(pages) {
            let mut row = Doc::default();
            tag(&mut row, info);
            let page = page.unwrap_or_else(|e| {
                partial = true;
                errors.set(&info.address, &e);
                row.set("error", &e);
                Page::default()
            });
            total += page.total;
            number(&mut row, "count", page.total);
            if self.name == "list_folders" {
                row.set_strings("folders", &page.folders)
            }
            rows.push(row);
            for mut email in page.messages {
                email.mailbox.clone_from(&info.address);
                email.provider.clone_from(&info.provider);
                if email.folder.is_empty() {
                    email.folder.clone_from(&self.folder);
                }
                messages.push(email);
            }
        }
        if boxes.len() == 1 {
            tag(&mut out, &boxes[0]);
        }
        if self.name == "list_folders" {
            let primary = boxes.iter().position(|b| b.scope == owner).unwrap_or(0);
            out = rows[primary].clone();
            if boxes.len() > 1 {
                out.set_docs("mailboxes", &rows)
            }
        } else {
            out.set("folder", &self.folder);
            if self.name == "count_emails" {
                number(&mut out, "count", total);
                if boxes.len() > 1 {
                    out.set_docs("by_mailbox", &rows)
                }
                if self.filters.last_days > 0 {
                    number(&mut out, "last_days", self.filters.last_days as usize)
                }
                if self.filters.unread_only {
                    flag(&mut out, "unread_only", true)
                }
            } else {
                if boxes.len() > 1 {
                    messages.sort_by(imap::compare_email_date);
                    messages.drain(..self.filters.offset.min(messages.len()));
                    messages.truncate(self.filters.limit);
                }
                number(&mut out, "count", messages.len());
                number(&mut out, "total", total);
                if !self.text.is_empty() {
                    out.set("query", &self.text)
                }
                if partial {
                    out.set_raw("errors", &errors.json()).unwrap()
                }
                out.set_strings(
                    "mailboxes",
                    &boxes.iter().map(|b| b.address.clone()).collect::<Vec<_>>(),
                );
                let mut data = vec![b'['];
                for m in messages {
                    if data.len() > 1 {
                        data.push(b',')
                    }
                    m.write_json(&mut data);
                }
                data.push(b']');
                out.set_raw("emails", std::str::from_utf8(&data).unwrap())
                    .unwrap();
            }
        }
        Ok(out.json())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn query(name: &'static str, raw: &str) -> Query {
        Query::new(name, &Doc::parse(raw).unwrap()).unwrap()
    }
    #[test]
    fn dates_defaults_and_saturating_offsets() {
        let search = query("search_emails", "{}");
        assert_eq!(search.folder, "INBOX");
        assert_eq!((search.filters.last_days, search.filters.limit), (30, 50));
        assert_eq!(query("count_emails", "{}").filters.last_days, 0);
        let q = query(
            "search_emails",
            r#"{"offset":1e30,"unread_only":true,"since":"1970-01-01T04:00:00.123+04:00","before":"1970-01-03T00:00:00Z"}"#,
        );
        let f = q.page(true);
        assert_eq!((f.since, f.before, f.last_days), (Some(0), Some(172800), 0));
        assert!(f.unread_only);
        assert_eq!(f.limit, i64::MAX as usize);
        assert_eq!(f.offset, 0);
        for bad in [
            "2024-01-15",
            "2023-02-29T00:00:00Z",
            "2024-01-01T00:60:00Z",
            "2024-01-01T15:00:00+05",
            "∞",
        ] {
            assert!(date("before", bad).is_err());
        }
    }
    #[test]
    fn merge_pages_including_primary_partial_failure_and_ties() {
        let boxes = [
            ("g@test", "gmail", "owner-link"),
            ("p@test", "icloud", "owner"),
            ("off@test", "icloud", "owner-off"),
        ]
        .map(|(address, provider, scope)| auth::Mailbox {
            address: address.into(),
            provider: provider.into(),
            scope: scope.into(),
            id: String::new(),
        });
        let msg = |id: &str, day| Email {
            id: id.into(),
            date: Some(day),
            ..Default::default()
        };
        let pages = || {
            vec![
                Ok(Page {
                    total: 5,
                    messages: vec![msg("8", 1), msg("1", 1)],
                    folders: vec!["[Gmail]/Sent Mail".into()],
                }),
                Ok(Page {
                    total: 7,
                    messages: vec![msg("9", 2), msg("2", 1)],
                    folders: vec!["Sent Messages".into()],
                }),
                Err("connection revoked".into()),
            ]
        };
        let search = query(
            "search_emails",
            r#"{"folder":"all","query":"test query","offset":1,"limit":2}"#,
        );
        assert_eq!(search.page(true).limit, 3);
        let result = |q: Query| Doc::parse(&q.merge("owner", &boxes, pages()).unwrap()).unwrap();
        let page = result(search);
        assert_eq!(page.raw("total"), Some("12"));
        assert_eq!(page.raw("count"), Some("2"));
        assert_eq!(page.text("query"), "test query");
        let mail = Doc::array(page.raw("emails").unwrap()).unwrap();
        assert_eq!(
            (mail[0].text("id"), mail[1].text("id")),
            ("1".into(), "8".into())
        );
        assert_eq!(mail[0].text("mailbox"), "g@test");
        assert_eq!(mail[0].text("provider"), "gmail");
        assert_eq!(
            page.raw("errors"),
            Some(r#"{"off@test":"connection revoked"}"#)
        );
        let folders = result(query("list_folders", "{}"));
        assert_eq!(folders.text("mailbox"), "p@test");
        assert_eq!(folders.strings("folders").unwrap(), ["Sent Messages"]);
        let count = result(query(
            "count_emails",
            r#"{"unread_only":true,"last_days":2}"#,
        ));
        assert_eq!(count.raw("count"), Some("12"));
        let rows = Doc::array(count.raw("by_mailbox").unwrap()).unwrap();
        assert_eq!(rows[2].text("error"), "connection revoked");
        let q = query("list_folders", "{}");
        assert_eq!(
            q.merge("owner", &boxes[..1], vec![Err("offline".into())])
                .unwrap_err(),
            "failed to list folders: offline"
        );
    }
}
