use super::*;
use mote::client;
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents};
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq;

const FLOW: &str = "__Host-idclient-flow";
const CALLBACK: &str = "/api/auth/id/callback";
const KEY_ERROR: &str =
    "MAIL_ID_COOKIE_KEY must be a base64-encoded independent random 32-byte key";
const DISCOVERY: Error = Error::Config("identity discovery failed");

pub struct IdentityConfig {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    pub cookie_key: [u8; 32],
    pub access_enabled: bool,
}
impl IdentityConfig {
    pub fn from_env() -> Result<Self, Error> {
        Self::read(env)
    }
    fn read(get: impl Fn(&str) -> String) -> Result<Self, Error> {
        let mut issuer = get("MAIL_ID_ISSUER").trim_end_matches('/').to_owned();
        if issuer.is_empty() {
            issuer = "https://id.microapps.space".into()
        }
        let access_enabled = match get("MAIL_ID_ACCESS_ENABLED").as_str() {
            "" | "false" => false,
            "true" => true,
            _ => {
                return Err(Error::Config(
                    "MAIL_ID_ACCESS_ENABLED must be true or false",
                ));
            }
        };
        let cfg = Self {
            issuer,
            client_id: get("MAIL_ID_CLIENT_ID"),
            client_secret: get("MAIL_ID_CLIENT_SECRET"),
            cookie_key: key(&get("MAIL_ID_COOKIE_KEY")).unwrap_or_default(),
            access_enabled,
        };
        cfg.validate()?;
        Ok(cfg)
    }
    fn validate(&self) -> Result<(), Error> {
        if self.access_enabled && self.client_secret.is_empty() {
            return Err(Error::Config(
                "mail access enforcement requires confidential client credentials",
            ));
        }
        if self.client_id.is_empty() {
            return Err(Error::Config("MAIL_ID_CLIENT_ID is required"));
        }
        if self.cookie_key == [0; 32] {
            return Err(Error::Config(KEY_ERROR));
        }
        if !endpoint(&self.issuer) {
            return Err(Error::Config(
                "invalid issuer: use HTTPS or exact loopback HTTP",
            ));
        }
        Ok(())
    }
    fn basic(&self) -> String {
        if self.client_secret.is_empty() {
            return String::new();
        }
        let credentials = format!(
            "{}:{}",
            escape(&self.client_id),
            escape(&self.client_secret)
        );
        format!("Authorization: Basic {}\r\n", STANDARD.encode(credentials))
    }
}
fn endpoint(url: &str) -> bool {
    origin(url).is_some() && !url.contains('?')
}
fn local(path: &str) -> bool {
    path.len() <= 2048
        && path.starts_with('/')
        // Browsers drop tabs from a Location, so "/<tab>/host" would leave this site.
        && !path.contains(|c: char| c == '\\' || c.is_control())
        && decode(path, false)
            .is_some_and(|s| !s.starts_with("//") && !s.contains(|c: char| c == '\\' || c.is_control()))
}
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
fn equal(a: &str, b: &str) -> bool {
    bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

// Discovery, token and key endpoints never follow redirects, including on loopback.
async fn request(url: &str, post: Option<(&str, &str, &str)>, limit: u64) -> Option<Vec<u8>> {
    async fn read(w: impl client::Wire, req: &str, limit: u64) -> Option<Vec<u8>> {
        let mut resp = client::send(w, req.as_bytes()).await.ok()?.limit(limit);
        if resp.status != 200 {
            return None;
        }
        let mut body = Vec::new();
        while let Some(b) = resp.next().await.ok()? {
            body.extend_from_slice(b)
        }
        Some(body)
    }
    let base = origin(url)?;
    let tls = base.starts_with("https://");
    let authority = base.split_once("://")?.1;
    let (host, port) = host_port(authority, tls)?;
    let path = if url == base { "/" } else { &url[base.len()..] };
    let headers = format!("Host: {authority}\r\nAccept: application/json\r\nConnection: close\r\n");
    let req = match post {
        None => format!("GET {path} HTTP/1.1\r\n{headers}\r\n"),
        Some((auth, ty, body)) => format!(
            "POST {path} HTTP/1.1\r\n{headers}{auth}Content-Type: {ty}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    };
    rt::timeout(
        Duration::from_secs(10),
        Box::pin(async {
            if tls {
                read(mote_tls::Tls::connect(host, port).await.ok()?, &req, limit).await
            } else {
                read(client::dial(host, port).await.ok()?, &req, limit).await
            }
        }),
    )
    .await
    .ok()?
}

pub(super) struct Client {
    pub cfg: IdentityConfig,
    callback: String,
    authorize: String,
    token: String,
    jwks: String,
    keys: Mutex<Arc<Vec<u8>>>,
}
struct Flow {
    state: String,
    verifier: String,
    nonce: String,
    return_to: String,
}
struct Claims {
    subject: String,
    email: String,
    verified: bool,
}
impl Client {
    pub async fn access_check(&self, subject: &str) -> Option<Vec<u8>> {
        let body = format!(r#"{{"user_id":{}}}"#, quote(subject));
        request(
            &format!("{}/api/access/check", self.cfg.issuer),
            Some((&self.cfg.basic(), "application/json", &body)),
            8192,
        )
        .await
    }
    fn aad(&self) -> String {
        format!(
            "idclient flow v1\0{}\0{}",
            self.cfg.client_id, self.callback
        )
    }
    fn login(&self, r: &Req<'_>, c: &mut Ctx) -> Reply {
        let q = Params::query(r.query);
        let path = match q.get("return_to") {
            "" => "/",
            s => s,
        };
        if !local(path) {
            return plain(c, 400, "Invalid return path");
        }
        let state = random();
        let verifier = random();
        let nonce = random();
        let data = format!(
            r#"{{"State":"{state}","Verifier":"{verifier}","Nonce":"{nonce}","ReturnTo":{},"Issued":{}}}"#,
            quote(path),
            now()
        );
        let value = URL.encode(seal(
            &self.cfg.cookie_key,
            self.aad().as_bytes(),
            data.as_bytes(),
        ));
        set_cookie(c, FLOW, &value, 600);
        let location = format!(
            "{}?client_id={}&code_challenge={}&code_challenge_method=S256&nonce={nonce}&redirect_uri={}&response_type=code&scope=openid+email+profile&state={state}",
            self.authorize,
            escape(&self.cfg.client_id),
            hash(&verifier),
            escape(&self.callback)
        );
        redirect(r, c, &location)
    }
    fn flow(&self, value: &str, at: i64) -> Option<Flow> {
        if value.len() > 4096 {
            return None;
        }
        let mut bytes = URL.decode(value).ok()?;
        let f = Object::read(open(
            &self.cfg.cookie_key,
            self.aad().as_bytes(),
            &mut bytes,
        )?)?;
        let path = f.text("ReturnTo")?;
        if !(at - 600..=at + 30).contains(&f.int("Issued")?) || !local(path) {
            return None;
        }
        Some(Flow {
            state: f.text("State")?.into(),
            verifier: f.text("Verifier")?.into(),
            nonce: f.text("Nonce")?.into(),
            return_to: path.into(),
        })
    }
    async fn verify(&self, jwt: &str, access_token: &str, nonce: &str) -> Option<Claims> {
        let (input, sig) = jwt.rsplit_once('.')?;
        let (header, payload) = input.split_once('.')?;
        let header = URL.decode(header).ok()?;
        let header = Object::read(&header)?;
        if header.text("alg")? != "RS256" || header.get("crit").is_some() {
            return None;
        }
        let kid = match header.get("kid") {
            None | Some(Val::Null) => "",
            _ => header.text("kid")?,
        };
        let raw = URL.decode(payload).ok()?;
        let claims = Object::read(&raw)?;
        let client = &self.cfg.client_id;
        let date = |key| match claims.get(key)? {
            Val::Num(n) => n
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .map(|v| v as i64),
            _ => None,
        };
        if claims.text("iss")? != self.cfg.issuer
            || !(claims.text("aud") == Some(client)
                || claims.strings("aud").is_some_and(|v| v.contains(client)))
            || date("exp")? <= now()
            || (!matches!(claims.get("nbf"), None | Some(Val::Null)) && date("nbf")? > now() + 300)
            || (claims.get("iat").is_some() && date("iat").is_none())
            || ["at_hash", "name", "picture"]
                .iter()
                .any(|k| !matches!(claims.get(k), None | Some(Val::Str(_) | Val::Null)))
            || (!matches!(claims.get("amr"), None | Some(Val::Null))
                && claims.strings("amr").is_none())
            || !equal(claims.text("nonce")?, nonce)
        {
            return None;
        }
        if let Some(v) = claims.text("at_hash")
            && !v.is_empty()
            && !equal(v, &URL.encode(&sha256(access_token.as_bytes())[..16]))
        {
            return None;
        }
        let sub = claims.text("sub")?;
        let email = claims.text("email")?;
        if sub.is_empty() || email.is_empty() {
            return None;
        }
        let verified = match claims.get("email_verified") {
            Some(Val::Bool(v)) => *v,
            None | Some(Val::Null) => false,
            _ => return None,
        };
        let signature = URL.decode(sig).ok()?;
        let cached = self.keys.lock().unwrap().clone();
        if !verify_signature(cached, kid, input, &signature).await {
            let keys = Arc::new(request(&self.jwks, None, 1 << 20).await?);
            if !verify_signature(keys.clone(), kid, input, &signature).await {
                return None;
            }
            *self.keys.lock().unwrap() = keys;
        }
        Some(Claims {
            subject: sub.into(),
            email: email.into(),
            verified,
        })
    }
    async fn callback(&self, r: &Req<'_>) -> Option<(Claims, String)> {
        let f = self.flow(cookie(r, FLOW)?, now())?;
        let q = Params::query(r.query);
        let code = q.get("code");
        if q.count("state") != 1
            || q.count("code") != 1
            || q.count("error") != 0
            || code.is_empty()
            || code.len() > 2048
            || !equal(q.get("state"), &f.state)
        {
            return None;
        }
        let mut body = format!(
            "code={}&code_verifier={}&grant_type=authorization_code&redirect_uri={}",
            escape(code),
            escape(&f.verifier),
            escape(&self.callback)
        );
        if self.cfg.client_secret.is_empty() {
            body = format!("client_id={}&{body}", escape(&self.cfg.client_id))
        }
        let response = request(
            &self.token,
            Some((
                &self.cfg.basic(),
                "application/x-www-form-urlencoded",
                &body,
            )),
            1 << 20,
        )
        .await?;
        let token = Object::read(&response)?;
        if token.text("error").is_some_and(|e| !e.is_empty()) {
            return None;
        }
        let access = token.text("access_token").filter(|s| !s.is_empty())?;
        let claims = self
            .verify(token.text("id_token")?, access, &f.nonce)
            .await?;
        Some((claims, f.return_to))
    }
}
async fn verify_signature(keys: Arc<Vec<u8>>, kid: &str, input: &str, signature: &[u8]) -> bool {
    if keys.is_empty() {
        return false;
    }
    let (kid, input, signature) = (kid.to_owned(), input.to_owned(), signature.to_vec());
    rt::blocking(move || {
        let Some(doc) = Object::read(&keys) else {
            return false;
        };
        let Some(Val::Raw(keys)) = doc.get("keys") else {
            return false;
        };
        let mut ok = false;
        json::array(keys.as_bytes(), |v| {
            let Val::Raw(raw) = v else { return false };
            let Some(k) = Object::read(raw.as_bytes()) else {
                return false;
            };
            if ok || k.text("kty") != Some("RSA") || !kid.is_empty() && k.text("kid") != Some(&kid)
            {
                return true;
            }
            if let (Some(n), Some(e)) = (
                k.text("n").and_then(|v| URL.decode(v).ok()),
                k.text("e").and_then(|v| URL.decode(v).ok()),
            ) {
                ok = RsaPublicKeyComponents { n, e }
                    .verify(&RSA_PKCS1_2048_8192_SHA256, input.as_bytes(), &signature)
                    .is_ok();
            }
            true
        })
        .is_some()
            && ok
    })
    .await
    .unwrap_or(false)
}
impl Service {
    pub async fn enable_identity(&mut self, cfg: IdentityConfig) -> Result<(), Error> {
        cfg.validate()?;
        let discovery = request(
            &format!("{}/.well-known/openid-configuration", cfg.issuer),
            None,
            1 << 20,
        )
        .await
        .ok_or(DISCOVERY)?;
        let metadata = Object::read(&discovery).ok_or(DISCOVERY)?;
        if metadata.text("issuer") != Some(&cfg.issuer) {
            return Err(DISCOVERY);
        }
        let get = |k| {
            metadata
                .text(k)
                .filter(|s| endpoint(s))
                .map(str::to_owned)
                .ok_or(Error::Config("identity metadata requires secure endpoints"))
        };
        self.id = Some(Client {
            cfg,
            callback: format!("{}{CALLBACK}", self.base_url),
            authorize: get("authorization_endpoint")?,
            token: get("token_endpoint")?,
            jwks: get("jwks_uri")?,
            keys: Default::default(),
        });
        self.leases.get_mut().unwrap().clear();
        Ok(())
    }
    pub(super) async fn resolve(
        &self,
        subject: &str,
        email: &str,
        verified: bool,
    ) -> Result<String, Error> {
        let email = if verified {
            email.trim().to_lowercase()
        } else {
            email.to_owned()
        };
        if subject.is_empty() || subject.len() > 256 || !allowed(&email) {
            return Err(Error::Unauthorized);
        }
        self.check_subject(subject, true).await?;
        let mut db = pg::get().await?;
        // Never create a binding from unverified email, nor update an existing subject's owner.
        if verified {
            sql::bind(&mut db, subject, &email).await?;
        }
        let mut owner = String::new();
        sql::owner(&mut db, subject, |r| owner = r.email.into()).await?;
        if !allowed(&owner) {
            return Err(Error::Unauthorized);
        }
        Ok(owner)
    }
    async fn create_session(
        &self,
        r: &Req<'_>,
        owner: &str,
        subject: &str,
    ) -> Result<String, Error> {
        self.check_subject(subject, false).await?;
        clear_session(r).await?;
        let agent = r.header("User-Agent").unwrap_or("");
        issue(
            "session",
            owner,
            subject,
            &agent[..agent.floor_char_boundary(300)],
            604800,
        )
        .await
    }
    pub(super) async fn identity(&self, r: &Req<'_>, c: &mut Ctx) -> Reply {
        let Some(id) = &self.id else {
            return fail(c, 503, "identity_unavailable");
        };
        c.header("Cache-Control", "no-store");
        c.header("Referrer-Policy", "no-referrer");
        if r.method == "HEAD" {
            c.header("Allow", "GET");
            return plain(c, 405, "Method not allowed");
        }
        match r.path {
            "/api/auth/id/login" => id.login(r, c),
            CALLBACK => {
                set_cookie(c, FLOW, "", 0);
                let Some((claims, path)) = id.callback(r).await else {
                    return plain(c, 403, "Sign-in failed");
                };
                let Ok(owner) = self
                    .resolve(&claims.subject, &claims.email, claims.verified)
                    .await
                else {
                    return plain(c, 403, "Sign-in failed");
                };
                let Ok(token) = self.create_session(r, &owner, &claims.subject).await else {
                    return plain(c, 500, "Session unavailable");
                };
                set_cookie(c, SESSION_COOKIE, &token, 604800);
                redirect(r, c, &path)
            }
            _ => {
                if r.header("Origin") != Some(&self.base_url) {
                    return plain(c, 403, "Invalid origin");
                }
                if clear_session(r).await.is_err() {
                    return plain(c, 500, "Sign-out unavailable");
                }
                clear_browser(c);
                set_cookie(c, FLOW, "", 0);
                redirect(r, c, "/")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn config(enabled: &str, secret: &str, key: &str, id: &str) -> Result<IdentityConfig, Error> {
        IdentityConfig::read(|name| {
            match name {
                "MAIL_ID_ACCESS_ENABLED" => enabled,
                "MAIL_ID_CLIENT_SECRET" => secret,
                "MAIL_ID_COOKIE_KEY" => key,
                "MAIL_ID_CLIENT_ID" => id,
                _ => "",
            }
            .into()
        })
    }
    #[test]
    fn go_flow_cookie_and_config() {
        let mut bytes = [0; 32];
        bytes[0] = 7;
        let key = STANDARD.encode(bytes);
        for bad in ["1", "TRUE", "yes", " false "] {
            assert!(config(bad, "secret", &key, "app_mail").is_err())
        }
        for bad in [
            "",
            "not base64!",
            &STANDARD.encode([0; 32]),
            &STANDARD.encode([1; 16]),
        ] {
            assert!(config("", "", bad, "app_mail").is_err())
        }
        assert!(config("true", "", &key, "app_mail").is_err());
        assert!(config("", "", &key, "").is_err());
        assert!(
            config("true", "fixture", &key, "app_mail")
                .unwrap()
                .access_enabled
        );
        let cfg = config("", "", &key, "app_mail").unwrap();
        assert!(!cfg.access_enabled);
        assert_eq!(cfg.issuer, "https://id.microapps.space");
        let mut id = Client {
            cfg,
            callback: "https://mail.example.com/api/auth/id/callback".into(),
            token: String::new(),
            authorize: String::new(),
            jwks: String::new(),
            keys: Default::default(),
        };
        let value = include_str!("fixtures/flow.txt");
        let flow = id.flow(value, 1700000000).unwrap();
        assert_eq!(flow.return_to, "/inbox?x=1&y=2");
        assert_eq!(flow.verifier, "verifier");
        assert_eq!(flow.nonce, "nonce");
        assert_eq!(flow.state, "state");
        assert!(id.flow(value, 1700000601).is_none() && id.flow(value, 1699999969).is_none());
        id.callback.push('/');
        assert!(id.flow(value, 1700000000).is_none());
        for path in [
            "https://evil.test",
            "//evil.test",
            "/\\evil.test",
            "/%2f%2fevil.test",
            "/%5cevil.test",
            "/\t/evil.test",
            "/%09/evil.test",
            "/%0d%0aLocation:evil",
            "/%xx",
        ] {
            assert!(!local(path))
        }
    }
}
