//! Go hashes the struct JSON, not the jsonb representation. Preserve the
//! field order, empty scalar defaults and omission rules when building IDs.
use super::{Doc, Result, doc::go_json, identity, preferences::array};

fn objects(values: impl Iterator<Item = String>) -> String {
    format!("[{}]", values.collect::<Vec<_>>().join(","))
}
fn condition(d: &Doc) -> String {
    d.ordered(["field", "match", "value"].into_iter())
}
fn action(d: &Doc) -> Doc {
    let mut a = Doc::default();
    a.set("action", &d.text("action"));
    let target = d.text("target");
    if !target.is_empty() {
        a.set("target", &target);
    }
    a
}
pub(super) fn canonical(rule: &Doc) -> Result<String> {
    let mut d = Doc::default();
    for key in ["id", "field", "match", "value", "action", "target"] {
        d.set(key, &rule.text(key));
    }
    d.set_raw("enabled", rule.raw("enabled").unwrap_or("false"))?;
    let conditions = array(rule, "conditions")?;
    if !conditions.is_empty() {
        d.set_raw("conditions", &objects(conditions.iter().map(condition)))?;
    }
    let actions = array(rule, "actions")?;
    if !actions.is_empty() {
        d.set_docs("actions", &actions.iter().map(action).collect::<Vec<_>>());
    }
    Ok(d.ordered(
        "id field match value action target enabled conditions actions".split_whitespace(),
    ))
}
pub fn rule_digest(rules: &[Doc]) -> Result<String> {
    let values = rules.iter().map(canonical).collect::<Result<Vec<_>>>()?;
    Ok(identity(&[&go_json(&objects(values.into_iter()))]))
}
fn parts(rule: &Doc, key: &str) -> Result<Vec<Doc>> {
    let mut parts = array(rule, key)?;
    if parts.is_empty() {
        parts.push(rule.clone());
    }
    Ok(parts)
}
fn condition_hash(rule: &Doc) -> Result<String> {
    Ok(identity(&[&go_json(&objects(
        parts(rule, "conditions")?.iter().map(condition),
    ))]))
}

/// The address callback returns a parsed mailbox, or the trimmed input on failure.
pub fn matches_rule(rule: &Doc, m: &Doc, address: impl Fn(&str) -> String) -> Result<bool> {
    for c in parts(rule, "conditions")? {
        let values = match c.text("field").as_str() {
            "from" => vec![address(&m.text("from"))],
            "to" => m.strings("to")?.iter().map(|s| address(s)).collect(),
            "subject" => vec![m.text("subject")],
            "list-id" => {
                let list = m.text("listId");
                let id = list.rsplit('<').next().unwrap();
                vec![id.strip_suffix('>').unwrap_or(id).trim().to_owned()]
            }
            _ => return Ok(false),
        };
        let want = c.text("value").to_lowercase();
        let how = c.text("match");
        if !values.into_iter().any(|v| {
            let v = v.to_lowercase();
            match how.as_str() {
                "equals" => v == want,
                "contains" => v.contains(&want),
                "ends" => v.ends_with(&want),
                _ => false,
            }
        }) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn action_enabled(rules: &[Doc], a: &Doc) -> Result<bool> {
    for rule in rules {
        if rule.raw("enabled") != Some("true")
            || rule.text("id") != a.text("rule_id")
            || condition_hash(rule)? != a.text("condition_hash")
        {
            continue;
        }
        let Ok(index) = a.raw("index").unwrap_or("0").parse::<usize>() else {
            return Ok(false);
        };
        return Ok(parts(rule, "actions")?.get(index).is_some_and(|current| {
            current.text("action") == a.text("action") && current.text("target") == a.text("target")
        }));
    }
    Ok(false)
}

/// Build the durable actionRows, including private idempotency metadata. Header
/// changes run at the original UID before the last matching move or archive.
pub fn rule_job(
    rules: &[Doc],
    m: &Doc,
    now: &str,
    address: impl Fn(&str) -> String,
) -> Result<Option<Doc>> {
    let mut actions = vec![];
    let mut destination = None;
    for rule in rules {
        if rule.raw("enabled") != Some("true") || !matches_rule(rule, m, &address)? {
            continue;
        }
        let id = rule.text("id");
        let digest = rule_digest(std::slice::from_ref(rule))?;
        let hash = condition_hash(rule)?;
        for (i, current) in parts(rule, "actions")?.iter().enumerate() {
            let kind = current.text("action");
            let submitted = m.text("autoSubmitted");
            if kind == "forward"
                && !submitted.is_empty()
                && !submitted.trim().eq_ignore_ascii_case("no")
            {
                continue;
            }
            let mut a = action(current);
            a.set("key", &identity(&[&id, &digest, &i.to_string()]));
            a.set("rule_id", &id);
            a.set("condition_hash", &hash);
            if i != 0 {
                a.set_raw("index", &i.to_string())?;
            }
            if matches!(kind.as_str(), "move" | "archive") {
                destination = Some(a)
            } else {
                actions.push(a)
            }
        }
    }
    actions.extend(destination);
    if actions.is_empty() {
        return Ok(None);
    }
    let mut source = Doc::default();
    source.set("folder", &m.text("folder"));
    source.set("id", &m.text("id"));
    source.set_raw("validity", m.raw("uidValidity").unwrap_or("0"))?;
    let owner = m.text("_owner");
    let account = m.text("_account");
    let key = m.text("key");
    let mut job = Doc::default();
    job.set(
        "id",
        &identity(&[&owner, &account, "rule", &key, &rule_digest(rules)?]),
    );
    job.set("_owner", &owner);
    job.set("_account", &account);
    job.set("_sourceKey", &key);
    job.set("subject", &m.text("subject"));
    job.set_raw("source", &source.json())?;
    job.set_docs("actions", &actions);
    job.set("state", "pending");
    job.set("created", now);
    job.set("_nextAttempt", now);
    job.set_raw("step", "0")?;
    job.set_raw("_attempts", "0")?;
    job.set_raw("_expires", "null")?;
    Ok(Some(job))
}
