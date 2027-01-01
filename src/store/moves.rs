use super::{Change, Doc, Error, Pg, Result, Timestamp, Writer, message_key, sql};
use std::collections::HashMap;

struct Decoration {
    target: String,
    actor: String,
    transaction: String,
    snooze: bool,
    until: Option<Timestamp>,
    error: String,
}

/// Bind exact UID generations first, then provider move markers. Later jobs
/// replace earlier matches at a location, even when the UID changed en route.
pub async fn decorate_moves(
    db: &mut Pg,
    owner: &str,
    account: &str,
    mail: &mut [Doc],
) -> Result<()> {
    if mail.is_empty() {
        return Ok(());
    }
    let mut folders = vec![];
    let mut uids = vec![];
    let mut generations = vec![];
    let mut flags = vec![];
    for m in mail.iter() {
        folders.push(m.text("folder"));
        uids.push(m.text("id"));
        generations.push(
            m.raw("uidValidity")
                .and_then(|v| v.parse().ok())
                .ok_or(Error::Invalid("invalid UID validity"))?,
        );
        flags.push(m.strings("flags")?);
    }
    let markers: Vec<_> = flags
        .iter()
        .flatten()
        .filter(|v| v.to_ascii_lowercase().starts_with("$terminalmail_"))
        .map(String::as_str)
        .collect();
    let mut by_key = HashMap::new();
    let mut by_marker = HashMap::new();
    let mut jobs = vec![];
    sql::decorations(
        db,
        owner,
        account,
        &folders.iter().map(String::as_str).collect::<Vec<_>>(),
        &uids.iter().map(String::as_str).collect::<Vec<_>>(),
        &generations,
        &markers,
        |r| {
            if !r.cur_uid.is_empty() {
                by_key.insert(
                    message_key(
                        owner,
                        account,
                        r.cur_folder,
                        r.cur_validity as u32,
                        r.cur_uid,
                    ),
                    jobs.len(),
                );
            }
            by_marker.insert(r.marker.to_owned(), jobs.len());
            jobs.push(Decoration {
                target: r.target.into(),
                actor: r.actor.into(),
                transaction: r.transaction.into(),
                snooze: r.kind == "snooze",
                until: r.until,
                error: r.error.into(),
            });
        },
    )
    .await?;
    for (i, d) in mail.iter_mut().enumerate() {
        let index = by_key.get(&d.text("key")).or_else(|| {
            flags[i]
                .iter()
                .filter_map(|s| by_marker.get(s))
                .find(|&&n| jobs[n].target == folders[i])
        });
        if let Some(&n) = index {
            let job = &jobs[n];
            if job.snooze {
                snooze(d, job.until, &job.error)?;
            } else {
                d.remove("snoozed");
            }
            d.set("moveTransaction", &job.transaction);
            if job.actor.is_empty() {
                d.remove("moveActor");
            } else {
                d.set("moveActor", &job.actor);
            }
        }
    }
    Ok(())
}
fn snooze(d: &mut Doc, until: Option<Timestamp>, error: &str) -> Result<()> {
    d.set_raw("snoozed", "true")?;
    if let Some(until) = until {
        let mut buf = vec![];
        until.write_json(&mut buf);
        d.set_raw("snoozeUntil", std::str::from_utf8(&buf).unwrap())?;
    } else {
        d.remove("snoozeUntil");
    }
    if error.is_empty() {
        d.remove("snoozeError");
    } else {
        d.set("snoozeError", error);
    }
    Ok(())
}
impl Writer<'_> {
    pub async fn update_snooze(
        &mut self,
        db: &mut Pg,
        account: &str,
        key: &str,
        until: Option<Timestamp>,
        actor: &str,
        tx_id: &str,
    ) -> Result<()> {
        let mut metadata = Err(Error::Missing);
        sql::message(db, self.owner, account, key, |r| metadata = r.metadata()).await?;
        let mut metadata = metadata?;
        snooze(&mut metadata, until, "")?;
        self.commit(
            db,
            account,
            actor,
            tx_id,
            &mut [Change::put("msg", key, metadata)],
        )
        .await?;
        Ok(())
    }
    pub async fn snooze_failed(&mut self, db: &mut Pg, account: &str, marker: &str) -> Result<()> {
        let mut rows = vec![];
        sql::with_flag(db, self.owner, account, marker, |r| rows.push(r.metadata())).await?;
        let mut changes = vec![];
        for row in rows {
            let mut d = row?;
            if d.text("snoozeError").is_empty() {
                d.set("snoozeError","RETURN: PAUSED // The message or mailbox changed. Use RETURN to choose the current message, or reschedule it.");
                changes.push(Change::put("msg", d.text("key"), d));
            }
        }
        self.commit(db, account, "system", "", &mut changes).await?;
        Ok(())
    }
}
impl sql::Message<'_> {
    pub fn metadata(&self) -> Result<Doc> {
        let mut d = Doc::parse(self.data.0)?;
        if self.body_cached {
            d.set_raw("_bodyCached", "true")?;
        } else {
            d.remove("_bodyCached");
        }
        Ok(d)
    }
}
