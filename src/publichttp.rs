//! Public endpoints only. Check *all* DNS answers before connecting, including on redirects.
use fluent_uri::{Uri, UriRef};
use mote::{
    client::{self, Wire},
    rt,
};
use mote_tls::Tls;
use std::{
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    time::Duration,
};

const STEP: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Url,
    Private,
    Unavailable,
    Body,
}

pub fn public_address(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => !matches!(
            ip.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 0, 0 | 2, _]
                | [192, 88, 99, _]
                | [192, 168, ..]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        IpAddr::V6(ip) => {
            matches!(ip.segments(), [0x2000..=0x3fff, ..])
                && !matches!(
                    ip.segments(),
                    [0x2001, 0..=0x1ff | 0xdb8, ..] | [0x2002, ..] | [0x3fff, 0..=0xfff, ..]
                )
        }
    }
}

#[derive(Debug)]
pub struct Endpoint<'a> {
    uri: Uri<&'a str>,
    host: &'a str,
    port: u16,
}

pub fn endpoint(raw: &str, https_only: bool) -> Result<Endpoint<'_>, Error> {
    if raw.len() > 8192 {
        return Err(Error::Url);
    }
    let uri = Uri::parse(raw).map_err(|_| Error::Url)?;
    let auth = uri.authority().ok_or(Error::Url)?;
    let port = match uri.scheme().as_str().to_ascii_lowercase().as_str() {
        "http" if !https_only => 80,
        "https" => 443,
        _ => return Err(Error::Url),
    };
    let host = auth.host().trim_matches(['[', ']']);
    if host.is_empty()
        || host.contains('%')
        || auth.userinfo().is_some()
        || uri.fragment().is_some()
        || auth
            .port()
            .is_some_and(|p| !p.is_empty() && p.as_str() != port.to_string())
    {
        return Err(Error::Url);
    }
    if let Ok(ip) = host.parse()
        && !public_address(ip)
    {
        return Err(Error::Private);
    }
    Ok(Endpoint { uri, host, port })
}

fn check_answers(addresses: &[SocketAddr]) -> Result<(), Error> {
    if addresses.is_empty() {
        return Err(Error::Unavailable);
    }
    if addresses
        .iter()
        .any(|a| !public_address(a.ip()) || matches!(a, SocketAddr::V6(v) if v.scope_id()!=0))
    {
        return Err(Error::Private);
    }
    Ok(())
}

impl Endpoint<'_> {
    pub fn origin(&self) -> String {
        format!(
            "{}://{}",
            self.uri.scheme().as_str(),
            self.uri.authority().unwrap().as_str()
        )
    }

    async fn dial(&self) -> Result<rt::Io, Error> {
        let host = self.host.to_owned();
        let port = self.port;
        let addresses = rt::blocking(move || {
            (host.as_str(), port)
                .to_socket_addrs()
                .map(|a| a.collect::<Vec<_>>())
        })
        .await
        .map_err(|_| Error::Unavailable)?
        .map_err(|_| Error::Unavailable)?;
        check_answers(&addresses)?;
        for address in addresses {
            if let Ok(Ok(socket)) = rt::timeout(STEP, rt::Io::connect(address)).await {
                return Ok(socket);
            }
        }
        Err(Error::Unavailable)
    }

    fn request(&self, headers: &[(&str, &str)], body: Option<&[u8]>) -> Result<Vec<u8>, Error> {
        let method = if body.is_some() { "POST" } else { "GET" };
        let path = self.uri.path().as_str();
        let mut target = if path.is_empty() {
            "/".to_owned()
        } else {
            path.to_owned()
        };
        if let Some(q) = self.uri.query() {
            target.push('?');
            target.push_str(q.as_str());
        }
        let host = self.uri.authority().unwrap().as_str();
        let mut req =
            format!("{method} {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
        for &(name, val) in headers {
            if name.is_empty()
                || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
                || val.chars().any(char::is_control)
                || matches!(
                    name.to_ascii_lowercase().as_str(),
                    "host" | "content-length" | "transfer-encoding" | "connection"
                )
            {
                return Err(Error::Url);
            }
            req.push_str(name);
            req.push_str(": ");
            req.push_str(val);
            req.push_str("\r\n");
        }
        if let Some(b) = body {
            req.push_str(&format!("Content-Length: {}\r\n", b.len()));
        }
        req.push_str("\r\n");
        let mut req = req.into_bytes();
        if let Some(b) = body {
            req.extend_from_slice(b);
        }
        Ok(req)
    }

    async fn send(&self, req: &[u8], limit: usize) -> Result<Response, Error> {
        let socket = self.dial().await?;
        if self.port == 443 {
            let tls = rt::timeout(STEP, Tls::over(socket, self.host))
                .await
                .map_err(|_| Error::Unavailable)?
                .map_err(|_| Error::Unavailable)?;
            exchange(tls, req, limit).await
        } else {
            exchange(socket, req, limit).await
        }
    }

    fn redirect(&self, location: &str) -> Result<String, Error> {
        let url = UriRef::parse(location)
            .map_err(|_| Error::Url)?
            .resolve_against(&self.uri)
            .map_err(|_| Error::Url)?
            .into_string();
        endpoint(&url, false)?;
        Ok(url)
    }
}

#[derive(Debug)]
struct Response {
    status: u16,
    location: Option<String>,
    body: Vec<u8>,
}

async fn exchange(wire: impl Wire, req: &[u8], limit: usize) -> Result<Response, Error> {
    let mut res = rt::timeout(STEP, client::send_with_head_limit(wire, req, 32 << 10))
        .await
        .map_err(|_| Error::Unavailable)?
        .map_err(|_| Error::Unavailable)?
        .limit(limit as u64);
    let mut result = Response {
        status: res.status,
        location: res.header("location").map(str::to_owned),
        body: Vec::new(),
    };
    if limit != 0 && res.status == 200 {
        if res.length().is_some_and(|len| len > limit as u64) {
            return Err(Error::Unavailable);
        }
        while let Some(chunk) = res.next().await.map_err(|_| Error::Body)? {
            result.body.extend_from_slice(chunk);
        }
    }
    Ok(result)
}

/// Browser credentials and Referer never cross the proxy boundary.
pub async fn get(raw: &str, accept: &str, agent: &str, limit: usize) -> Result<Vec<u8>, Error> {
    endpoint(raw, false)?;
    rt::timeout(Duration::from_secs(15), async {
        let mut url = raw.to_owned();
        for redirects in 0..=3 {
            let dest = endpoint(&url, false)?;
            let req = dest.request(&[("Accept", accept), ("User-Agent", agent)], None)?;
            let res = dest.send(&req, limit).await?;
            match res.status {
                200 => return Ok(res.body),
                301 | 302 | 303 | 307 | 308 if redirects < 3 => {
                    url = dest
                        .redirect(res.location.as_deref().ok_or(Error::Unavailable)?)
                        .map_err(|_| Error::Unavailable)?;
                }
                _ => return Err(Error::Unavailable),
            }
        }
        Err(Error::Unavailable)
    })
    .await
    .map_err(|_| Error::Unavailable)?
}

/// Web push only needs the status. Never follow redirects with its Authorization header.
pub async fn post(raw: &str, headers: &[(&str, &str)], body: &[u8]) -> Result<u16, Error> {
    let dest = endpoint(raw, true)?;
    let req = dest.request(headers, Some(body))?;
    Ok(rt::timeout(Duration::from_secs(10), dest.send(&req, 0))
        .await
        .map_err(|_| Error::Unavailable)??
        .status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[test]
    fn public_networks_only() {
        for ip in [
            "127.0.0.1",
            "10.2.3.4",
            "0.1.2.3",
            "169.254.169.254",
            "100.64.0.1",
            "192.0.2.1",
            "198.19.0.1",
            "224.0.0.1",
            "::1",
            "fc00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "64:ff9b::7f00:1",
            "2001:db8::1",
            "2002:7f00:1::",
            "3fff::1",
            "192.88.99.1",
            "172.31.0.1",
            "192.168.0.1",
            "255.255.255.255",
            "2001:100::1",
        ] {
            assert!(!public_address(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "1.1.1.1",
            "8.8.8.8",
            "2606:4700:4700::1111",
            "::ffff:1.1.1.1",
        ] {
            assert!(public_address(ip.parse().unwrap()), "{ip}");
        }
        assert_eq!(
            check_answers(&[
                "1.1.1.1:443".parse().unwrap(),
                "127.0.0.1:443".parse().unwrap()
            ]),
            Err(Error::Private)
        );
    }

    #[test]
    fn url_and_redirect_validation() {
        let dest = endpoint("https://example.test/a/index", false).unwrap();
        for bad in [
            "file:///etc/passwd",
            "data:image/png,secret",
            "ftp://example.com/a",
            "https://user:secret@example.com/a",
            "https://example.com:8080/a",
            "http://127.0.0.1/a",
            "https://[::ffff:127.0.0.1]/a",
            "https://example.com/#fragment",
            "http://169.254.169.254/",
            "https://example.com:99/",
            "http://user:password@example.com/",
            "https://example.com/\r\nX: h",
        ] {
            assert!(endpoint(bad, false).is_err(), "{bad:?}");
            assert!(dest.redirect(bad).is_err(), "{bad:?}");
        }
        assert!(dest.redirect("//10.0.0.1/").is_err());
        assert_eq!(
            dest.redirect("../b?q=2").unwrap(),
            "https://example.test/b?q=2"
        );
        assert!(endpoint("http://example.test/", true).is_err());
        assert!(
            dest.request(&[("X-Test", "a\r\nX-Other: x")], None)
                .is_err()
        );
        assert_eq!(dest.origin(), "https://example.test");
        rt::run(async {
            assert_eq!(
                get("http://localhost/", "image/png", "test", 10).await,
                Err(Error::Private)
            );
            rt::stop();
        })
        .unwrap();
    }

    struct Peer(Vec<u8>);
    impl Wire for Peer {
        async fn read(&mut self, buf: &mut Vec<u8>, _: u32) -> io::Result<usize> {
            let n = self.0.len();
            buf.append(&mut self.0);
            Ok(n)
        }
        async fn write(&mut self, req: &[u8]) -> io::Result<()> {
            let sent = std::str::from_utf8(req).unwrap().to_lowercase();
            for k in ["cookie:", "authorization:", "referer:", "x-mail-owner:"] {
                assert!(!sent.contains(k));
            }
            assert!(sent.starts_with("get /img?q=1 http/1.1\r\nhost: images.test\r\n"));
            Ok(())
        }
    }
    #[test]
    fn bounded_image_response() {
        rt::run(async {
            let dest = endpoint("https://images.test/img?q=1", false).unwrap();
            let req = dest
                .request(&[("Accept", "image/png"), ("User-Agent", "test")], None)
                .unwrap();
            let head = format!(
                "HTTP/1.1 200 OK\r\nX-Large: {}\r\nContent-Length: 0\r\n\r\n",
                "a".repeat(40 << 10)
            );
            assert_eq!(
                exchange(Peer(head.into_bytes()), &req, 4).await.err(),
                Some(Error::Unavailable)
            );
            for (head, expected) in [
                ("Content-Length: 4\r\n", None),
                ("Content-Length: 5\r\n", Some(Error::Unavailable)),
                ("", Some(Error::Body)),
            ] {
                let peer = Peer(format!("HTTP/1.1 200 OK\r\n{head}\r\n12345").into_bytes());
                assert_eq!(exchange(peer, &req, 4).await.err(), expected);
            }
            rt::stop();
        })
        .unwrap();
    }
}
