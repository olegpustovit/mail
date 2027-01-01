use super::*;
use mote::http::{Limits, serve_on};
use std::net::{SocketAddr, TcpListener};
const OWNER: &str = "person@olegpustovit.com";
const BASE: &str = "https://mail.example.com";
const SESSION: &str = "Cookie: __Host-mail_session=go-session\r\n";
const ORIGIN: &str = "Origin: https://mail.example.com\r\n";
const FORM: &str = "Content-Type: application/x-www-form-urlencoded\r\n";
const REFRESH: &str = "grant_type=refresh_token&client_id=go-client&refresh_token=go-refresh";

async fn setup(schema: &pg::test::Schema) -> Service {
    pg::configure(schema.url().to_owned().leak(), 3);
    let mut db = pg::get().await.unwrap();
    pg::test::fixture(&mut db, include_str!("fixtures/schema.sql"))
        .await
        .unwrap();
    db.batch(include_str!("fixtures/rows.sql")).await.unwrap();
    Service::new(BASE, &STANDARD.encode([0; 32])).unwrap()
}
struct Hooks(&'static Service);
impl MailboxHooks for Hooks {
    async fn validate(&self, _: &str, provider: &str, address: &str, password: &str) -> bool {
        if provider == "gmail" {
            assert_eq!(password, "abcdefghijklmnop");
            assert_eq!(address, address.to_lowercase());
        }
        address != "rejected@example.test"
    }
    async fn invalidate(&self, scope: &str, disconnect: bool) -> bool {
        let credentials = self.0.mailbox_credentials(scope).await;
        assert_eq!(
            credentials.is_err(),
            disconnect,
            "credential write must precede invalidation"
        );
        true
    }
}
struct Server {
    addr: SocketAddr,
    s: &'static Service,
}
impl Server {
    fn start(s: Service) -> Self {
        let s: &'static Service = Box::leak(Box::new(s));
        let addr = mote::test::address();
        let listener = TcpListener::bind(addr).unwrap();
        let handler = Box::leak(Box::new(async move |r: &Req<'_>, c: &mut Ctx| {
            if r.path == "/mcp" {
                return match s.authenticate_client(r).await {
                    Ok((owner, actor)) => {
                        c.out
                            .extend_from_slice(format!("{owner}:{actor}").as_bytes());
                        reply(200, "text/plain")
                    }
                    Err(e) => access_failure(c, e),
                };
            }
            s.handle(r, c, &Hooks(s))
                .await
                .unwrap_or_else(|| reply(404, ""))
        }));
        rt::spawn(async move {
            serve_on(listener, Limits::default(), handler)
                .await
                .unwrap()
        });
        Self { addr, s }
    }
    async fn send(
        &self,
        method: &str,
        path: &str,
        headers: &str,
        body: &str,
        status: u16,
    ) -> Response {
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: mail.example.com\r\nConnection: close\r\n{headers}Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let io = rt::Io::connect(self.addr).await.unwrap();
        io.write(req.as_bytes(), b"").await.unwrap();
        let mut bytes = Vec::new();
        while io.read(&mut bytes, 1).await.unwrap() != 0 {
            assert!(bytes.len() < 100_000)
        }
        let text = String::from_utf8(bytes).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        assert_eq!(
            head.split_whitespace()
                .nth(1)
                .unwrap()
                .parse::<u16>()
                .unwrap(),
            status,
            "{method} {path}: {body}"
        );
        if head
            .to_ascii_lowercase()
            .contains("content-type: application/json")
        {
            assert!(json::valid(body.as_bytes()), "{body}")
        }
        Response {
            head: head.into(),
            body: body.into(),
        }
    }
    async fn bearer(&self, token: &str, status: u16) -> Response {
        self.send(
            "POST",
            "/mcp",
            &format!("Authorization: Bearer {token}\r\n"),
            "",
            status,
        )
        .await
    }
    async fn link(&self, provider: &str, address: &str, current: &str, id: &str, status: u16) {
        let body = format!(
            r#"{{"provider":"{provider}","email":"{address}","password":"abcd efgh ijkl mnop"}}"#
        );
        let headers = format!(
            "{SESSION}{ORIGIN}X-Mail-Owner: {OWNER}\r\nX-Mail-Account: {current}\r\nX-Mail-Mailbox: {id}\r\n"
        );
        let resp = self
            .send(
                if provider.is_empty() {
                    "DELETE"
                } else {
                    "POST"
                },
                "/api/accounts",
                &headers,
                &body,
                status,
            )
            .await;
        if status == 204 && !provider.is_empty() {
            assert_eq!(resp.header("x-mail-account"), address.to_lowercase())
        }
    }
}
struct Response {
    head: String,
    body: String,
}
impl Response {
    fn header(&self, name: &str) -> &str {
        self.head
            .lines()
            .filter_map(|s| s.split_once(": "))
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map_or("", |(_, v)| v)
    }
    fn field(&self, name: &str) -> String {
        Object::read(self.body.as_bytes())
            .unwrap()
            .text(name)
            .unwrap()
            .into()
    }
    fn cookie(&self, name: &str) -> &str {
        self.head
            .lines()
            .filter_map(|s| s.split_once(": "))
            .filter(|(k, _)| k.eq_ignore_ascii_case("Set-Cookie"))
            .map(|(_, v)| v)
            .find(|v| v.starts_with(name))
            .unwrap()
    }
}
#[test]
fn allowed_emails_and_redirects() {
    for email in [OWNER, "URSUS95@gmail.com", "x+y@olegpustovit.com"] {
        assert!(allowed(email))
    }
    for email in [
        "@olegpustovit.com",
        "x@evil.olegpustovit.com",
        "x@olegpustovit.com.evil",
        "x@y@olegpustovit.com",
        "other@gmail.com",
        "x..y@olegpustovit.com",
        "<x@olegpustovit.com>",
        " x@olegpustovit.com",
    ] {
        assert!(!allowed(email))
    }
    for uri in [
        "https://client.test/cb",
        "http://localhost:123/cb",
        "http://[::1]:8999/cb",
    ] {
        assert!(origin(uri).is_some())
    }
    for uri in [
        "https://evil.com/#fragment",
        "https://user:pass@example.com/cb",
        "http://example.com/cb",
        "javascript:alert(1)",
        "//evil.com",
        "https://localhost\\@host/",
    ] {
        assert!(origin(uri).is_none())
    }
}
#[test]
fn go_credentials_identity_and_tamper() {
    pg::test::run(async |schema| {
        let s = setup(schema).await;
        let items = s.mailboxes(OWNER).await.unwrap();
        assert_eq!(items.len(), 2);
        let gmail = &items[1];
        assert_eq!(mailbox_owner(&gmail.scope), OWNER);
        assert_eq!(mailbox_id(&gmail.scope), gmail.id);
        assert_eq!(s.connected_owners().await.unwrap().len(), 2);
        assert_eq!(
            s.mailbox_credentials(OWNER).await.unwrap(),
            (
                "icloud".into(),
                "legacy@icloud.example".into(),
                "synthetic-legacy-password".into()
            )
        );
        assert_eq!(
            s.mailbox_credentials(&gmail.scope).await.unwrap(),
            (
                "gmail".into(),
                "other@gmail.example".into(),
                "abcdefghijklmnop".into()
            )
        );
        assert!(
            s.mailbox_credentials("other@olegpustovit.com")
                .await
                .is_err()
        );
        assert_eq!(
            s.resolve("sub-person", "ursus95@gmail.com", true)
                .await
                .unwrap(),
            OWNER
        );
        assert_eq!(s.resolve("sub-person", OWNER, false).await.unwrap(), OWNER);
        for (sub, email, verified) in [
            ("new", OWNER, true),
            ("new", OWNER, false),
            ("new", "new@olegpustovit.com", false),
            ("", "test@olegpustovit.com", true),
            ("foreign", "x@example.test", true),
        ] {
            assert!(s.resolve(sub, email, verified).await.is_err())
        }
        assert_eq!(
            s.resolve("new", " New@OlegPustovit.com ", true)
                .await
                .unwrap(),
            "new@olegpustovit.com"
        );
        pg::get().await?.batch("UPDATE accounts SET secret=set_byte(secret,0,get_byte(secret,0)#1); UPDATE linked_mailboxes SET address='wrong@gmail.example'").await?;
        assert!(matches!(
            s.mailbox_credentials(OWNER).await,
            Err(Error::InvalidSecret)
        ));
        assert!(matches!(
            s.mailbox_credentials(&gmail.scope).await,
            Err(Error::InvalidSecret)
        ));
        let code = issue("code", OWNER, "", "", -1).await.unwrap();
        assert!(record(&code, "code").await.is_err());
        Ok(())
    });
}
#[test]
fn go_sessions_clients_and_rotation() {
    pg::test::run(async |schema| {
        let app = Server::start(setup(schema).await);
        let headers = format!("{SESSION}{ORIGIN}");
        let another = issue("session", OWNER, "sub-person", "other", 100)
            .await
            .unwrap();
        let foreign = issue("session", "x@olegpustovit.com", "", "other", 100)
            .await
            .unwrap();
        let list = app.send("GET", "/api/sessions", SESSION, "", 200).await;
        assert!(
            list.body.contains("2026-01-02T03:04:05.1234Z"),
            "{}",
            list.body
        );
        assert!(list.body.contains(r#""current":true"#));
        app.send("DELETE", "/api/sessions", &headers, "", 204).await;
        assert!(
            app.s
                .active_session(OWNER, &hash("go-session"))
                .await
                .unwrap()
        );
        assert!(record(&another, "session").await.is_err());
        assert!(record(&foreign, "session").await.is_ok());
        let clients = app.send("GET", "/api/clients", SESSION, "", 200).await;
        assert!(clients.body.contains("Go agent") && clients.body.contains("0001-01-01T00:00:00Z"));
        assert_eq!(
            app.bearer("go-access", 200).await.body,
            format!("{OWNER}:mcp:go-client")
        );
        assert!(
            !app.send("GET", "/api/clients", SESSION, "", 200)
                .await
                .body
                .contains("0001-01")
        );
        let rotated = app.send("POST", "/oauth/token", FORM, REFRESH, 200).await;
        app.send("POST", "/oauth/token", FORM, REFRESH, 400).await;
        app.send("POST", "/oauth/revoke", FORM, "token=go-access", 200)
            .await;
        app.bearer("go-access", 401).await;
        app.bearer(&rotated.field("access_token"), 401).await;
        assert!(
            record(&rotated.field("refresh_token"), "refresh")
                .await
                .is_err()
        );
        let code = "grant_type=authorization_code&client_id=go-client&redirect_uri=https%3A%2F%2Fclient.example.com%2Fcb&code=go-code&code_verifier=abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQ";
        let issued = app.send("POST", "/oauth/token", FORM, code, 200).await;
        app.bearer(&issued.field("access_token"), 200).await;
        pg::get().await?.batch("INSERT INTO auth(id,kind,email,client_id,resource,expires) SELECT 'another-owner','access','other@olegpustovit.com',client_id,resource,expires FROM auth WHERE kind='access' LIMIT 1").await?;
        app.send("DELETE", "/api/clients/go-client", &headers, "", 204)
            .await;
        app.bearer(&issued.field("access_token"), 401).await;
        assert_eq!(
            pg::get()
                .await?
                .query("SELECT 1 FROM auth WHERE id='another-owner'", &[], |_| {})
                .await?,
            1
        );
        app.send("POST", "/auth/logout", &headers, "", 204).await;
        app.send("GET", "/api/me", SESSION, "", 401).await;
        Ok(())
    });
}
#[test]
fn gmail_and_primary_link_generations() {
    pg::test::run(async |schema| {
        let app = Server::start(setup(schema).await);
        let first = "first@gmail.example";
        let primary = "primary@icloud.example";
        app.link("gmail", "rejected@example.test", "", "", 400)
            .await;
        app.link("gmail", "legacy@icloud.example", "", "", 409)
            .await;
        app.link("gmail", "FIRST@gmail.example", "", "", 204).await;
        let b = app.s.mailbox(OWNER, first).await.unwrap();
        app.link("gmail", first, "", "", 409).await;
        app.link("gmail", first, first, "wrong", 404).await;
        app.link("gmail", first, first, &b.id, 204).await;
        assert_eq!(app.s.mailbox(OWNER, first).await.unwrap().scope, b.scope);
        let me = app
            .send(
                "GET",
                "/api/me",
                &format!("{SESSION}X-Mail-Account: {first}\r\n"),
                "",
                200,
            )
            .await;
        assert_eq!(me.field("icloud_email"), "legacy@icloud.example");
        assert!(me.body.contains(&b.id) && !me.body.contains("abcdefghijklmnop"));
        app.link("", "", first, "wrong", 404).await;
        app.link("", "", first, &b.id, 204).await;
        app.link("gmail", first, "", "", 204).await;
        assert_ne!(app.s.mailbox(OWNER, first).await.unwrap().scope, b.scope);
        let headers = format!("{SESSION}{ORIGIN}");
        app.send(
            "PUT",
            "/api/account",
            &headers,
            r#"{"email":"new@icloud.example","password":"app-specific-password"}"#,
            204,
        )
        .await;
        assert_eq!(
            app.s.mailbox_credentials(OWNER).await.unwrap().1,
            "new@icloud.example"
        );
        app.send("DELETE", "/api/account", &headers, "", 204).await;
        assert!(app.s.mailbox_credentials(OWNER).await.is_err());
        app.link("icloud", primary, "", "", 204).await;
        let p = app.s.mailbox(OWNER, primary).await.unwrap();
        assert_eq!(p.scope, OWNER);
        assert!(!p.id.is_empty());
        app.link("icloud", primary, primary, &p.id, 204).await;
        assert_eq!(app.s.mailbox(OWNER, primary).await.unwrap().id, p.id);
        let second = "second@icloud.example";
        app.link("icloud", second, "", "", 204).await;
        let extra = app.s.mailbox(OWNER, second).await.unwrap();
        assert_ne!(extra.scope, OWNER);
        app.link("", "", primary, &p.id, 204).await;
        assert!(app.s.mailbox_credentials(OWNER).await.is_err());
        app.link("", "", second, &extra.id, 204).await;
        app.link("icloud", primary, "", "", 204).await;
        app.link("", "", primary, &p.id, 404).await;
        assert_eq!(app.s.mailbox_credentials(OWNER).await.unwrap().1, primary);
        Ok(())
    });
}

#[test]
fn oauth_metadata_limits_and_retired_routes() {
    pg::test::run(async |schema| {
        let app = Server::start(setup(schema).await);
        for path in [
            "/auth/login",
            "/auth/register",
            "/auth/resend",
            "/auth/verify",
            "/auth/forgot",
            "/auth/reset",
        ] {
            let response = app
                .send(
                    if path == "/auth/verify" {
                        "GET"
                    } else {
                        "POST"
                    },
                    path,
                    "",
                    "",
                    403,
                )
                .await;
            assert_eq!(response.field("code"), "identity_required");
        }
        app.send("GET", "/api/me", "", "", 401).await;
        app.send("PUT", "/api/account", "", "", 403).await;
        app.send("POST", "/auth/logout", SESSION, "", 403).await;
        for prefix in [
            "/.well-known/oauth-authorization-server",
            "/.well-known/oauth-protected-resource",
        ] {
            let root = app.send("GET", prefix, "", "", 200).await;
            assert_eq!(root.header("Access-Control-Allow-Origin"), "*");
            assert_eq!(
                root.body,
                app.send("GET", &format!("{prefix}/mcp"), "", "", 200)
                    .await
                    .body
            );
        }
        for path in [
            "/.well-known/oauth-authorization-server/mcp",
            "/.well-known/oauth-protected-resource/mcp",
            "/oauth/register",
            "/oauth/token",
            "/oauth/revoke",
        ] {
            let res = app.send("OPTIONS", path, "", "", 204).await;
            assert_eq!(
                res.header("access-control-allow-headers"),
                "Content-Type, Authorization"
            );
        }
        app.send("GET", "/api/auth/id/login", "", "", 503).await;
        app.send("POST", "/oauth/register", "", &" ".repeat(16385), 400)
            .await;
        app.s.limit.lock().unwrap().1 = 119;
        app.send(
            "POST",
            "/oauth/register",
            "",
            r#"{"redirect_uris":["http://insecure.example/"]}"#,
            400,
        )
        .await;
        let limited = app.send("POST", "/oauth/token", FORM, "", 429).await;
        assert_eq!(limited.header("Retry-After"), "60");
        app.s.limit.lock().unwrap().0 -= Duration::from_secs(60);
        app.send("GET", "/api/auth/id/login", "", "", 503).await;
        Ok(())
    });
}
#[test]
fn oauth_registration_consent_pkce_and_replay() {
    pg::test::run(async |schema| {
        let app = Server::start(setup(schema).await);
        let registration = r#"{"redirect_uris":["https://client.test/cb?existing=value"],"client_name":"<script>test</script>{{.Token}}","token_endpoint_auth_method":"none","contacts":["a@example.test"]}"#;
        let id = app
            .send("POST", "/oauth/register", "", registration, 201)
            .await
            .field("client_id");
        let verifier = random();
        let uri = escape("https://client.test/cb?existing=value");
        let path = format!(
            "/oauth/authorize?client_id={id}&redirect_uri={uri}&response_type=code&code_challenge_method=S256&code_challenge={}&state=a%2Bb",
            hash(&verifier)
        );
        assert_eq!(
            app.send("GET", &path, "", "", 303).await.header("Location"),
            format!("/api/auth/id/login?return_to={}", escape(&path))
        );
        let get = app.send("GET", &path, SESSION, "", 200).await;
        assert_eq!(get.header("Referrer-Policy"), "same-origin");
        assert_eq!(get.header("Cache-Control"), "no-store, no-transform");
        assert_eq!(
            get.header("Content-Security-Policy"),
            "default-src 'none'; style-src 'unsafe-inline'; form-action 'self' https://client.test; frame-ancestors 'none'; base-uri 'none'"
        );
        assert!(
            get.body
                .contains("&lt;script&gt;test&lt;/script&gt;{{.Token}}")
                && !get.body.contains("<script>")
        );
        let nonce = get
            .body
            .split_once("name=\"consent\" value=\"")
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap();
        let form = format!("consent={nonce}&decision=allow");
        for origin in ["", "Origin: null\r\n", "Origin: https://evil.test\r\n"] {
            app.send(
                "POST",
                &path,
                &format!("{SESSION}{FORM}{origin}"),
                &form,
                403,
            )
            .await;
        }
        let headers = format!("{SESSION}{FORM}{ORIGIN}");
        let result = app.send("POST", &path, &headers, &form, 303).await;
        app.send("POST", &path, &headers, &form, 400).await;
        let params = Params::query(result.header("Location").split_once('?').unwrap().1);
        assert_eq!(params.get("state"), "a+b");
        assert_eq!(params.get("existing"), "value");
        let grant = format!(
            "grant_type=authorization_code&client_id={id}&redirect_uri={uri}&code={}&code_verifier=",
            params.get("code")
        );
        app.send(
            "POST",
            "/oauth/token",
            FORM,
            &format!("{grant}{}", random()),
            400,
        )
        .await;
        let valid = format!("{grant}{verifier}");
        app.send(
            "POST",
            "/oauth/token",
            FORM,
            &format!("{valid}&resource=wrong"),
            400,
        )
        .await;
        let token = app.send("POST", "/oauth/token", FORM, &valid, 200).await;
        app.send("POST", "/oauth/token", FORM, &valid, 400).await;
        app.bearer(&token.field("access_token"), 200).await;
        let refresh = format!(
            "client_id={id}&grant_type=refresh_token&refresh_token={}",
            token.field("refresh_token")
        );
        let second = app.send("POST", "/oauth/token", FORM, &refresh, 200).await;
        app.send("POST", "/oauth/token", FORM, &refresh, 400).await;
        app.send(
            "POST",
            "/oauth/revoke",
            FORM,
            &format!("token={}", token.field("access_token")),
            200,
        )
        .await;
        app.bearer(&second.field("access_token"), 401).await;
        Ok(())
    });
}

use std::sync::atomic::{AtomicU8, Ordering::SeqCst};
struct Provider {
    issuer: String,
    mode: AtomicU8,
    nonce: Mutex<String>,
    challenge: Mutex<String>,
    confidential: bool,
}
impl Provider {
    async fn start(s: &mut Service, enforce: bool) -> &'static Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let id: &'static Self = Box::leak(Box::new(Self {
            issuer: issuer.clone(),
            mode: AtomicU8::new(0),
            nonce: Default::default(),
            challenge: Default::default(),
            confidential: enforce,
        }));
        let handler = Box::leak(Box::new(async move |r: &Req<'_>, c: &mut Ctx| {
            id.handle(r, c)
        }));
        rt::spawn(async move {
            serve_on(listener, Limits::default(), handler)
                .await
                .unwrap()
        });
        let cfg = IdentityConfig {
            issuer,
            client_id: "app_mail".into(),
            client_secret: if enforce {
                "fixture".into()
            } else {
                String::new()
            },
            access_enabled: enforce,
            cookie_key: [7; 32],
        };
        s.enable_identity(cfg).await.unwrap();
        id
    }
    fn handle(&self, r: &Req<'_>, c: &mut Ctx) -> Reply {
        let issuer = &self.issuer;
        let mode = self.mode.load(SeqCst);
        if self.confidential && r.method == "POST" {
            assert_eq!(
                r.header("Authorization").unwrap(),
                format!("Basic {}", STANDARD.encode("app_mail:fixture"))
            )
        }
        let body = match r.path {
            "/.well-known/openid-configuration" => format!(
                r#"{{"issuer":"{issuer}","authorization_endpoint":"{issuer}/authorize","token_endpoint":"{issuer}/token","jwks_uri":"{issuer}/jwks"}}"#
            ),
            "/jwks" => format!(
                r#"{{"keys":[{{"kty":"RSA","kid":"test","alg":"RS256","n":"{}","e":"AQAB"}}]}}"#,
                include_str!("fixtures/modulus.txt")
            ),
            "/api/access/check" => {
                let request = Object::read(r.body).unwrap();
                let sub = request.text("user_id").unwrap();
                if mode == 2 {
                    return reply(503, "");
                }
                let allow = mode != 1;
                let reason = if allow { "group_grant" } else { "user_block" };
                format!(
                    r#"{{"client_id":"app_mail","subject":"{sub}","allowed":{allow},"reason_code":"{reason}","policy_revision":1,"lease_seconds":60}}"#
                )
            }
            "/token" => {
                let params = Params::form(r).unwrap();
                if !self.confidential {
                    assert_eq!(params.get("client_id"), "app_mail");
                    assert!(r.header("Authorization").is_none())
                }
                assert_eq!(
                    params.get("redirect_uri"),
                    format!("{BASE}/api/auth/id/callback")
                );
                assert_eq!(params.get("grant_type"), "authorization_code");
                assert_eq!(
                    hash(params.get("code_verifier")),
                    *self.challenge.lock().unwrap()
                );
                let nonce = if mode == 3 {
                    "wrong".into()
                } else {
                    self.nonce.lock().unwrap().clone()
                };
                let verified = mode != 4;
                let email = if mode == 5 {
                    "person@example.test"
                } else {
                    "New@OlegPustovit.com"
                };
                let audience = if mode == 7 { "other" } else { "app_mail" };
                let exp = if mode == 8 { 1 } else { 4102444800_i64 };
                let sub = if mode == 9 { "foreign" } else { "new-person" };
                let issuer = if mode == 10 {
                    "https://wrong.example.test"
                } else {
                    issuer
                };
                let access_hash = if mode == 11 {
                    "wrong".to_owned()
                } else {
                    URL.encode(&sha256(b"a")[..16])
                };
                let claims = format!(
                    r#"{{"iss":"{issuer}","aud":["{audience}"],"sub":"{sub}","email":"{email}","email_verified":{verified},"nonce":"{nonce}","exp":{exp},"at_hash":"{access_hash}"}}"#
                );
                let header = URL.encode(br#"{"alg":"RS256","kid":"test"}"#);
                let input = format!("{header}.{}", URL.encode(claims));
                let key =
                    ring::rsa::KeyPair::from_pkcs8(include_bytes!("fixtures/loopback-test.der"))
                        .unwrap();
                let mut sig = [0; 256];
                key.sign(
                    &ring::signature::RSA_PKCS1_SHA256,
                    &SystemRandom::new(),
                    input.as_bytes(),
                    &mut sig,
                )
                .unwrap();
                if mode == 6 {
                    sig[0] ^= 1;
                }
                format!(
                    r#"{{"access_token":"a","id_token":"{input}.{}"}}"#,
                    URL.encode(sig)
                )
            }
            _ => panic!(),
        };
        json_reply(c, 200, &body)
    }
    async fn signin(&self, app: &Server, mode: u8, status: u16) -> Response {
        self.mode.store(mode, SeqCst);
        let response = app
            .send(
                "GET",
                "/api/auth/id/login?return_to=%2Foauth%2Fauthorize%3Fclient_id%3Dx",
                "",
                "",
                303,
            )
            .await;
        let q = Params::query(response.header("Location").split_once('?').unwrap().1);
        assert_eq!(q.get("code_challenge_method"), "S256");
        assert_eq!(q.get("scope"), "openid email profile");
        *self.challenge.lock().unwrap() = q.get("code_challenge").to_owned();
        *self.nonce.lock().unwrap() = q.get("nonce").to_owned();
        let flow = response.cookie("__Host-idclient-flow");
        assert!(flow.ends_with("; Path=/; Max-Age=600; HttpOnly; Secure; SameSite=Lax"));
        let cookie = format!(
            "Cookie: {}; __Host-mail_session=go-session\r\n",
            flow.split(';').next().unwrap()
        );
        let url = format!(
            "/api/auth/id/callback?code=example&state={}",
            q.get("state")
        );
        app.send("GET", &format!("{url}&code=duplicate"), &cookie, "", 403)
            .await;
        let result = app.send("GET", &url, &cookie, "", status).await;
        assert!(result.cookie("__Host-idclient-flow").contains("Max-Age=0"));
        result
    }
}
#[test]
fn signed_oidc_and_browser_logout() {
    pg::test::run(async |schema| {
        let mut service = setup(schema).await;
        let id = Provider::start(&mut service, false).await;
        let app = Server::start(service);
        app.send(
            "GET",
            "/api/auth/id/login?return_to=%2F%2Fother.test",
            "",
            "",
            400,
        )
        .await;
        for mode in [3, 4, 5, 6, 7, 8, 10, 11] {
            id.signin(&app, mode, 403).await;
        }
        let signed = id.signin(&app, 0, 303).await;
        assert_eq!(signed.header("Location"), "/oauth/authorize?client_id=x");
        assert!(record("go-session", "session").await.is_err());
        let value = signed.cookie(SESSION_COOKIE);
        assert!(value.contains("; Path=/; Max-Age=604800; HttpOnly; Secure; SameSite=Lax"));
        let cookie = format!("Cookie: {}\r\n", value.split(';').next().unwrap());
        app.send("POST", "/api/auth/id/logout", &cookie, "", 403)
            .await;
        assert_eq!(
            app.send("GET", "/api/me", &cookie, "", 200)
                .await
                .field("email"),
            "new@olegpustovit.com"
        );
        let logout = app
            .send(
                "POST",
                "/api/auth/id/logout",
                &format!("{cookie}{ORIGIN}"),
                "",
                303,
            )
            .await;
        assert_eq!(logout.header("Clear-Site-Data"), "\"storage\"");
        app.send("GET", "/api/me", &cookie, "", 401).await;
        id.signin(&app, 4, 303).await;
        id.signin(&app, 9, 403).await;
        Ok(())
    });
}
#[test]
fn access_fresh_callback_revocation_outage_and_recovery() {
    pg::test::run(async |schema| {
        let mut service = setup(schema).await;
        let id = Provider::start(&mut service, true).await;
        let app = Server::start(service);
        id.signin(&app, 1, 403).await;
        assert!(matches!(
            app.s.subject("new@olegpustovit.com").await,
            Err(Error::AccessDenied)
        ));
        let signed = id.signin(&app, 0, 303).await;
        let cookie = format!(
            "Cookie: {}\r\n",
            signed.cookie(SESSION_COOKIE).split(';').next().unwrap()
        );
        app.send("GET", "/api/me", &cookie, "", 200).await;
        app.bearer("go-access", 200).await;
        for (mode, status) in [(1, 403), (2, 503)] {
            id.mode.store(mode, SeqCst);
            app.send("POST", "/oauth/token", FORM, REFRESH, status)
                .await;
            assert!(record("go-refresh", "refresh").await.is_ok());
            app.send("GET", "/api/me", &cookie, "", status).await;
            app.bearer("go-access", status).await;
            assert!(app.s.mailbox_credentials(OWNER).await.is_err());
            assert!(
                app.s
                    .watch_access(OWNER, async { panic!("denied work started") })
                    .await
                    .is_err()
            );
        }
        id.mode.store(0, SeqCst);
        app.send("POST", "/oauth/token", FORM, REFRESH, 200).await;
        assert!(record("go-refresh", "refresh").await.is_err());
        for sub in ["", "foreign"] {
            let legacy = issue("session", OWNER, sub, "", 3600).await.unwrap();
            app.send(
                "GET",
                "/api/me",
                &format!("Cookie: {SESSION_COOKIE}={legacy}\r\n"),
                "",
                403,
            )
            .await;
        }
        id.mode.store(1, SeqCst);
        app.send(
            "POST",
            "/api/auth/id/logout",
            &format!("{cookie}{ORIGIN}"),
            "",
            303,
        )
        .await;
        Ok(())
    });
}

#[test]
fn first_signins_converge_and_one_refresh_wins() {
    pg::test::run(async |schema| {
        let app = Server::start(setup(schema).await);
        let results = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        for _ in 0..8 {
            let results = results.clone();
            let s = app.s;
            rt::spawn(async move {
                let binding = s
                    .resolve("concurrent", "race@olegpustovit.com", true)
                    .await
                    .unwrap();
                results.borrow_mut().push(binding);
            });
        }
        while results.borrow().len() != 8 {
            rt::sleep(Duration::from_millis(1)).await;
        }
        assert!(
            results
                .borrow()
                .iter()
                .all(|owner| owner == "race@olegpustovit.com")
        );
        let request = format!(
            "POST /oauth/token HTTP/1.1\r\nHost: mail.example.com\r\nConnection: close\r\n{FORM}Content-Length: {}\r\n\r\n{REFRESH}",
            REFRESH.len()
        );
        let mut clients = Vec::new();
        for _ in 0..4 {
            clients.push(rt::Io::connect(app.addr).await?);
        }
        for io in &clients {
            io.write(request.as_bytes(), b"").await?;
        }
        let mut codes = Vec::new();
        for io in clients {
            let mut answer = Vec::new();
            while io.read(&mut answer, 1).await? != 0 {}
            codes.push(
                std::str::from_utf8(&answer)
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .parse::<u16>()
                    .unwrap(),
            );
        }
        codes.sort();
        assert_eq!(codes, [200, 400, 400, 400]);
        Ok(())
    });
}
