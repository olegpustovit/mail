use super::*;
use input::{document, invalid};
impl Mail<'_> {
    pub(super) async fn state(
        &self,
        r: &Req<'_>,
        c: &mut Ctx,
        method: &str,
        path: &[&str],
        body: &[u8],
    ) -> Result<Reply> {
        let (s, o, a) = (self.s, self.scope, self.account);
        match (method, path) {
            ("GET", ["thread", id]) => {
                if id.len() > 100 {
                    return Err(bad("invalid_thread"));
                }
                let messages = s.thread(o, a, id).await?;
                return Ok(stream::array(c, r#"{"messages":["#, messages, "]}".into()));
            }
            ("GET", ["activity"]) => {
                return Ok(json(
                    c,
                    200,
                    format!("[{}]", s.activity(o, a).await?.join(",")),
                ));
            }
            ("POST", ["activity", id, "undo"]) => {
                let seq = id
                    .parse::<i64>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| bad("invalid_activity"))?;
                s.undo_activity(o, a, seq)
                    .await
                    .map_err(|_| error(409, "message_changed_or_activity_cannot_be_reversed"))?;
            }
            ("GET", ["preferences"]) => {
                return Ok(json(c, 200, s.preferences(o).await?.public_json()));
            }
            (_, ["preferences"]) => {
                let result = if method == "PATCH" {
                    let patch = document(body, "patch").map_err(|e| {
                        if mote::json::valid(body) {
                            bad("preferences_could_not_be_saved")
                        } else {
                            e
                        }
                    })?;
                    s.patch_preferences(o, &patch).await
                } else {
                    s.save_preferences(o, document(body, "preferences")?).await
                };
                result.map_err(|_| bad("preferences_could_not_be_saved"))?;
            }
            ("GET", ["operations"]) => {
                return Ok(json(c, 200, docs(&s.rename_operations(o).await?)));
            }
            ("POST", ["operations", id, action]) => {
                match *action {
                    "retry" => s.retry_rename(o, id).await,
                    "cancel" => s.cancel_rename(o, id).await,
                    _ => return Err(bad("invalid_operation_action")),
                }
                .map_err(|_| {
                    error(
                        409,
                        "rename_already_applied_or_mailbox_changed_retry_recovery",
                    )
                })?;
            }
            ("GET", ["push"]) => {
                let key = s.push_public_key().await?;
                let devices = s.push_devices(o).await?;
                return Ok(json(
                    c,
                    200,
                    format!(
                        r#"{{"publicKey":{},"devices":{}}}"#,
                        quote(&key),
                        docs(&devices)
                    ),
                ));
            }
            ("POST", ["push"]) => {
                let d = document(body, "push")?;
                let session =
                    auth::session_cookie(r).ok_or_else(|| error(401, "login_required"))?;
                let device = s
                    .save_push_device(
                        o,
                        &auth::hash(session),
                        &d,
                        r.header("X-Mail-Mailbox").unwrap_or_default(),
                    )
                    .await
                    .map_err(|_| bad("device_could_not_be_registered"))?;
                return Ok(json(c, 201, device.public_json()));
            }
            ("DELETE", ["push", id]) => s.remove_push_device(o, id).await?,
            ("GET", ["rules"]) => return Ok(json(c, 200, s.rules_status(o).await?.public_json())),
            ("POST", ["rules", "jobs", id, "retry"]) => s.retry_rule_job(o, id).await?,
            ("POST", ["rules", "preview"]) => {
                let d = document(body, "preview")?;
                let rule = Doc::parse(d.raw("rule").filter(|v| *v != "null").unwrap_or("{}"))
                    .map_err(|_| invalid())?;
                let preview = s
                    .preview_rule(o, &rule)
                    .await
                    .map_err(|_| bad("invalid_rule"))?;
                return Ok(json(c, 200, preview.public_json()));
            }
            ("POST", ["rules", "apply"]) => {
                let digest = document(body, "apply")?.text("digest");
                let job = s
                    .apply_rules(o, &digest)
                    .await
                    .map_err(|e| error(409, &e.to_string()))?;
                return Ok(json(c, 202, job.public_json()));
            }
            ("GET", ["outbox"]) => {
                return Ok(stream::array(c, "[", s.outbox(o).await?, "]".into()));
            }
            ("DELETE", ["outbox", id]) => {
                let message = s
                    .outbox_message(o, id)
                    .await
                    .map_err(|_| error(404, "outbox_message_unavailable"))?;
                s.cancel_send(o, id)
                    .await
                    .map_err(|_| error(409, "send_already_started_check_sent"))?;
                return Ok(json(c, 200, message.public_json()));
            }
            ("POST", ["outbox", id, "restore"]) => {
                let message = s
                    .restore_uncertain(o, id)
                    .await
                    .map_err(|_| error(409, "unconfirmed_draft_unavailable"))?;
                return Ok(json(c, 200, message.public_json()));
            }
            _ => return Ok(plain(c, 404, "404 page not found")),
        }
        Ok(reply(204, ""))
    }
}
