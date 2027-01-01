use super::*;
use super::{
    moves::valid_folder,
    outbox::{now, open, stamp},
};
use store::sql;

struct Op {
    id: String,
    owner: String,
    account: String,
    actor: String,
    from: String,
    to: String,
    state: String,
    validity: u32,
}
impl From<sql::FolderOp<'_>> for Op {
    fn from(r: sql::FolderOp<'_>) -> Self {
        Self {
            id: r.id.into(),
            owner: r.owner.into(),
            account: r.account.into(),
            actor: r.actor.into(),
            from: r.from_name.into(),
            to: r.to_name.into(),
            state: r.state.into(),
            validity: r.validity as u32,
        }
    }
}
impl Op {
    async fn reconcile(&self, mail: &mut imap::Client<impl mote::client::Wire>) -> Result<()> {
        // A cancellation or a completed retry can win the command slot first.
        let mut pending = false;
        sql::folder_op(
            &mut *pg::get().await?,
            &self.id,
            &self.owner,
            &self.account,
            |r| {
                pending = r.state == "pending";
            },
        )
        .await?;
        if !pending {
            return Err(Error::Invalid("rename account or state changed"));
        }
        let names = mail.list_folders().await?;
        match (names.contains(&self.from), names.contains(&self.to)) {
            (true, false) => {
                if mail.uid_validity(&self.from).await? != self.validity {
                    return Err(imap::Error::LocationChanged.into());
                }
                mail.rename_folder(&self.from, &self.to).await?;
            }
            // Lost the RENAME response or restarted after it. Verify the destination below.
            (false, true) => (),
            _ => return Err(imap::Error::LocationChanged.into()),
        }
        if mail.uid_validity(&self.to).await? != self.validity {
            return Err(imap::Error::LocationChanged.into());
        }
        Ok(())
    }
    async fn apply(&self, c: &mut Connection, key: &[u8; 32]) -> Result<()> {
        if self.state == "done" {
            return Ok(());
        }
        if self.state != "pending" || c.address != self.account {
            return Err(Error::Invalid("rename account or state changed"));
        }
        self.reconcile(&mut c.mail).await?;
        let key = *key;
        store::write(&self.owner)
            .await
            .finish_rename(
                &mut *pg::get().await?,
                &self.account,
                &self.id,
                move |rename, bytes| rewrite(rename, &key, bytes),
            )
            .await?;
        Ok(())
    }
}
fn rewrite(rename: &store::Rename, key: &[u8; 32], bytes: &[u8]) -> store::Result<Option<Vec<u8>>> {
    let mut d = open(key, bytes.to_owned())?;
    let mut changed = false;
    for field in ["replyFolder", "draftFolder"] {
        let old = d.text(field);
        let name = rename.path(&old);
        if old != name {
            changed = true;
            d.set(field, &name);
        }
    }
    Ok(changed.then(|| auth::seal(key, b"", d.json().as_bytes())))
}
impl Mailbox {
    pub async fn rename_folder(&self, from: &str, to: &str) -> Result<()> {
        if !valid_folder(from)
            || !valid_folder(to)
            || from == to
            || from.eq_ignore_ascii_case("INBOX")
        {
            return Err(Error::Invalid("invalid mailbox rename"));
        }
        let transaction = if self.tx_id.is_empty() {
            auth::random()
        } else {
            self.tx_id.clone()
        };
        self.change(&[], true, async |c| {
            let id = store::identity(&[&self.owner, &self.account, &transaction]);
            let mut existing = None;
            sql::folder_op(
                &mut *pg::get().await?,
                &id,
                &self.owner,
                &self.account,
                |r| existing = Some(Op::from(r)),
            )
            .await?;
            let op = if let Some(op) = existing {
                op
            } else {
                let mut delimiter = None;
                for folder in self.s.folders(&self.owner, &self.account).await? {
                    let name = folder.text("name");
                    let delim = folder.text("delimiter");
                    if (name == from
                        || (!delim.is_empty()
                            && name
                                .strip_prefix(from)
                                .is_some_and(|tail| tail.starts_with(&delim))))
                        && !folder.text("role").is_empty()
                    {
                        return Err(Error::Invalid("system mailboxes cannot be renamed"));
                    }
                    if name == from {
                        delimiter = Some(delim)
                    }
                }
                let delimiter = delimiter.ok_or(Error::Invalid("source mailbox missing"))?;
                if !delimiter.is_empty()
                    && to
                        .strip_prefix(from)
                        .is_some_and(|tail| tail.starts_with(&delimiter))
                {
                    return Err(Error::Invalid("mailbox cannot become its own child"));
                }
                store::check_rename(&mut *pg::get().await?, &self.owner, &self.account).await?;
                let validity = c.mail.uid_validity(from).await?;
                let time = now();
                let rename = store::Rename {
                    from: from.into(),
                    to: to.into(),
                    delimiter,
                };
                let mut generations = Doc::default();
                generations.set_raw(from, &validity.to_string())?;
                for name in c.mail.list_folders().await? {
                    if name != from && rename.path(&name) != name {
                        generations
                            .set_raw(&name, &c.mail.uid_validity(&name).await?.to_string())?;
                    }
                }
                sql::insert_rename(
                    &mut *pg::get().await?,
                    &id,
                    &self.owner,
                    &self.account,
                    &self.actor,
                    &transaction,
                    from,
                    to,
                    &rename.delimiter,
                    &generations.json(),
                    validity.into(),
                    "pending",
                    time,
                    time,
                    None,
                    false,
                    "",
                )
                .await?;
                Op {
                    id,
                    owner: self.owner.clone(),
                    account: self.account.clone(),
                    actor: self.actor.clone(),
                    from: from.into(),
                    to: to.into(),
                    state: "pending".into(),
                    validity,
                }
            };
            if op.from != from || op.to != to {
                return Err(Error::Invalid("transaction belongs to another rename"));
            }
            op.apply(c, self.s.key()).await
        })
        .await
    }
}
impl Service {
    pub async fn rename_operations(&self, owner: &str) -> Result<Vec<Doc>> {
        let account = self.account(owner).await?;
        let mut out = vec![];
        sql::pending_renames(&mut *pg::get().await?, owner, &account, |r| {
            let mut d = Doc::default();
            d.set("id", r.id);
            d.set("from", r.from_name);
            d.set("to", r.to_name);
            d.set("delimiter", r.delimiter);
            d.set("created", &stamp(r.created));
            if !r.error.is_empty() {
                d.set("error", r.error)
            }
            d.set_raw(
                "referencesUpdated",
                if r.references_updated {
                    "true"
                } else {
                    "false"
                },
            )
            .unwrap();
            out.push(d);
        })
        .await?;
        Ok(out)
    }
    pub async fn retry_rename(&self, owner: &str, id: &str) -> Result<()> {
        let account = self.account(owner).await?;
        sql::retry_rename(&mut *pg::get().await?, id, owner, &account).await?;
        self.wake_jobs();
        Ok(())
    }
    pub async fn cancel_rename(&self, owner: &str, id: &str) -> Result<()> {
        let mailbox = self.mailbox(owner, "web").await?;
        mailbox
            .change(&[], true, async |c| {
                let mut item = None;
                sql::cancellable(&mut *pg::get().await?, id, owner, &mailbox.account, |r| {
                    item = Some(Op::from(r))
                })
                .await?;
                let op = item.ok_or(Error::Invalid(
                    "rename already applied; retry recovery instead",
                ))?;
                if c.mail.uid_validity(&op.from).await? != op.validity {
                    return Err(imap::Error::LocationChanged.into());
                }
                if sql::cancel_rename(&mut *pg::get().await?, id, owner, &mailbox.account, |_| {})
                    .await?
                    != 1
                {
                    return Err(Error::Invalid("rename already changed"));
                }
                Ok(())
            })
            .await
    }
    pub(super) async fn run_rename(&self) -> Result<()> {
        let mut job = None;
        sql::due_rename(&mut *pg::get().await?, |r| job = Some(Op::from(r))).await?;
        let Some(op) = job else { return Ok(()) };
        let result = self
            .owner_work(&op.owner, async {
                let mailbox = self.mailbox(&op.owner, &op.actor).await?;
                if mailbox.account != op.account {
                    sql::finish_rename(
                        &mut *pg::get().await?,
                        &op.id,
                        &op.owner,
                        &op.account,
                        "cancelled",
                    )
                    .await?;
                    return Ok(());
                }
                mailbox
                    .change(&[], true, async |c| op.apply(c, self.key()).await)
                    .await
            })
            .await;
        match &result {
            Err(Error::AccessPaused) => {
                sql::pause_folder_ops(&mut *pg::get().await?, &op.id, &op.owner).await?;
                return Ok(());
            }
            Err(e) => sql::rename_failed(&mut *pg::get().await?, &op.id, &e.to_string()).await?,
            Ok(()) => (),
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::super::moves::tests::peer;
    use super::*;
    #[test]
    fn lost_rename_reconciles_destination_generation_only() {
        pg::test::run(async |schema| {
            pg::configure(schema.url().to_owned().leak(), 2);
            let mut db = schema.connect().await?;
            pg::migrate(&mut db, crate::db::MIGRATIONS).await?;
            sql::insert_rename(
                &mut db,
                "op",
                "o",
                "a",
                "web",
                "tx",
                "Clients",
                "Work",
                "/",
                "{}",
                7,
                "pending",
                Timestamp(0),
                Timestamp(0),
                None,
                false,
                "",
            )
            .await?;
            let mut op = None;
            sql::due_rename(&mut db, |r| op = Some(Op::from(r))).await?;
            let op = op.unwrap();
            let (mut mail, log) = peer(&[
                "* LIST () \"/\" Clients\r\n",
                "* STATUS Clients (UIDVALIDITY 7)\r\n",
            ])
            .await;
            assert!(op.reconcile(&mut mail).await.is_err());
            assert!(log.borrow().contains("RENAME"));
            let dest = "* LIST () \"/\" Work\r\n";
            let (mut mail, _) = peer(&[dest, "* STATUS Work (UIDVALIDITY 9)\r\n"]).await;
            assert!(matches!(
                op.reconcile(&mut mail).await,
                Err(Error::Imap(imap::Error::LocationChanged))
            ));
            let (mut mail, log) = peer(&[dest, "* STATUS Work (UIDVALIDITY 7)\r\n"]).await;
            op.reconcile(&mut mail).await.unwrap();
            assert!(!log.borrow().contains("RENAME"));
            let key = [8; 32];
            let raw = br#"{"replyFolder":"Clients/Child","draftFolder":"ClientsOther"}"#;
            sql::queue(
                &mut db,
                "q",
                "o",
                "a",
                &auth::seal(&key, b"", raw),
                Timestamp(0),
                "web",
            )
            .await?;
            store::write("o")
                .await
                .finish_rename(&mut db, "a", "op", move |rename, data| {
                    rewrite(rename, &key, data)
                })
                .await
                .unwrap();
            sql::receipt(&mut db, "q", "o", |r| {
                let msg = open(&key, r.payload.unwrap().to_vec()).unwrap();
                assert_eq!(msg.text("replyFolder"), "Work/Child");
                assert_eq!(msg.text("draftFolder"), "ClientsOther");
            })
            .await?;
            assert_eq!(sql::due_rename(&mut db, |_| panic!()).await?, 0);
            // A worker selected the operation before another request finished it.
            let (mut mail, log) = peer(&[
                "* LIST () \"/\" Clients\r\n",
                "* STATUS Clients (UIDVALIDITY 7)\r\n",
            ])
            .await;
            let _ = op.reconcile(&mut mail).await;
            assert!(!log.borrow().contains("RENAME"));
            Ok(())
        });
    }
}
