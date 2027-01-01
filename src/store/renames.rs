use super::{Change, Doc, Error, Pg, Result, Writer, preferences, recover, sql};

#[derive(Clone)]
pub struct Rename {
    pub from: String,
    pub to: String,
    pub delimiter: String,
}
impl Rename {
    fn from_row(row: &sql::FolderOp<'_>) -> Self {
        Self {
            from: row.from_name.into(),
            to: row.to_name.into(),
            delimiter: row.delimiter.into(),
        }
    }
    pub fn path(&self, name: &str) -> String {
        if let Some(tail) = name.strip_prefix(&self.from)
            && (tail.is_empty()
                || (!self.delimiter.is_empty() && tail.starts_with(&self.delimiter)))
        {
            format!("{}{tail}", self.to)
        } else {
            name.into()
        }
    }
    fn rules(&self, raw: &str) -> Result<String> {
        if raw == "null" {
            return Ok(raw.into());
        }
        let mut rules = Doc::array(raw)?;
        for rule in &mut rules {
            if rule.text("action") == "move" {
                rule.set("target", &self.path(&rule.text("target")));
            }
            if let Some(actions) = rule.raw("actions") {
                rule.set_raw("actions", &self.rules(actions)?)?;
            }
        }
        Ok(format!(
            "[{}]",
            rules.iter().map(Doc::json).collect::<Vec<_>>().join(",")
        ))
    }
}

/// Generation checks apply only to new sends, not to already queued payloads.
pub async fn remap_sources(db: &mut Pg, owner: &str, account: &str, send: &mut Doc) -> Result<()> {
    let mut result: Result<()> = Ok(());
    sql::done_renames(db, owner, account, |op| {
        if result.is_err() {
            return;
        }
        result = (|| {
            let rename = Rename::from_row(&op);
            let generations = Doc::parse(op.generations.0)?;
            for (folder, validity) in [
                ("replyFolder", "replyValidity"),
                ("draftFolder", "draftValidity"),
            ] {
                let name = send.text(folder);
                if let Some(n) = send.raw(validity)
                    && n != "0"
                    && generations.raw(&name) == Some(n)
                {
                    send.set(folder, &rename.path(&name));
                }
            }
            Ok(())
        })();
    })
    .await?;
    result
}

impl Writer<'_> {
    /// Call after the IMAP generation checks. Rewrite one encrypted payload at a
    /// time under the same owner lock, retaining Go's compare-and-swap guard.
    pub async fn finish_rename(
        &mut self,
        db: &mut Pg,
        account: &str,
        id: &str,
        rewrite: impl Fn(&Rename, &[u8]) -> Result<Option<Vec<u8>>> + Copy + Send + 'static,
    ) -> Result<()> {
        let owner = self.owner;
        let mut op = None;
        sql::folder_op(db, id, owner, account, |r| {
            if r.state == "pending" {
                op = Some((
                    Rename::from_row(&r),
                    r.actor.to_owned(),
                    r.transaction.to_owned(),
                ));
            }
        })
        .await?;
        let (rename, actor, transaction) = op.ok_or(Error::Missing)?;
        sql::rewriting(db, id, owner, account).await?;
        let mut moves = vec![];
        sql::moves_for_rename(db, owner, account, |r| {
            let old = [r.from_folder, r.target, r.cur_folder, r.return_target];
            let paths = old.map(|p| rename.path(p));
            if paths != old {
                moves.push((r.id.to_owned(), paths));
            }
        })
        .await?;
        for (key, [from, target, current, back]) in moves {
            sql::rewrite_move(db, &key, owner, account, &from, &target, &current, &back).await?;
        }
        let mut jobs = vec![];
        sql::rules_for_rename(db, owner, account, |r| {
            jobs.push((
                r.id.to_owned(),
                rename.path(r.source_folder),
                rename.rules(r.actions.0),
            ))
        })
        .await?;
        for (key, folder, actions) in jobs {
            sql::rewrite_rule(db, &key, owner, account, &folder, &actions?).await?;
        }
        let mut apps = vec![];
        sql::applications_for_rename(db, owner, account, |r| {
            apps.push((
                r.id.to_owned(),
                rename.path(r.folder),
                r.rules.map(|v| rename.rules(v.0)).transpose(),
            ))
        })
        .await?;
        for (key, folder, rules) in apps {
            sql::rewrite_application(db, &key, &folder, rules?.as_deref()).await?;
        }
        let mut after = None;
        loop {
            let mut item = None;
            sql::payloads(db, owner, account, after.as_deref(), |r| {
                item = Some((r.id.to_owned(), r.payload.to_vec()))
            })
            .await?;
            let Some((key, payload)) = item else { break };
            let path = rename.clone();
            let (payload, next) = mote::rt::blocking(move || {
                let next = rewrite(&path, &payload);
                (payload, next)
            })
            .await
            .map_err(|_| Error::Invalid("rename rewrite unavailable"))?;
            if let Some(next) = next? {
                sql::rewrite_payload(db, &key, owner, account, &payload, &next).await?;
            }
            after = Some(key);
        }
        recover(db, owner).await?;
        let mut prefs = preferences(db, owner).await?;
        prefs.set_raw("rules", &rename.rules(prefs.raw("rules").unwrap_or("[]"))?)?;
        let mut event = Doc::default();
        event.set("from", &rename.from);
        event.set("to", &rename.to);
        event.set("delimiter", &rename.delimiter);
        self.commit(
            db,
            account,
            &actor,
            &transaction,
            &mut [
                Change::put("rename", id, event),
                Change::put("pref", owner, prefs),
            ],
        )
        .await?;
        sql::finish_rename(db, id, owner, account, "done").await?;
        Ok(())
    }
}
