use super::*;
impl Service {
    pub(super) fn queue_prefetch(&self, owner: &str, account: &str) {
        let mut q = self.0.prefetch.borrow_mut();
        if q.len() < 16 {
            q.push_back((owner.into(), account.into()));
            self.0.queued.notify()
        }
    }
    pub(super) async fn run_prefetch(&self) {
        loop {
            self.0
                .queued
                .until(|| !self.0.prefetch.borrow().is_empty())
                .await;
            let Some((owner, account)) = self.0.prefetch.borrow_mut().pop_front() else {
                continue;
            };
            let result = rt::timeout(
                300 * SECOND,
                Box::pin(self.owner_work(&owner, async {
                    let mut rows = vec![];
                    sql::inbox_uncached(&mut *pg::get().await?, &owner, &account, |r| {
                        rows.push(Doc::parse(r.data.0))
                    })
                    .await?;
                    let mailbox = Mailbox {
                        s: self.clone(),
                        owner: owner.clone(),
                        account,
                        actor: "mcp:prefetch".into(),
                        tx_id: String::new(),
                    };
                    for row in rows {
                        let d = row?;
                        if number::<i64>(&d, "size") <= 8 << 20
                            && let Err(e) = mailbox.get_email("INBOX", &d.text("id")).await
                        {
                            failed("warn", "prefetch message body", &owner, &e)
                        }
                    }
                    Ok(())
                })),
            )
            .await;
            if let Ok(Err(e)) = result {
                failed("warn", "prefetch recent message bodies", &owner, &e)
            }
        }
    }
}
