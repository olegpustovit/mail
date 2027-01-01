use super::*;

// Mailbox I/O lives on its mote loop; these futures need not be Send.
#[allow(async_fn_in_trait)]
pub trait MailboxHooks {
    async fn validate(&self, scope: &str, provider: &str, address: &str, password: &str) -> bool;
    async fn invalidate(&self, scope: &str, disconnect: bool) -> bool;
}
#[derive(Clone, Debug)]
pub struct Mailbox {
    pub address: String,
    pub provider: String,
    pub id: String,
    pub scope: String,
}
pub fn mailbox_owner(scope: &str) -> &str {
    scope.split_once('\n').map_or(scope, |v| v.0)
}
pub fn mailbox_id(scope: &str) -> &str {
    scope.split_once('\n').map_or("", |v| v.1)
}
fn aad(owner: &str, address: &str, provider: &str) -> String {
    format!("mailbox\n{owner}\n{address}\n{provider}")
}
impl Mailbox {
    fn json(&self) -> String {
        let id = if self.id.is_empty() {
            String::new()
        } else {
            format!(r#","id":{}"#, quote(&self.id))
        };
        format!(
            r#"{{"address":{},"provider":{}{id}}}"#,
            quote(&self.address),
            quote(&self.provider)
        )
    }
}
impl Service {
    pub async fn connected_owners(&self) -> Result<Vec<String>, Error> {
        let mut scopes = Vec::new();
        sql::owners(&mut *pg::get().await?, |r| scopes.push(r.scope.into())).await?;
        Ok(scopes)
    }
    async fn boxes(&self, owner: &str, address: Option<&str>) -> Result<Vec<Mailbox>, Error> {
        let mut result = Vec::new();
        sql::mailboxes(&mut *pg::get().await?, owner, address, |r| {
            result.push(Mailbox {
                address: r.address.into(),
                provider: r.provider.into(),
                scope: r.scope.into(),
                id: if r.scope == owner {
                    r.mailbox_id
                } else {
                    mailbox_id(r.scope)
                }
                .into(),
            })
        })
        .await?;
        Ok(result)
    }
    pub async fn mailboxes(&self, owner: &str) -> Result<Vec<Mailbox>, Error> {
        self.boxes(owner, None).await
    }
    pub async fn mailbox(&self, owner: &str, address: &str) -> Result<Mailbox, Error> {
        self.boxes(owner, Some(address))
            .await?
            .into_iter()
            .next()
            .ok_or(Error::MailboxNotFound)
    }
    /// Provider, address, app-specific password. A missing primary never falls through to another link.
    pub async fn mailbox_credentials(
        &self,
        scope: &str,
    ) -> Result<(String, String, String), Error> {
        let owner = mailbox_owner(scope);
        self.check_owner(owner, false).await?;
        let mut result = Err(if owner == scope {
            Error::NotConnected
        } else {
            Error::MailboxNotFound
        });
        sql::credentials(&mut *pg::get().await?, owner, scope, |r| {
            if owner == scope && r.secret.len() < 12 {
                return;
            }
            let context = if owner == scope {
                owner.to_owned()
            } else {
                aad(owner, r.address, r.provider)
            };
            result = open(&self.key, context.as_bytes(), &mut r.secret.to_vec())
                .and_then(|b| std::str::from_utf8(b).ok())
                .map(|s| (r.provider.into(), r.address.into(), s.into()))
                .ok_or(Error::InvalidSecret);
        })
        .await?;
        result
    }
    async fn save_primary(
        &self,
        owner: &str,
        address: &str,
        password: &str,
        create: bool,
    ) -> Result<(), Error> {
        let secret = seal(&self.key, owner.as_bytes(), password.as_bytes());
        let mut db = pg::get().await?;
        if create {
            if sql::create_primary(&mut db, owner, address, &secret, &random(), |_| {}).await? == 0
            {
                return Err(Error::PrimaryExists);
            }
        } else {
            sql::save_primary(&mut db, owner, address, &secret, &random()).await?;
        }
        Ok(())
    }
    async fn save_mailbox(
        &self,
        owner: &str,
        address: &str,
        provider: &str,
        password: &str,
    ) -> Result<String, Error> {
        let mut scope = None;
        let secret = seal(
            &self.key,
            aad(owner, address, provider).as_bytes(),
            password.as_bytes(),
        );
        sql::save_mailbox(
            &mut *pg::get().await?,
            owner,
            address,
            provider,
            &format!("{owner}\n{}", random()),
            &secret,
            |r| scope = Some(r.scope.into()),
        )
        .await?;
        scope.ok_or(Error::MailboxProvider)
    }
    async fn delete_mailbox(
        &self,
        owner: &str,
        address: &str,
        id: &str,
        legacy: bool,
    ) -> Result<String, Error> {
        if legacy {
            sql::delete_primary(&mut *pg::get().await?, owner, None, None, |_| {}).await?;
            return Ok(owner.into());
        }
        let item = self.mailbox(owner, address).await?;
        if item.id != id {
            return Err(Error::MailboxNotFound);
        }
        let mut db = pg::get().await?;
        if item.scope == owner {
            if sql::delete_primary(&mut db, owner, Some(address), Some(id), |_| {}).await? == 0 {
                return Err(Error::MailboxNotFound);
            }
        } else {
            sql::delete_mailbox(&mut db, owner, &item.scope).await?;
        }
        Ok(item.scope)
    }
    pub(super) async fn me(&self, r: &Req<'_>, c: &mut Ctx, owner: &str) -> Reply {
        let Ok(boxes) = self.mailboxes(owner).await else {
            return fail(c, 500, "account_unavailable");
        };
        let icloud = boxes
            .iter()
            .find(|b| b.scope == owner)
            .map_or("", |b| &b.address);
        let selected = boxes
            .iter()
            .find(|b| Some(b.address.as_str()) == r.header("X-Mail-Account"))
            .or(boxes.first());
        let current = selected.map_or_else(String::new, |b| format!(r#","mailbox":{}"#, b.json()));
        let list = boxes
            .iter()
            .map(Mailbox::json)
            .collect::<Vec<_>>()
            .join(",");
        json_reply(
            c,
            200,
            &format!(
                r#"{{"email":{},"connected":{},"icloud_email":{}{current},"mailboxes":[{list}]}}"#,
                quote(owner),
                selected.is_some(),
                quote(icloud)
            ),
        )
    }
    pub(super) async fn account(
        &self,
        r: &Req<'_>,
        c: &mut Ctx,
        owner: &str,
        hooks: &impl MailboxHooks,
    ) -> Reply {
        let change = Box::pin(self.watch_access(owner, async {
            if r.header("Origin") != Some(&self.base_url) {
                return Err(fail(c, 403, "invalid_origin"));
            }
            let legacy = r.path == "/api/account";
            if !legacy && r.header("X-Mail-Owner") != Some(owner) {
                return Err(fail(c, 403, "account_changed_reload_before_retrying"));
            }
            let input = if r.method == "DELETE" {
                None
            } else {
                Some(read_input(r, c, "invalid_json", |r| Input::read(r.body, legacy)).await?)
            };
            let guard = self.editing.acquire(owner).await;
            self.change(r, c, owner, hooks, input)
                .await
                .map(|scope| (scope, guard))
        }))
        .await;
        let (scope, _guard) = match change {
            Err(e) => return access_failure(c, e),
            Ok(Err(response)) => return response,
            Ok(Ok(v)) => v,
        };
        // A committed change must finish invalidating sync even if access is withdrawn.
        let disconnect = r.method == "DELETE";
        if !rt::timeout(
            Duration::from_secs(30),
            hooks.invalidate(&scope, disconnect),
        )
        .await
        .unwrap_or(false)
        {
            return fail(c, 500, "account_update_failed");
        }
        reply(204, "")
    }
    async fn change(
        &self,
        r: &Req<'_>,
        c: &mut Ctx,
        owner: &str,
        hooks: &impl MailboxHooks,
        input: Option<Input>,
    ) -> Result<String, Reply> {
        let legacy = r.path == "/api/account";
        let address = r.header("X-Mail-Account").unwrap_or("");
        let id = r.header("X-Mail-Mailbox").unwrap_or("");

        let result = if let Some(mut input) = input {
            let Ok(boxes) = self.mailboxes(owner).await else {
                return Err(fail(c, 500, "account_unavailable"));
            };
            let existing = boxes.iter().find(|b| {
                (!legacy || b.scope != owner)
                    && b.address.to_lowercase() == input.email.to_lowercase()
            });
            let mut scope = if legacy { owner } else { "" };
            if let Some(b) = existing {
                if !legacy && b.provider != input.provider {
                    return Err(fail(c, 409, "mailbox_already_linked_to_another_provider"));
                }
                if legacy || address.is_empty() {
                    return Err(fail(c, 409, "mailbox_already_linked"));
                }
                if address == b.address && id == b.id {
                    scope = &b.scope;
                    input.email = b.address.clone();
                }
            }
            if (!address.is_empty() || !id.is_empty()) && scope.is_empty() {
                return Err(fail(c, 404, "mailbox_not_found"));
            }
            let create = scope.is_empty()
                && input.provider == "icloud"
                && !boxes.iter().any(|b| b.provider == "icloud");
            if create {
                scope = owner;
            }
            if !hooks
                .validate(scope, &input.provider, &input.email, &input.password)
                .await
            {
                return Err(fail(
                    c,
                    400,
                    if input.provider == "gmail" {
                        "gmail_login_failed_check_app_password"
                    } else {
                        "icloud_login_failed_check_app_specific_password"
                    },
                ));
            }
            let result = if scope == owner {
                self.save_primary(owner, &input.email, &input.password, create)
                    .await
                    .map(|_| owner.into())
            } else {
                self.save_mailbox(owner, &input.email, &input.provider, &input.password)
                    .await
            };
            if result.is_ok() && !legacy {
                c.header("X-Mail-Account", &input.email)
            }
            result
        } else {
            self.delete_mailbox(owner, address, id, legacy).await
        };
        let scope = match result {
            Ok(v) => v,
            Err(Error::PrimaryExists) => return Err(fail(c, 409, "mailbox_already_linked")),
            Err(Error::MailboxProvider) => {
                return Err(fail(c, 409, "mailbox_already_linked_to_another_provider"));
            }
            Err(Error::MailboxNotFound) => return Err(fail(c, 404, "mailbox_not_found")),
            _ => return Err(fail(c, 500, "account_update_failed")),
        };
        Ok(scope)
    }
}
#[derive(Default)]
struct Input {
    provider: String,
    email: String,
    password: String,
}
impl Input {
    fn read(body: &[u8], legacy: bool) -> Result<Self, &'static str> {
        let mut input = Self::default();
        if json::object(body, |k, v| {
            let field = match k.to_ascii_lowercase().as_str() {
                "email" => &mut input.email,
                "password" => &mut input.password,
                "provider" if !legacy => &mut input.provider,
                _ => return false,
            };
            match v {
                Val::Str(s) => *field = s.into_owned(),
                Val::Null => {}
                _ => return false,
            }
            true
        })
        .is_none()
        {
            return Err("invalid_json");
        }
        if legacy {
            input.provider = "icloud".into()
        }
        if !matches!(input.provider.as_str(), "icloud" | "gmail") {
            return Err("unsupported_mailbox_provider");
        }
        input.email = input.email.trim().to_owned();
        if !valid_address(&input.email) || !(8..=256).contains(&input.password.len()) {
            return Err("valid_email_and_app_specific_password_required");
        }
        if input.provider == "gmail" {
            input.email = input.email.to_lowercase();
            input.password.retain(|c| !c.is_whitespace());
            if input.password.len() != 16 {
                return Err("gmail_app_password_must_be_16_characters");
            }
        }
        Ok(input)
    }
}
