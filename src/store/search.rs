use super::{Error, Pg, Result, preferences, sql};

fn literal(value: &str) -> String {
    let mut out = String::new();
    for c in value.chars() {
        if r"\.+*?()|[]{}^$".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}
fn date(value: &str) -> bool {
    if value.len() != 10
        || !value.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 4 | 7) {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
    {
        return false;
    }
    let year = value[..4].parse::<u32>().unwrap();
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let max = match &value[5..7] {
        "02" => 28 + u32::from(leap),
        "04" | "06" | "09" | "11" => 30,
        "01" | "03" | "05" | "07" | "08" | "10" | "12" => 31,
        _ => return false,
    };
    (1..=max).contains(&value[8..].parse().unwrap())
}
fn conditions(query: &str) -> Result<Vec<(String, String)>> {
    let mut out = vec![];
    let mut quoted = false;
    for token in query
        .split(|c: char| {
            if c == '"' {
                quoted = !quoted
            };
            !quoted && c.is_ascii_whitespace()
        })
        .filter(|s| !s.is_empty())
    {
        let (key, value) = token.split_once(':').unwrap_or(("", token));
        let value = value.trim_matches('"');
        let key_lower = key.to_lowercase();
        let kind = match key_lower.as_str() {
            "from" | "subject" | "to" | "in" => key_lower.as_str(),
            "is" if matches!(value, "unread" | "read" | "flagged") => value,
            "is" => return Err(Error::Invalid("unknown is: search filter")),
            "has" if value == "attachment" => value,
            "has" => return Err(Error::Invalid("unknown has: search filter")),
            "before" | "after" => {
                if !date(value) {
                    return Err(Error::Invalid("search dates must use YYYY-MM-DD"));
                }
                if key == "before" { "before" } else { "after" }
            }
            _ => "any",
        };
        out.push((kind.to_owned(), literal(value)));
    }
    Ok(out)
}

pub struct Search<'a> {
    pub folder: &'a str,
    pub query: &'a str,
    pub offset: i64,
    pub limit: i64,
    /// Counting reads every match, so ask only when the folder's own total does not answer.
    pub count: bool,
}

pub async fn mirror_search(
    db: &mut Pg,
    owner: &str,
    account: &str,
    search: Search<'_>,
    row: impl FnMut(sql::Message<'_>),
) -> Result<i64> {
    let mut vip = None;
    let mut filters = vec![];
    let folder = match search.folder {
        "flagged" => {
            filters.push(("flagged".into(), String::new()));
            None
        }
        "vip" => {
            let addresses = preferences(db, owner).await?.strings("vip")?;
            if addresses.is_empty() {
                return Ok(0);
            }
            vip = Some(
                addresses
                    .iter()
                    .map(|s| format!("(^|<){}>?$", literal(s)))
                    .collect::<Vec<_>>(),
            );
            None
        }
        "" | "*" => None,
        name => Some(name),
    };
    filters.extend(conditions(search.query)?);
    let (keys, patterns): (Vec<_>, Vec<_>) = filters
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .unzip();
    let addresses = vip
        .as_ref()
        .map(|v| v.iter().map(String::as_str).collect::<Vec<_>>());
    let mut total = 0;
    if search.count {
        sql::mirror_count(
            db,
            owner,
            account,
            folder,
            addresses.as_deref(),
            &keys,
            &patterns,
            |r| total = r.total,
        )
        .await?;
    }
    sql::mirror_page(
        db,
        owner,
        account,
        folder,
        addresses.as_deref(),
        &keys,
        &patterns,
        search.offset,
        search.limit,
        row,
    )
    .await?;
    Ok(total)
}
