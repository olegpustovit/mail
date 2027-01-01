use super::{
    Doc, Error, Pg, Result, Timestamp, Writer, cursor, identity, journal::insert_job, sql,
};

pub struct Device<'a> {
    pub endpoint: &'a str,
    pub session: &'a str,
    pub name: &'a str,
    pub zone: &'a str,
    pub encrypted: &'a [u8],
    pub now: Timestamp,
}

/// Only encrypted payloads cross the store boundary. The owner transaction
/// receipt must be checked *before* validating a retry's now-stale send time.
pub struct Send<'a> {
    pub id: &'a str,
    pub actor: &'a str,
    pub send_at: Timestamp,
    pub encrypted: &'a [u8],
}

pub enum Delivery {
    Sent,
    SentCopyFailed,
    RenamePending,
    Uncertain,
}
pub async fn finish_send(db: &mut Pg, id: &str, owner: &str, result: Delivery) -> Result<()> {
    let (state, problem) = match result {
        Delivery::Sent => ("sent", ""),
        Delivery::SentCopyFailed => (
            "sent",
            "Message sent; saving the Sent copy failed. Do not resend.",
        ),
        Delivery::RenamePending => ("pending", "Waiting for folder rename recovery."),
        Delivery::Uncertain => (
            "uncertain",
            "Delivery could not be confirmed. Check Sent before retrying.",
        ),
    };
    sql::finish_send(db, id, owner, state, problem).await?;
    Ok(())
}

pub async fn check_rename(db: &mut Pg, owner: &str, account: &str) -> Result<()> {
    let mut pending = false;
    sql::rename_pending(db, owner, account, |r| pending = r.pending).await?;
    if pending {
        return Err(Error::RenamePending);
    }
    Ok(())
}

impl Writer<'_> {
    pub async fn save_device(
        &mut self,
        db: &mut Pg,
        account: &str,
        d: Device<'_>,
    ) -> Result<(String, i64)> {
        let owner = self.owner;
        let id = identity(&[d.endpoint]);
        let mut count = 0;
        sql::device_count(db, owner, &id, |r| count = r.count).await?;
        if count >= 20 {
            return Err(Error::Invalid("too many devices"));
        }
        let mut seq = cursor(db, owner, account).await?;
        sql::device_cursor(db, &id, owner, account, |r| seq = r.seq).await?;
        sql::put_device(
            db,
            &id,
            owner,
            account,
            d.session,
            d.name,
            d.zone,
            d.encrypted,
            seq,
            d.now,
            "",
        )
        .await?;
        Ok((id, seq))
    }
    pub async fn receipt(
        &mut self,
        db: &mut Pg,
        account: &str,
        id: &str,
        mut row: impl FnMut(sql::Outbox<'_>),
    ) -> Result<bool> {
        let mut other = false;
        let count = sql::receipt(db, id, self.owner, |r| {
            if r.account == account {
                row(r)
            } else {
                other = true
            }
        })
        .await?;
        if other {
            return Err(Error::Invalid(
                "transaction belongs to a previously linked account",
            ));
        }
        Ok(count != 0)
    }
    pub async fn queue(
        &mut self,
        db: &mut Pg,
        account: &str,
        send: Send<'_>,
        mut row: impl FnMut(sql::Outbox<'_>),
    ) -> Result<()> {
        if self.receipt(db, account, send.id, &mut row).await? {
            return Ok(());
        }
        check_rename(db, self.owner, account).await?;
        sql::queue(
            db,
            send.id,
            self.owner,
            account,
            send.encrypted,
            send.send_at,
            send.actor,
        )
        .await?;
        if !self.receipt(db, account, send.id, row).await? {
            return Err(Error::Missing);
        }
        Ok(())
    }
    pub async fn restore<T: std::marker::Send + 'static>(
        &mut self,
        db: &mut Pg,
        account: &str,
        id: &str,
        decode: impl FnOnce(Vec<u8>) -> Result<T> + std::marker::Send + 'static,
    ) -> Result<T> {
        let mut bytes = None;
        sql::restorable(db, id, self.owner, account, |r| {
            bytes = r.payload.map(<[u8]>::to_vec);
        })
        .await?;
        let bytes = bytes.ok_or(Error::Missing)?;
        let message = mote::rt::blocking(move || decode(bytes))
            .await
            .map_err(|_| Error::Invalid("decode unavailable"))??;
        sql::restore(db, id, self.owner, account).await?;
        Ok(message)
    }
    /// A page of jobs commits before its checkpoint; repeats only hit ON CONFLICT.
    /// The callback evaluates stored rules and supplies the full ruleJobDoc with actionRows.
    pub async fn apply_page(
        &mut self,
        db: &mut Pg,
        account: &str,
        id: &str,
        mut matched_job: impl FnMut(Option<&str>, &Doc) -> Result<Option<Doc>>,
    ) -> Result<()> {
        let mut application = None;
        sql::application(db, id, |a| {
            if a.owner == self.owner {
                application = Some((
                    a.account.to_owned(),
                    a.rules.map(|v| v.0.to_owned()),
                    a.folder.to_owned(),
                    a.validity,
                    a.max_uid,
                    a.after.to_owned(),
                    a.scanned,
                    a.matched,
                    a.error.to_owned(),
                ))
            }
        })
        .await?;
        let Some((
            linked,
            rules,
            folder,
            validity,
            max_uid,
            mut after,
            mut scanned,
            mut matched,
            error,
        )) = application
        else {
            return Ok(());
        };
        if account != linked {
            sql::finish_application(db, id, "cancelled", "Linked account changed.").await?;
            return Ok(());
        }
        let mut pending = false;
        sql::rename_pending(db, self.owner, account, |r| pending = r.pending).await?;
        if pending {
            return Ok(());
        }
        let mut generation = 0;
        let mut failed = None;
        sql::folders(db, self.owner, account, |r| match Doc::parse(r.data.0) {
            Ok(f) if f.text("name") == folder => {
                generation = f
                    .raw("uidValidity")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or_default()
            }
            Err(e) => failed = Some(e),
            _ => (),
        })
        .await?;
        if let Some(e) = failed {
            return Err(e);
        }
        if generation != validity {
            sql::finish_application(
                db,
                id,
                "failed",
                "Inbox generation changed; run again after syncing.",
            )
            .await?;
            return Ok(());
        }
        let mut jobs = vec![];
        let start = after.clone();
        let mut result: Result<()> = Ok(());
        let count = sql::rule_page(db, self.owner, account, &folder, validity, &start, |r| {
            if result.is_err() {
                return;
            }
            result = (|| {
                let m = Doc::parse(r.data.0)?;
                after = m.text("key");
                if i64::from(m.text("id").parse::<u32>().unwrap_or_default()) <= max_uid {
                    scanned += 1;
                    if let Some(job) = matched_job(rules.as_deref(), &m)? {
                        jobs.push(job.json());
                        matched += 1;
                    }
                }
                Ok(())
            })();
        })
        .await?;
        result?;
        if !jobs.is_empty() {
            let mut tx = db.transaction().await?;
            for job in &jobs {
                insert_job(&mut tx, self.owner, account, job).await?;
            }
            tx.commit().await?;
        }
        let state = if count < 200 { "done" } else { "pending" };
        sql::advance_application(
            db,
            id,
            rules.as_deref(),
            &folder,
            validity,
            max_uid,
            &after,
            scanned,
            matched,
            state,
            &error,
        )
        .await?;
        Ok(())
    }
}

pub struct Arrival {
    pub seq: i64,
    pub key: String,
    pub at: Timestamp,
    pub message: bool,
}

/// On failure retain the last successful arrival cursor. Advance to reach
/// only after all arrivals in the returned window have been processed.
pub async fn push_window(
    db: &mut Pg,
    owner: &str,
    account: &str,
    after: i64,
) -> Result<(Vec<Arrival>, i64)> {
    let high = cursor(db, owner, account).await?;
    let mut last = after;
    let mut arrivals = vec![];
    let n = sql::push_window(db, owner, account, after, |r| {
        last = r.seq;
        if r.arrival && r.seq <= high && arrivals.len() < 30 {
            arrivals.push(Arrival {
                seq: r.seq,
                key: r.key.into(),
                at: r.at,
                message: r.message,
            });
        }
    })
    .await?;
    let reach = if arrivals.len() == 30 {
        arrivals[29].seq
    } else if n == 1000 {
        high.min(last)
    } else {
        high
    };
    Ok((arrivals, reach))
}
