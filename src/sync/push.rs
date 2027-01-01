//! RFC 8291 single-record Web Push and RFC 8292 VAPID. The long-lived
//! signing key is never used for message encryption.
use super::*;
use super::{
    outbox::{now, open},
    rules::address,
};
use crate::publichttp;
use data_encoding::BASE64URL_NOPAD as URL;
use ring::{
    aead, agreement, hkdf,
    rand::{SecureRandom, SystemRandom},
    signature::{self, EcdsaKeyPair, KeyPair},
};
use store::sql;

fn crypto<T>(_: T) -> Error {
    Error::Invalid("invalid push key")
}
fn generate() -> Result<(String, String)> {
    let rng = SystemRandom::new();
    let alg = &signature::ECDSA_P256_SHA256_FIXED_SIGNING;
    let der = EcdsaKeyPair::generate_pkcs8(alg, &rng).map_err(crypto)?;
    let pair = EcdsaKeyPair::from_pkcs8(alg, der.as_ref(), &rng).map_err(crypto)?;
    // Go persists the raw P-256 scalar, not PKCS#8. Re-import it with the
    // public point before storing so a changed ring encoding fails closed.
    let scalar = der.as_ref().get(36..68).ok_or_else(|| crypto(()))?;
    let public = pair.public_key().as_ref();
    EcdsaKeyPair::from_private_key_and_public_key(alg, scalar, public, &rng).map_err(crypto)?;
    Ok((URL.encode(public), URL.encode(scalar)))
}
fn authorization(
    origin: &str,
    subject: &str,
    public: &str,
    private: &[u8],
    seconds: i64,
) -> Result<String> {
    let rng = SystemRandom::new();
    let pair = EcdsaKeyPair::from_private_key_and_public_key(
        &signature::ECDSA_P256_SHA256_FIXED_SIGNING,
        &URL.decode(private).map_err(crypto)?,
        &URL.decode(public.as_bytes()).map_err(crypto)?,
        &rng,
    )
    .map_err(crypto)?;
    let mut claims = Doc::default();
    claims.set("aud", origin);
    claims.set("sub", subject);
    claims.set_raw("exp", &(seconds + 12 * 3600).to_string())?;
    let signed = format!(
        "{}.{}",
        URL.encode(br#"{"alg":"ES256","typ":"JWT"}"#),
        URL.encode(claims.json().as_bytes())
    );
    let sig = pair.sign(&rng, signed.as_bytes()).map_err(crypto)?;
    Ok(format!(
        "vapid t={signed}.{}, k={public}",
        URL.encode(sig.as_ref())
    ))
}

struct Length(usize);
impl hkdf::KeyType for Length {
    fn len(&self) -> usize {
        self.0
    }
}
fn expand<const N: usize>(key: &hkdf::Prk, info: &[&[u8]]) -> Result<[u8; N]> {
    let mut out = [0; N];
    key.expand(info, Length(N))
        .map_err(crypto)?
        .fill(&mut out)
        .map_err(crypto)?;
    Ok(out)
}
fn record(
    shared: &[u8],
    auth: &[u8],
    ua: &[u8],
    server: &[u8],
    salt: &[u8; 16],
    plain: &[u8],
    pad: bool,
) -> Result<Vec<u8>> {
    const RS: u32 = 4096;
    const HEADER: usize = 16 + 4 + 1 + 65;
    let secret = hkdf::Salt::new(hkdf::HKDF_SHA256, auth).extract(shared);
    let ikm = expand::<32>(&secret, &[b"WebPush: info\0", ua, server])?;
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(&ikm);
    let cek = expand::<16>(&prk, &[b"Content-Encoding: aes128gcm\0"])?;
    let nonce = expand::<12>(&prk, &[b"Content-Encoding: nonce\0"])?;
    let aead =
        aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_128_GCM, &cek).map_err(crypto)?);
    let mut out = Vec::with_capacity(RS as usize);
    out.extend(salt);
    out.extend(RS.to_be_bytes());
    out.push(65);
    out.extend(server);
    if out.len() != HEADER || plain.len() > RS as usize - HEADER - 17 {
        return Err(Error::Invalid("push message too large"));
    }
    out.extend(plain);
    out.push(2);
    if pad {
        out.resize(RS as usize - 16, 0);
    }
    let tag = aead
        .seal_in_place_separate_tag(
            aead::Nonce::assume_unique_for_key(nonce),
            aead::Aad::empty(),
            &mut out[HEADER..],
        )
        .map_err(crypto)?;
    out.extend(tag.as_ref());
    Ok(out)
}
struct Subscription {
    endpoint: String,
    auth: [u8; 16],
    ua: [u8; 65],
    mailbox_id: String,
}
impl Subscription {
    fn parse(d: &Doc) -> Result<Self> {
        let endpoint = d.text("endpoint");
        publichttp::endpoint(&endpoint, true).map_err(|e| {
            if e == publichttp::Error::Private {
                Error::Invalid("private push endpoint")
            } else {
                Error::Invalid("invalid push endpoint")
            }
        })?;
        let keys = Doc::parse(d.raw("keys").unwrap_or("{}"))?;
        let auth = URL
            .decode(keys.text("auth").as_bytes())
            .ok()
            .and_then(|b| b.try_into().ok())
            .ok_or(Error::Invalid("invalid push authentication"))?;
        let ua = URL
            .decode(keys.text("p256dh").as_bytes())
            .map_err(crypto)?
            .try_into()
            .map_err(crypto)?;
        Ok(Self {
            endpoint,
            auth,
            ua,
            mailbox_id: d.text("mailboxId"),
        })
    }
    fn agree<T>(&self, f: impl FnOnce(&[u8], &[u8]) -> Result<T>) -> Result<T> {
        let key =
            agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &SystemRandom::new())
                .map_err(crypto)?;
        let public = key.compute_public_key().map_err(crypto)?;
        let peer = agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, self.ua);
        agreement::agree_ephemeral(key, &peer, |shared| f(shared, public.as_ref()))
            .map_err(crypto)?
    }
    fn encrypt(&self, plain: &[u8]) -> Result<Vec<u8>> {
        let mut salt = [0; 16];
        SystemRandom::new().fill(&mut salt).map_err(crypto)?;
        self.agree(|shared, server| {
            record(shared, &self.auth, &self.ua, server, &salt, plain, true)
        })
    }
    fn serialize(&self, mailbox: &str) -> Result<String> {
        let mut keys = Doc::default();
        keys.set("auth", &URL.encode(&self.auth));
        keys.set("p256dh", &URL.encode(&self.ua));
        let mut sub = Doc::default();
        sub.set("endpoint", &self.endpoint);
        sub.set_raw("keys", &keys.json())?;
        if !mailbox.is_empty() {
            sub.set("mailboxId", mailbox);
        }
        Ok(sub.json())
    }
}
fn public_device(id: &str, name: &str, zone: &str, error: &str) -> Doc {
    let mut d = Doc::default();
    d.set("id", id);
    d.set("name", name);
    d.set("zone", zone);
    if !error.is_empty() {
        d.set("error", error);
    }
    d
}
async fn clock(zone: &str) -> Result<String> {
    if zone.len() > 100 {
        return Err(Error::Invalid("invalid time zone"));
    }
    if matches!(zone, "UTC" | "" | "Local") {
        return Ok(super::outbox::stamp(now())[11..16].to_owned());
    }
    let mut result = None;
    sql::zone_clock(&mut *pg::get().await?, zone, |r| {
        result = Some(r.clock.to_owned())
    })
    .await?;
    result.ok_or(Error::Invalid("invalid time zone"))
}
fn wants(p: &Doc, account: &str, m: &Doc, time: &str) -> Result<bool> {
    if m.raw("unread") != Some("true") || p.text("notifications") == "none" {
        return Ok(false);
    }
    if p.raw("quietHours") == Some("true") {
        let start = p.text("quietStart");
        let end = p.text("quietEnd");
        let late = time >= start.as_str();
        let early = time < end.as_str();
        if if start < end {
            late && early
        } else {
            late || early
        } {
            return Ok(false);
        }
    }
    if p.text("notifications") == "all" {
        return Ok(true);
    }
    let from = address(&m.text("from"));
    if p.strings("vip")?
        .iter()
        .any(|a| address(a).eq_ignore_ascii_case(&from))
    {
        return Ok(true);
    }
    if !m.text("listId").is_empty() {
        return Ok(false);
    }
    let aliases = match p.raw("identities") {
        None | Some("null") => vec![],
        Some(s) => Doc::array(s)?,
    };
    Ok(m.strings("to")?.iter().any(|to| {
        let a = address(to);
        a.eq_ignore_ascii_case(account)
            || aliases
                .iter()
                .any(|id| a.eq_ignore_ascii_case(&id.text("address")))
    }))
}
fn cut(s: &str, n: usize) -> String {
    if let Some((end, _)) = s.char_indices().nth(n) {
        format!("{}…", &s[..end])
    } else {
        s.into()
    }
}
struct Device {
    id: String,
    owner: String,
    account: String,
    session: String,
    zone: String,
    encrypted: Vec<u8>,
    cursor: i64,
}
impl Device {
    async fn drop_subscription(&self) -> Result<()> {
        sql::drop_device(
            &mut *pg::get().await?,
            &self.id,
            &self.owner,
            &self.session,
            &self.encrypted,
        )
        .await?;
        Ok(())
    }
    fn payload(&self, m: &Doc, key: &str, unread: u32, mailbox: &str) -> Result<String> {
        let mut data = Doc::default();
        data.set("folder", &m.text("folder"));
        data.set("id", &m.text("id"));
        data.set_raw("validity", m.raw("uidValidity").unwrap_or("0"))?;
        data.set("account", &self.account);
        data.set("owner", auth::mailbox_owner(&self.owner));
        let mailbox = if mailbox.is_empty() {
            auth::mailbox_id(&self.owner)
        } else {
            mailbox
        };
        if !mailbox.is_empty() {
            data.set("mailboxId", mailbox);
        }
        let mut d = Doc::default();
        d.set("title", &cut(&m.text("from"), 120));
        d.set("body", &cut(&m.text("subject"), 300));
        d.set("tag", key);
        d.set_raw("unread", &unread.to_string())?;
        d.set_raw("data", &data.json())?;
        Ok(d.json())
    }
}
impl Service {
    async fn push_keys(&self) -> Result<(String, Vec<u8>)> {
        let mut keys = None;
        let mut db = pg::get().await?;
        sql::keys(&mut db, |r| {
            keys = Some((r.public.to_owned(), r.private.to_vec()))
        })
        .await?;
        if let Some(pair) = keys {
            return Ok(pair);
        }
        let (public, private) = generate()?;
        sql::insert_keys(
            &mut db,
            &public,
            &auth::seal(self.key(), b"", private.as_bytes()),
        )
        .await?;
        sql::keys(&mut db, |r| {
            keys = Some((r.public.to_owned(), r.private.to_vec()))
        })
        .await?;
        keys.ok_or(store::Error::Missing.into())
    }
    pub async fn push_public_key(&self) -> Result<String> {
        Ok(self.push_keys().await?.0)
    }
    pub async fn push_devices(&self, owner: &str) -> Result<Vec<Doc>> {
        let account = self.account(owner).await?;
        let mut devices = vec![];
        sql::devices(&mut *pg::get().await?, owner, &account, |r| {
            devices.push(public_device(r.id, r.name, r.zone, r.error))
        })
        .await?;
        Ok(devices)
    }
    pub async fn save_push_device(
        &self,
        owner: &str,
        session: &str,
        registration: &Doc,
        mailbox_id: &str,
    ) -> Result<Doc> {
        let sub = Subscription::parse(&Doc::parse(
            registration.raw("subscription").unwrap_or("{}"),
        )?)?;
        sub.agree(|_, _| Ok(()))?;
        let name = registration.text("name");
        let zone = registration.text("zone");
        if name.is_empty() || name.len() > 100 || name.contains(['\n', '\r', '\0']) {
            return Err(Error::Invalid("invalid device name"));
        }
        clock(&zone).await?;
        if self.push_subject().is_empty() {
            return Err(Error::Invalid("push unavailable"));
        }
        if !self
            .auth()
            .active_session(auth::mailbox_owner(owner), session)
            .await?
        {
            return Err(Error::Invalid("session expired"));
        }
        let mut writer = store::write(owner).await;
        let account = self.account(owner).await?;
        let encrypted = auth::seal(self.key(), b"", sub.serialize(mailbox_id)?.as_bytes());
        let (id, _) = writer
            .save_device(
                &mut *pg::get().await?,
                &account,
                store::Device {
                    endpoint: &sub.endpoint,
                    session,
                    name: &name,
                    zone: &zone,
                    encrypted: &encrypted,
                    now: now(),
                },
            )
            .await?;
        Ok(public_device(&id, &name, &zone, ""))
    }
    pub async fn remove_push_device(&self, owner: &str, id: &str) -> Result<()> {
        let account = self.account(owner).await?;
        sql::remove_device(&mut *pg::get().await?, id, owner, &account).await?;
        Ok(())
    }
    async fn send_push(
        &self,
        d: &Device,
        subject: &str,
        m: &Doc,
        key: &str,
        post: impl AsyncFn(&str, &[(&str, &str)], &[u8]) -> std::result::Result<u16, publichttp::Error>,
    ) -> Result<u16> {
        let (public, mut private) = self.push_keys().await?;
        let scalar = auth::open(self.key(), b"", &mut private)
            .ok_or(Error::Invalid("invalid encrypted mail"))?;
        let sub = Subscription::parse(&open(self.key(), d.encrypted.clone())?)?;
        let mut unread = 0u32;
        for f in self.folders(&d.owner, &d.account).await? {
            if f.text("role") == "inbox" || f.text("name").eq_ignore_ascii_case("INBOX") {
                unread = unread.wrapping_add(
                    f.raw("unread")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or_default(),
                );
            }
        }
        let plain = d.payload(m, key, unread, &sub.mailbox_id)?;
        let topic = key.get(..32).ok_or(Error::Invalid("invalid message key"))?;
        let origin = publichttp::endpoint(&sub.endpoint, true)
            .map_err(crypto)?
            .origin();
        let header = authorization(
            &origin,
            subject,
            &public,
            scalar,
            now().unix_micros() / 1_000_000,
        )?;
        let encrypted = sub.encrypt(plain.as_bytes())?;
        // The encrypted payload changes on every registration, even in the same session.
        if sql::current_device(
            &mut *pg::get().await?,
            &d.id,
            &d.owner,
            &d.session,
            &d.encrypted,
            |_| {},
        )
        .await?
            == 0
        {
            return Ok(410);
        }
        Ok(post(
            &sub.endpoint,
            &[
                ("Authorization", &header),
                ("Content-Encoding", "aes128gcm"),
                ("Content-Type", "application/octet-stream"),
                ("TTL", "300"),
                ("Topic", topic),
                ("Urgency", "normal"),
            ],
            &encrypted,
        )
        .await
        .unwrap_or_default())
    }
    async fn push_device(
        &self,
        d: &Device,
        subject: &str,
        post: impl AsyncFn(&str, &[(&str, &str)], &[u8]) -> std::result::Result<u16, publichttp::Error>,
    ) -> Result<()> {
        let valid = self
            .auth()
            .active_session(auth::mailbox_owner(&d.owner), &d.session)
            .await?;
        if self.account(&d.owner).await? != d.account || !valid {
            return d.drop_subscription().await;
        }
        let p = self.preferences(&d.owner).await?;
        let (arrivals, reach) =
            store::push_window(&mut *pg::get().await?, &d.owner, &d.account, d.cursor).await?;
        let mut cursor = d.cursor;
        let mut next = Timestamp(now().0 + 2_000_000);
        let mut error = "";
        for arrival in arrivals {
            let time = now();
            if arrival.message && time.0.saturating_sub(arrival.at.0) < 300_000_000 {
                let mut current = None;
                sql::message(
                    &mut *pg::get().await?,
                    &d.owner,
                    &d.account,
                    &arrival.key,
                    |r| current = Some(r.metadata()),
                )
                .await?;
                if let Some(m) = current.transpose()?
                    && wants(&p, &d.account, &m, &clock(&d.zone).await?)?
                {
                    match self.send_push(d, subject, &m, &arrival.key, &post).await? {
                        404 | 410 => return d.drop_subscription().await,
                        200..=299 => (),
                        _ => {
                            next = Timestamp(time.0 + 60_000_000);
                            error = "Push delivery failed; retrying.";
                            break;
                        }
                    }
                }
            }
            cursor = arrival.seq;
        }
        if error.is_empty() {
            cursor = reach;
        }
        sql::advance_device(
            &mut *pg::get().await?,
            &d.id,
            &d.owner,
            &d.session,
            cursor,
            next,
            error,
            &d.encrypted,
        )
        .await?;
        Ok(())
    }
    pub(super) async fn run_push(&self) -> Result<()> {
        let subject = self.push_subject();
        if subject.is_empty() {
            return Ok(());
        }
        let mut devices = vec![];
        sql::due_devices(&mut *pg::get().await?, |r| {
            devices.push(Device {
                id: r.id.into(),
                owner: r.owner.into(),
                account: r.account.into(),
                session: r.session.into(),
                zone: r.zone.into(),
                encrypted: r.payload.to_vec(),
                cursor: r.cursor,
            })
        })
        .await?;
        for d in devices {
            if self
                .owner_work(&d.owner, self.push_device(&d, &subject, publichttp::post))
                .await
                .is_err()
            {
                sql::push_unavailable(
                    &mut *pg::get().await?,
                    &d.id,
                    &d.owner,
                    &d.session,
                    &d.encrypted,
                )
                .await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn decode(s: &str) -> Vec<u8> {
        URL.decode(s.as_bytes()).unwrap()
    }
    #[test]
    fn rfc8291_appendix_a() -> Result<()> {
        let encrypted = record(
            &decode("kyrL1jIIOHEzg3sM2ZWRHDRB62YACZhhSlknJ672kSs"),
            &decode("BTBZMqHH6r4Tts7J_aSIgg"),
            &decode(
                "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
            ),
            &decode(
                "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8",
            ),
            &decode("DGv6ra1nlYgDCS1FRnbzlw").try_into().unwrap(),
            b"When I grow up, I want to be a watermelon",
            false,
        )?;
        assert_eq!(
            URL.encode(&encrypted),
            concat!(
                "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27ml",
                "mlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPT",
                "pK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
            )
        );
        Ok(())
    }
    // Synthetic Go 1.26 crypto/ecdh, crypto/hkdf, crypto/aes and cipher.NewGCM fixture.
    const UA: &str =
        "BG_wO5SSQc4drdQ1GeaWDgqFtBppoFwygQOqK84VlMoWPE91OlW_AdxT9sCwx-7ni0DG_30lqW4igrmJzvccFEo";
    const SERVER: &str =
        "BFUPRxAD89-Xw99QaseX9nIfsaH7e49vg9IkSYplyI4kE2CT1wEuUJpzcVy9CwCjzA_0tcAbP_oZarH7MnA2uOY";
    #[test]
    fn go_push_record_and_persisted_vapid_key() -> Result<()> {
        let bytes = record(
            &decode("60WaazDXDrTA3c006pbtWej40YQ8It2JWrYDqhPZqB0"),
            &[3; 16],
            &decode(UA),
            &decode(SERVER),
            &[7; 16],
            b"Fixture from Go",
            true,
        )?;
        assert_eq!(bytes.len(), 4096);
        assert_eq!(
            URL.encode(&pg::sha256(&bytes)),
            "h-jPY6Pe08gr0MfsVjzVnESpYNBYZkKWd6EpMICsnSo"
        );
        let mut stored = decode(
            "BAQEBAQEBAQEBAQEzmsA94er5rLnRKGwiDIqJLyc98YnODx_t3oosgs3jNi7r518PqeixgqsHOFmIF_2LboSFsU5K9nDeX4",
        );
        let raw = auth::open(&[5; 32], b"", &mut stored).unwrap();
        verify(SERVER, raw)?;
        let (public, private) = generate()?;
        verify(&public, private.as_bytes())?;
        Ok(())
    }
    fn verify(public: &str, private: &[u8]) -> Result<()> {
        let token = authorization(
            "https://push.example.test",
            "https://mail.example.test",
            public,
            private,
            1234,
        )?;
        let (jwt, k) = token
            .strip_prefix("vapid t=")
            .unwrap()
            .split_once(", k=")
            .unwrap();
        assert_eq!(k, public);
        let (signed, sig) = jwt.rsplit_once('.').unwrap();
        signature::UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_FIXED, decode(public))
            .verify(signed.as_bytes(), &decode(sig))
            .unwrap();
        let claims =
            Doc::parse(std::str::from_utf8(&decode(signed.split_once('.').unwrap().1)).unwrap())?;
        assert_eq!(claims.text("aud"), "https://push.example.test");
        assert_eq!(claims.raw("exp"), Some("44434"));
        Ok(())
    }
    #[test]
    fn retries_do_not_consume_arrivals_or_keep_dead_devices() {
        pg::test::run(async |schema| {
            let s = super::super::outbox::tests::service(schema).await;
            let mut db = schema.connect().await?;
            let subject = "https://mail.example.test";
            let account = "me@example.test";
            s.configure_push(subject);
            let public = s.push_public_key().await.unwrap();
            assert_eq!(public, s.push_public_key().await.unwrap());
            let sub = Subscription {
                endpoint: "https://push.example.test/opaque".into(),
                ua: decode(UA).try_into().unwrap(),
                auth: [0; 16],
                mailbox_id: String::new(),
            };
            let mut registration = Doc::default();
            registration
                .set_raw("subscription", &sub.serialize("").unwrap())
                .unwrap();
            registration.set("name", "Test");
            registration.set("zone", "Europe/Zagreb");
            assert!(clock("missing/timezone").await.is_err());
            crate::db::auth::put(&mut db, "session", "session", "o", "", "{}", 3600).await?;
            let device = s
                .save_push_device("o", "session", &registration, "primary")
                .await
                .unwrap();
            assert!(!device.json().contains("opaque"));
            let id = device.text("id");
            sql::due_devices(&mut db, |_| panic!("no news yet")).await?;
            s.patch_preferences("o", &Doc::parse(r#"{"notifications":"all"}"#).unwrap())
                .await
                .unwrap();
            let key = store::message_key("o", account, "INBOX", 7, "42");
            let mut m=Doc::parse(r#"{"_owner":"o","_account":"me@example.test","id":"42","uidValidity":7,"folder":"INBOX","date":"2026-01-01T00:00:00Z","unread":true,"subject":"private subject"}"#).unwrap();
            m.set("key", &key);
            let mut change = store::Change::put("msg", &key, m);
            change.arrival = true;
            let seq = store::write("o")
                .await
                .commit(&mut db, account, "imap", "", &mut [change])
                .await
                .unwrap();
            let mut cipher = vec![];
            sql::due_devices(&mut db, |r| cipher = r.payload.to_vec()).await?;
            assert!(!cipher.windows(6).any(|s| s == b"opaque"));
            assert_eq!(
                open(s.key(), cipher.clone()).unwrap().text("mailboxId"),
                "primary"
            );
            let mut d = Device {
                id,
                owner: "o".into(),
                session: "session".into(),
                cursor: 0,
                account: account.into(),
                zone: "Europe/Zagreb".into(),
                encrypted: cipher,
            };
            for (code, expected, cursor) in [(500, 1, 0), (201, 1, seq), (201, 0, seq), (410, 1, 0)]
            {
                if code == 410 {
                    d.cursor = 0;
                }

                let counter = std::cell::Cell::new(0);
                s.push_device(&d, subject, async |url, headers, bytes| {
                    assert_eq!(url, sub.endpoint);
                    assert_eq!(bytes.len(), 4096);
                    assert!(!bytes.windows(15).any(|s| s == b"private subject"));
                    for h in [
                        ("TTL", "300"),
                        ("Urgency", "normal"),
                        ("Content-Encoding", "aes128gcm"),
                        ("Topic", &key[..32]),
                    ] {
                        assert!(headers.contains(&h));
                    }
                    assert!(
                        headers
                            .iter()
                            .any(|(k, v)| *k == "Authorization" && v.starts_with("vapid t="))
                    );
                    counter.set(counter.get() + 1);
                    Ok(code)
                })
                .await
                .unwrap();
                assert_eq!(counter.get(), expected);
                let count = sql::devices(&mut db, "o", account, |r| {
                    assert_eq!(r.cursor, cursor);
                    d.cursor = r.cursor;
                    assert_eq!(r.error.is_empty(), code != 500);
                    if code == 500 {
                        assert!(r.next_attempt.0 > now().0 + 50_000_000);
                    }
                })
                .await?;
                assert_eq!(count, u32::from(code != 410));
            }
            s.save_push_device("o", "session", &registration, "primary")
                .await
                .unwrap();
            // A device removed after the due-device scan must not receive more arrivals.
            let calls = Cell::new(0);
            s.push_device(&d, subject, async |_, _, _| {
                calls.set(calls.get() + 1);
                Ok(201)
            })
            .await
            .unwrap();
            assert_eq!(calls.get(), 0);
            // A late 410 for the previous registration must not delete its replacement.
            d.drop_subscription().await.unwrap();
            assert_eq!(s.push_devices("o").await.unwrap().len(), 1);
            crate::db::auth::logout(&mut db, "session").await?;
            s.run_push().await.unwrap();
            assert!(s.push_devices("o").await.unwrap().is_empty());
            Ok(())
        });
    }
    #[test]
    fn quiet_hours_and_validation() -> Result<()> {
        let mut p = Doc::parse(
            r#"{"quietHours":true,"quietStart":"22:00","quietEnd":"07:30","notifications":"vip","vip":["vip@example.com"]}"#,
        )?;
        let mut m = Doc::parse(r#"{"from":"VIP <vip@example.com>","unread":true}"#)?;
        for (clock, expected) in [
            ("21:59", true),
            ("22:00", false),
            ("07:29", false),
            ("07:30", true),
        ] {
            assert_eq!(wants(&p, "me@example.com", &m, clock)?, expected);
        }
        p.set_raw("quietHours", "false")?;
        m.set("from", "other@example.com");
        m.set_strings("to", &["Me <me@example.com>".into()]);
        assert!(wants(&p, "me@example.com", &m, "00:00")?);
        m.set("listId", "list");
        assert!(!wants(&p, "me@example.com", &m, "00:00")?);
        let sub = Subscription {
            endpoint: "https://push.example.test/send".into(),
            ua: decode(UA).try_into().unwrap(),
            auth: [0; 16],
            mailbox_id: "".into(),
        };
        let mut d = Doc::parse(&sub.serialize("linked")?)?;
        let parsed = Subscription::parse(&d)?;
        assert_eq!(parsed.mailbox_id, "linked");
        assert_eq!(parsed.encrypt(b"test")?.len(), 4096);
        for raw in [
            "http://example.test/a",
            "https://user:pass@example.test/a",
            "https://example.test:444/a",
            "https://example.test/a#fragment",
            "https://127.0.0.1/a",
            "file:///a",
        ] {
            d.set("endpoint", raw);
            assert!(Subscription::parse(&d).is_err());
        }
        let bad = Subscription { ua: [0; 65], ..sub };
        assert!(bad.agree(|_, _| Ok(())).is_err());
        Ok(())
    }
}
