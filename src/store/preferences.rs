use super::{Change, Doc, Error, Pg, Result, Writer, recover, sql};
use std::collections::HashSet;

pub async fn preferences(db: &mut Pg, owner: &str) -> Result<Doc> {
    let mut value = Err(Error::Missing);
    sql::preferences(db, owner, |r| value = Doc::parse(r.data.0)).await?;
    value
}

impl Writer<'_> {
    /// Email syntax belongs to the MIME parser: accept only a bare, unchanged address.
    pub async fn patch_preferences(
        &mut self,
        db: &mut Pg,
        account: &str,
        patch: &Doc,
        address: impl Fn(&str) -> bool,
    ) -> Result<i64> {
        recover(db, self.owner).await?;
        let mut p = preferences(db, self.owner).await?;
        for (key, value) in patch.fields() {
            let known = p
                .fields()
                .find(|(k, _)| k.eq_ignore_ascii_case(key))
                .map(|(k, _)| k.to_owned())
                .ok_or(Error::Invalid("unknown preference"))?;
            if known == "keymap" && value != "null" {
                let mut keys = object(&p, "keymap")?;
                for (name, binding) in Doc::parse(value)?.fields() {
                    keys.set_raw(name, binding)?;
                }
                p.set_raw("keymap", &keys.json())?;
            } else if value != "null"
                || matches!(
                    known.as_str(),
                    "allowedSenders" | "vip" | "identities" | "rules" | "keymap"
                )
            {
                p.set_raw(&known, value)?;
            }
        }
        self.save_preferences(db, account, p, address).await
    }

    pub async fn save_preferences(
        &mut self,
        db: &mut Pg,
        account: &str,
        mut p: Doc,
        address: impl Fn(&str) -> bool,
    ) -> Result<i64> {
        // PUT replaces the struct: missing map/slice fields are nil, not defaults.
        for k in ["keymap", "allowedSenders", "vip", "identities", "rules"] {
            if p.raw(k).is_none() {
                p.set_raw(k, "null")?;
            }
        }
        for k in ["stripTracking", "signal", "quietHours"] {
            if matches!(p.raw(k), None | Some("null")) {
                p.set_raw(k, "false")?;
            }
        }
        validate_preferences(&p, address)?;
        if p.raw("rules") != Some("null") {
            let rules = array(&p, "rules")?
                .iter()
                .map(super::rules::canonical)
                .collect::<Result<Vec<_>>>()?;
            p.set_raw("rules", &format!("[{}]", rules.join(",")))?;
        }
        if p.raw("identities") != Some("null") {
            let mut ids = array(&p, "identities")?;
            for id in &mut ids {
                for key in ["name", "signature"] {
                    if id.raw(key).is_none() {
                        id.set(key, "");
                    }
                }
            }
            p.set_docs("identities", &ids);
        }
        self.commit(
            db,
            account,
            "web",
            "",
            &mut [Change::put("pref", self.owner, p)],
        )
        .await
    }
}

fn object(d: &Doc, key: &str) -> Result<Doc> {
    match d.raw(key) {
        None | Some("null") => Ok(Doc::default()),
        Some(s) => Doc::parse(s),
    }
}
pub(super) fn array(d: &Doc, key: &str) -> Result<Vec<Doc>> {
    match d.raw(key) {
        None | Some("null") => Ok(vec![]),
        Some(s) => Doc::array(s),
    }
}
fn clock(s: &str) -> bool {
    s.len() == 5
        && s.as_bytes()[2] == b':'
        && s.bytes()
            .enumerate()
            .all(|(i, b)| i == 2 || b.is_ascii_digit())
        && &s[..2] < "24"
        && &s[3..] < "60"
}
fn invalid_text(s: &str) -> bool {
    s.len() > 1000 || s.contains(['\n', '\r', '\0'])
}
fn check_fields(doc: &Doc, strings: &str, others: &[&str]) -> Result<()> {
    for (name, v) in doc.fields() {
        if !others.contains(&name)
            && !(strings.split_whitespace().any(|k| k == name) && v.starts_with('"'))
        {
            return Err(Error::Invalid("invalid preference value"));
        }
    }
    Ok(())
}

pub fn validate_preferences(p: &Doc, address: impl Fn(&str) -> bool) -> Result<()> {
    check_fields(
        p,
        "theme density readingFont motion keyPreset notifications remoteContent quietStart quietEnd",
        &[
            "signal",
            "keymap",
            "quietHours",
            "undoSeconds",
            "allowedSenders",
            "stripTracking",
            "vip",
            "identities",
            "rules",
        ],
    )?;
    for (k, choices) in [
        ("theme", "system light dark"),
        ("density", "compact default comfy"),
        ("readingFont", "sans mono"),
        ("motion", "system full reduced"),
        ("keyPreset", "gmail apple custom"),
        ("notifications", "all vip none"),
        ("remoteContent", "block proxy original"),
    ] {
        let value = p.text(k);
        if !choices.split_whitespace().any(|s| s == value) {
            return Err(Error::Invalid("invalid preference value"));
        }
    }
    for k in ["stripTracking", "signal", "quietHours"] {
        if !matches!(p.raw(k), Some("true" | "false")) {
            return Err(Error::Invalid("invalid preference value"));
        }
    }
    if !matches!(p.raw("undoSeconds"), Some("5" | "10" | "20" | "30")) {
        return Err(Error::Invalid("invalid undo duration"));
    }
    if !clock(&p.text("quietStart")) || !clock(&p.text("quietEnd")) {
        return Err(Error::Invalid("invalid quiet hours"));
    }
    let vip = p.strings("vip")?;
    let allowed = p.strings("allowedSenders")?;
    let identities = array(p, "identities")?;
    let rules = array(p, "rules")?;
    let keys = object(p, "keymap")?;
    if vip.len() > 1000
        || allowed.len() > 1000
        || identities.len() > 30
        || rules.len() > 100
        || keys.fields().count() > 100
    {
        return Err(Error::Invalid("too many preferences"));
    }
    for addr in vip.iter().chain(&allowed) {
        if !address(addr) {
            return Err(Error::Invalid("invalid sender address"));
        }
    }
    let mut seen = HashSet::new();
    for d in identities {
        check_fields(&d, "address name signature", &[])?;
        let name = d.text("name");
        let email = d.text("address");
        if !address(&email)
            || d.text("signature").len() > 10000
            || name.len() > 100
            || invalid_text(&name)
            || !seen.insert(email.to_lowercase())
        {
            return Err(Error::Invalid("invalid identity"));
        }
    }
    seen.clear();
    for rule in rules {
        validate_rule(&rule, &address)?;
        if !seen.insert(rule.text("id")) {
            return Err(Error::Invalid("duplicate rule ID"));
        }
    }
    for (action, _) in keys.fields() {
        let key = keys.text(action);
        if action.len() > 40 || key.len() > 40 || key.is_empty() {
            return Err(Error::Invalid("invalid key binding"));
        }
    }
    Ok(())
}

pub fn validate_rule(rule: &Doc, address: impl Fn(&str) -> bool) -> Result<()> {
    check_fields(
        rule,
        "id field match value action target",
        &["conditions", "actions", "enabled"],
    )?;
    let id = rule.text("id");
    let conditions = array(rule, "conditions")?;
    let actions = array(rule, "actions")?;
    if id.is_empty()
        || id.len() > 100
        || actions.len() > 8
        || conditions.len() > 8
        || !matches!(rule.raw("enabled"), None | Some("true" | "false"))
    {
        return Err(Error::Invalid("invalid rule"));
    }
    for c in &conditions {
        check_fields(c, "field match value", &[])?;
    }
    for a in &actions {
        check_fields(a, "action target", &[])?;
    }
    for c in conditions
        .iter()
        .chain(conditions.is_empty().then_some(rule))
    {
        let value = c.text("value");
        if !matches!(
            c.text("field").as_str(),
            "from" | "to" | "subject" | "list-id"
        ) || !matches!(c.text("match").as_str(), "contains" | "equals" | "ends")
            || invalid_text(&value)
            || value.trim().is_empty()
        {
            return Err(Error::Invalid("invalid rule condition"));
        }
    }
    let mut moves = 0;
    for a in actions.iter().chain(actions.is_empty().then_some(rule)) {
        let target = a.text("target");
        if invalid_text(&target) {
            return Err(Error::Invalid("invalid rule target"));
        }
        match a.text("action").as_str() {
            "move" if target.is_empty() => {
                return Err(Error::Invalid("choose a destination folder"));
            }
            "move" | "archive" => moves += 1,
            "flag"
                if !matches!(
                    target.as_str(),
                    "red" | "orange" | "yellow" | "green" | "blue" | "purple" | "gray"
                ) =>
            {
                return Err(Error::Invalid("choose a flag color"));
            }
            "forward" if !address(&target) => {
                return Err(Error::Invalid("invalid forwarding address"));
            }
            "read" | "flag" | "forward" => (),
            _ => return Err(Error::Invalid("invalid rule action")),
        }
    }
    if moves > 1 {
        return Err(Error::Invalid("a rule may have one destination"));
    }
    Ok(())
}
