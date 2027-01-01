//! Test destinations are read before starting the runtime, including for stdio.
#[cfg(feature = "parity")]
mod fixtures {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use std::{
        env,
        fs::File,
        io::{self, Read},
        net::{Ipv4Addr, SocketAddr},
        path::Path,
        sync::OnceLock,
    };
    pub struct TestMail {
        pub imap: SocketAddr,
        pub smtp: SocketAddr,
        /// DER certificate, never used in place of normal provider hostname checks.
        pub ca: Vec<u8>,
    }
    static MAIL: OnceLock<TestMail> = OnceLock::new();
    pub fn test_mail() -> Option<&'static TestMail> {
        MAIL.get()
    }
    fn invalid() -> io::Error {
        io::Error::other(
            "mail fixtures require both 127.0.0.1:port addresses and an absolute PEM root file",
        )
    }
    fn address(value: &str) -> io::Result<SocketAddr> {
        value
            .parse::<SocketAddr>()
            .ok()
            .filter(|v| v.ip() == Ipv4Addr::LOCALHOST && v.port() != 0)
            .ok_or_else(invalid)
    }
    fn certificate(pem: &str) -> io::Result<Vec<u8>> {
        let content = pem
            .trim()
            .strip_prefix("-----BEGIN CERTIFICATE-----")
            .and_then(|v| v.strip_suffix("-----END CERTIFICATE-----"))
            .ok_or_else(invalid)?;
        let der = STANDARD
            .decode(content.split_ascii_whitespace().collect::<String>())
            .map_err(|_| invalid())?;
        if der.is_empty() {
            return Err(invalid());
        }
        Ok(der)
    }
    pub fn init() -> io::Result<()> {
        let keys = [
            "MAIL_TEST_IMAP_ADDR",
            "MAIL_TEST_SMTP_ADDR",
            "MAIL_TEST_CA_FILE",
        ];
        if keys.iter().all(|k| env::var_os(k).is_none()) {
            return Ok(());
        }
        let [imap, smtp, ca] = keys.map(|k| env::var(k).unwrap_or_default());
        let (imap, smtp) = (address(&imap)?, address(&smtp)?);
        if !Path::new(&ca).is_absolute() {
            return Err(invalid());
        }
        let mut pem = String::new();
        File::open(ca)?.take(65537).read_to_string(&mut pem)?;
        if pem.len() > 65536 {
            return Err(invalid());
        }
        MAIL.set(TestMail {
            imap,
            smtp,
            ca: certificate(&pem)?,
        })
        .map_err(|_| invalid())
    }
    #[test]
    fn test_endpoints_are_literal_and_local() {
        assert!(address("127.0.0.1:1234").is_ok());
        for raw in [
            "127.0.0.1:0",
            "127.0.0.2:1",
            "localhost:993",
            "[::1]:1",
            "8.8.8.8:1",
            "",
        ] {
            assert!(address(raw).is_err())
        }
        assert_eq!(
            certificate("-----BEGIN CERTIFICATE-----\r\nAQID\n-----END CERTIFICATE-----\n")
                .unwrap(),
            [1, 2, 3]
        );
        assert!(certificate("not PEM").is_err());
    }
}
#[cfg(feature = "parity")]
pub use fixtures::{init, test_mail};

use std::{env, io};
pub fn setting(primary: &str, tooling: &str) -> String {
    env::var(primary)
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| env::var(tooling).ok())
        .unwrap_or_default()
}

pub fn database(raw: &str) -> io::Result<String> {
    let (base, query) = raw.split_once('?').unwrap_or((raw, ""));
    if base.is_empty() {
        return Err(io::Error::other("MAIL_POSTGRES_URI is required"));
    }
    let mut url = base.to_owned();
    let mut pool = false;
    let invalid = || io::Error::other("invalid MAIL_POSTGRES_URI option");
    for pair in query.split('&').filter(|v| !v.is_empty()) {
        let (key, value) = pair.split_once('=').ok_or_else(invalid)?;
        let key = crate::auth::decode(key, true).ok_or_else(invalid)?;
        let value = crate::auth::decode(value, true).ok_or_else(invalid)?;
        match key.as_str() {
            "sslmode" => match value.as_str() {
                "disable" | "allow" | "prefer" => (),
                "require" | "verify-ca" | "verify-full" => {
                    return Err(io::Error::other(format!(
                        "sslmode={value} requires PostgreSQL TLS, unavailable in mote-pg"
                    )));
                }
                _ => return Err(io::Error::other("invalid sslmode")),
            },
            "search_path"
                if !url.contains('?')
                    && !value.is_empty()
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b',')) =>
            {
                url.push_str("?search_path=");
                url.push_str(&value)
            }
            k if k.starts_with("pool_") => pool = true,
            k if k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') => {
                return Err(io::Error::other(format!(
                    "unsupported PostgreSQL option: {k}"
                )));
            }
            _ => return Err(invalid()),
        }
    }
    if pool {
        mote::log::event("warn", "ignoring pgxpool options; using mote-pg pool", &[])
    }
    Ok(url)
}
#[test]
fn postgres_options_do_not_leak_or_downgrade_required_tls() {
    let base = "postgres://user:secret@localhost/db";
    for mode in ["disable", "allow", "prefer"] {
        assert_eq!(
            database(&format!("{base}?sslmode={mode}&search_path=a%2Cb")).unwrap(),
            format!("{base}?search_path=a,b")
        )
    }
    for option in [
        "sslmode=require",
        "sslmode=verify-ca",
        "sslmode=verify-full",
        "sslmode=disable&sslmode=require",
        "connect_timeout=2",
        "bogus=secret",
        "search_path=a%26b",
    ] {
        let e = database(&format!("{base}?{option}"))
            .unwrap_err()
            .to_string();
        assert!(!e.contains("secret"));
        assert!(e.contains(option.split('=').next().unwrap()));
    }
    assert!(database("").is_err());
}
