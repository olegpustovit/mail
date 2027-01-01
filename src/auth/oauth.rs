use super::*;
use std::io::Write;
use subtle::ConstantTimeEq;

fn strings(v: &[String]) -> String {
    format!(
        "[{}]",
        v.iter().map(|s| quote(s)).collect::<Vec<_>>().join(",")
    )
}
struct Registration {
    name: String,
    redirects: Vec<String>,
    auth: String,
    grants: Vec<String>,
    responses: Vec<String>,
}
impl Registration {
    fn read(data: &[u8]) -> Option<Self> {
        let obj = Object::read(data)?;
        let text = |k| match obj.get(k) {
            None | Some(Val::Null) => Some(String::new()),
            _ => obj.text(k).map(str::to_owned),
        };
        let list = |k| match obj.get(k) {
            None | Some(Val::Null) => Some(Vec::new()),
            _ => obj.strings(k),
        };
        Some(Self {
            name: text("client_name")?,
            redirects: list("redirect_uris")?,
            auth: text("token_endpoint_auth_method")?,
            grants: list("grant_types")?,
            responses: list("response_types")?,
        })
    }
    fn data(&self) -> String {
        let mut data = format!(r#"{{"redirect_uris":{}"#, strings(&self.redirects));
        for (k, v) in [
            ("client_name", &self.name),
            ("token_endpoint_auth_method", &self.auth),
        ] {
            if !v.is_empty() {
                data.push_str(&format!(r#","{k}":{}"#, quote(v)))
            }
        }
        for (k, v) in [
            ("grant_types", &self.grants),
            ("response_types", &self.responses),
        ] {
            if !v.is_empty() {
                data.push_str(&format!(r#","{k}":{}"#, strings(v)))
            }
        }
        data.push('}');
        data
    }
}
fn consent(c: &mut Ctx, client: &Registration, email: &str, token: &str, callback: &str) -> Reply {
    c.header("Referrer-Policy", "same-origin");
    c.header("Cache-Control", "no-store, no-transform");
    let callback = callback.replace(';', "%3B");
    c.header("Content-Security-Policy", &format!(
        "default-src 'none'; style-src 'unsafe-inline'; form-action 'self' {callback}; frame-ancestors 'none'; base-uri 'none'"
    ));
    let name = if client.name.is_empty() {
        "Your AI assistant"
    } else {
        &client.name
    };
    // Substitute once: client text cannot introduce another template expansion.
    let mut template = include_str!("consent.html");
    while let Some((before, rest)) = template.split_once("{{.") {
        let (key, after) = rest.split_once("}}").unwrap();
        c.out.extend_from_slice(before.as_bytes());
        c.out.extend_from_slice(
            html(match key {
                "Name" => name,
                "Email" => email,
                "Token" => token,
                _ => unreachable!(),
            })
            .as_bytes(),
        );
        template = after;
    }
    c.out.extend_from_slice(template.as_bytes());
    reply(200, "text/html; charset=utf-8")
}
impl Service {
    pub(super) fn metadata(&self, c: &mut Ctx, resource: bool) -> Reply {
        let b = &self.base_url;
        let data = if resource {
            format!(
                r#"{{"authorization_servers":["{b}"],"bearer_methods_supported":["header"],"resource":"{b}/mcp","resource_name":"iCloud Mail","scopes_supported":["mail"]}}"#
            )
        } else {
            format!(
                r#"{{"authorization_endpoint":"{b}/oauth/authorize","code_challenge_methods_supported":["S256"],"grant_types_supported":["authorization_code","refresh_token"],"issuer":"{b}","registration_endpoint":"{b}/oauth/register","response_types_supported":["code"],"revocation_endpoint":"{b}/oauth/revoke","scopes_supported":["mail"],"token_endpoint":"{b}/oauth/token","token_endpoint_auth_methods_supported":["none"]}}"#
            )
        };
        json_reply(c, 200, &data)
    }
    pub(super) async fn register(&self, r: &Req<'_>, c: &mut Ctx) -> Reply {
        let invalid = |c: &mut Ctx| fail(c, 400, "invalid_client_metadata");
        let client = match read_input(r, c, "invalid_client_metadata", |r| {
            Registration::read(r.body).ok_or("invalid_client_metadata")
        })
        .await
        {
            Ok(v) => v,
            Err(res) => return res,
        };
        if !(1..=10).contains(&client.redirects.len())
            || client.name.len() > 100
            || !matches!(client.auth.as_str(), "" | "none")
        {
            return invalid(c);
        }
        if client.redirects.iter().any(|url| origin(url).is_none()) {
            return fail(c, 400, "invalid_redirect_uri");
        }
        if client
            .grants
            .iter()
            .any(|v| !matches!(v.as_str(), "authorization_code" | "refresh_token"))
            || client.responses.iter().any(|v| v != "code")
        {
            return invalid(c);
        }
        let Ok(id) = issue("client", "", "", &client.data(), 365 * 86400).await else {
            return fail(c, 500, "registration_failed");
        };
        json_reply(
            c,
            201,
            &format!(
                r#"{{"client_id":"{id}","client_name":{},"grant_types":["authorization_code","refresh_token"],"redirect_uris":{},"response_types":["code"],"token_endpoint_auth_method":"none"}}"#,
                quote(&client.name),
                strings(&client.redirects)
            ),
        )
    }
    pub(super) async fn authorize(&self, r: &Req<'_>, c: &mut Ctx) -> Reply {
        let q = Params::query(r.query);
        let client_id = q.get("client_id");
        let Some(client) = record(client_id, "client")
            .await
            .ok()
            .and_then(|rec| Registration::read(rec.data.as_bytes()))
        else {
            return fail(c, 400, "invalid_client");
        };
        let uri = q.get("redirect_uri");
        let Some(callback) = origin(uri).filter(|_| client.redirects.iter().any(|u| u == uri))
        else {
            return fail(c, 400, "invalid_redirect_uri");
        };
        let resource = format!("{}/mcp", self.base_url);
        let challenge = q.get("code_challenge");
        if q.get("response_type") != "code"
            || q.get("code_challenge_method") != "S256"
            || challenge.len() != 43
            || !matches!(q.get("scope"), "" | "mail")
            || (!q.get("resource").is_empty() && q.get("resource") != resource)
        {
            return fail(c, 400, "invalid_request");
        }
        let owner = match self.session(r).await {
            Ok(owner) => owner,
            Err(e @ (Error::AccessDenied | Error::AccessUnavailable)) => {
                return access_failure(c, e);
            }
            _ => {
                return redirect(
                    r,
                    c,
                    &format!(
                        "/api/auth/id/login?return_to={}",
                        escape(&format!("{}?{}", r.path, r.query))
                    ),
                );
            }
        };
        let subject = self.subject(&owner).await.unwrap_or_default();
        if let Err(e) = self.check_subject(&subject, true).await {
            return access_failure(c, e);
        }
        if r.method == "GET" {
            let Ok(t) = issue("consent", &owner, &subject, r.query, 600).await else {
                return fail(c, 500, "authorization_unavailable");
            };
            return consent(c, &client, &owner, &t, callback);
        }
        if r.header("Origin") != Some(&self.base_url) {
            return fail(c, 403, "invalid_origin");
        }
        let form = match read_form(r, c).await {
            Ok(v) => v,
            Err(res) => return res,
        };
        let Ok(consent) = record(form.get("consent"), "consent").await else {
            return fail(c, 400, "invalid_consent");
        };
        if consent.email != owner
            || consent.data != r.query
            || self.check_record(&consent, true).await.is_err()
        {
            return fail(c, 400, "invalid_consent");
        }
        let (target, params) = uri.split_once('?').unwrap_or((uri, ""));
        let mut params = Params::query(params);
        params.set("state", q.get("state"));
        if form.get("decision") == "allow" {
            let code = random();
            let saved = async {
                sql::code(
                    &mut *pg::get().await?,
                    &hash(&code),
                    &owner,
                    &subject,
                    client_id,
                    uri,
                    challenge,
                    &resource,
                )
                .await
            }
            .await;
            if saved.is_err() {
                return fail(c, 500, "authorization_failed");
            }
            params.set("code", &code);
        } else {
            params.set("error", "access_denied")
        }
        redirect(r, c, &format!("{target}?{}", params.encode()))
    }
    pub(super) async fn token(&self, r: &Req<'_>, c: &mut Ctx) -> Reply {
        let f = match read_form(r, c).await {
            Ok(v) => v,
            Err(res) => return res,
        };
        let (kind, token) = match f.get("grant_type") {
            "authorization_code" => ("code", f.get("code")),
            "refresh_token" => ("refresh", f.get("refresh_token")),
            _ => return fail(c, 400, "unsupported_grant_type"),
        };
        let Ok(mut rec) = record(token, kind).await else {
            return fail(c, 400, "invalid_grant");
        };
        if rec.client_id != f.get("client_id") {
            return fail(c, 400, "invalid_grant");
        }
        if kind == "code" {
            let verifier = f.get("code_verifier");
            if rec.redirect != f.get("redirect_uri")
                || !(43..=128).contains(&verifier.len())
                || !bool::from(hash(verifier).as_bytes().ct_eq(rec.challenge.as_bytes()))
            {
                return fail(c, 400, "invalid_grant");
            }
            rec.family = random();
        }
        if !allowed(&rec.email)
            || (!f.get("resource").is_empty() && rec.resource != f.get("resource"))
        {
            return fail(c, 400, "invalid_target");
        }
        if let Err(e) = self.check_record(&rec, true).await {
            return access_failure(c, e);
        }
        let access = random();
        let refresh = random();
        let result = async {
            let mut db = pg::get().await?;
            let mut tx = db.transaction().await?;
            sql::lock_client(&mut tx, &rec.client_id, |_| {}).await?;
            let n = sql::rotate(
                &mut tx,
                &hash(token),
                kind,
                &hash(&access),
                &hash(&refresh),
                &rec.family,
                |_| {},
            )
            .await?;
            if n == 2 {
                tx.commit().await?;
            } else {
                tx.rollback().await?;
            }
            Ok::<_, pg::Error>(n)
        }
        .await;
        match result {
            Ok(2) => json_reply(
                c,
                200,
                &format!(
                    r#"{{"access_token":"{access}","expires_in":3600,"refresh_token":"{refresh}","scope":"mail","token_type":"Bearer"}}"#
                ),
            ),
            Ok(_) => fail(c, 400, "invalid_grant"),
            Err(_) => fail(c, 500, "token_failed"),
        }
    }
    pub(super) async fn revoke(&self, token: &str) -> Result<(), Error> {
        let rec = match record(token, "refresh").await {
            Err(Error::Unauthorized) => record(token, "access").await,
            other => other,
        };
        let rec = match rec {
            Err(Error::Unauthorized) => return Ok(()),
            other => other?,
        };
        let mut db = pg::get().await?;
        let mut tx = db.transaction().await?;
        sql::lock_client(&mut tx, &rec.client_id, |_| {}).await?;
        sql::revoke_family(&mut tx, &rec.family, &rec.email, &rec.client_id).await?;
        tx.commit().await?;
        Ok(())
    }
    pub(super) async fn disconnect(&self, owner: &str, id: &str) -> Result<(), Error> {
        let mut db = pg::get().await?;
        let mut tx = db.transaction().await?;
        sql::lock_client(&mut tx, id, |_| {}).await?;
        sql::revoke_client(&mut tx, owner, id).await?;
        tx.commit().await?;
        Ok(())
    }
    pub(super) async fn list(
        &self,
        c: &mut Ctx,
        owner: &str,
        current: Option<&str>,
    ) -> Result<Reply, Error> {
        let mut db = pg::get().await?;
        let out = &mut c.out;
        out.push(b'[');
        if let Some(token) = current {
            let id = hash(token);
            sql::sessions(&mut db, owner, |r| {
                if out.len() > 1 {
                    out.push(b',')
                }
                let _ = write!(
                    out,
                    r#"{{"id":{},"agent":{},"created":"#,
                    quote(r.id),
                    quote(r.data)
                );
                timestamp(out, r.created);
                out.extend_from_slice(br#","expires":"#);
                timestamp(out, Some(r.expires));
                let _ = write!(out, r#","current":{}}}"#, r.id == id);
            })
            .await?;
        } else {
            sql::clients(&mut db, owner, |r| {
                if out.len() > 1 {
                    out.push(b',')
                }
                let name = r
                    .data
                    .and_then(|data| Registration::read(data.as_bytes()))
                    .map(|v| v.name)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("MCP client {:.8}", r.client_id));
                let _ = write!(
                    out,
                    r#"{{"id":{},"name":{},"granted":"#,
                    quote(r.client_id),
                    quote(&name)
                );
                timestamp(out, r.granted);
                out.extend_from_slice(br#","lastUsed":"#);
                timestamp(out, r.last_used);
                out.push(b'}');
            })
            .await?;
        }
        Ok(json_reply(c, 200, "]"))
    }
}
fn timestamp(out: &mut Vec<u8>, time: Option<crate::db::Timestamp>) {
    if let Some(time) = time {
        let start = out.len();
        time.write_json(out);
        if out.get(start + 20) == Some(&b'.') && out.ends_with(b"Z\"") {
            out.truncate(out.len() - 2);
            while out.last() == Some(&b'0') {
                out.pop();
            }
            if out.last() == Some(&b'.') {
                out.pop();
            }
            out.extend_from_slice(b"Z\"");
        }
    } else {
        out.extend_from_slice(br#""0001-01-01T00:00:00Z""#)
    }
}
