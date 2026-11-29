//! SSRF-safe outbound HTTP (doc 03 §6.3), shared by `http_fetch` and HTTP tools.
//!
//! 1. Scheme: HTTPS only (HTTP only when explicitly allowed, i.e. `PLATFORM_ENV=dev`).
//! 2. Host must match the caller's allowlist (exact or subdomain).
//! 3. Resolve DNS **ourselves**; reject if *any* address is private, loopback,
//!    link-local (incl. cloud metadata), CGNAT, multicast, reserved, or an IPv6
//!    form that embeds such an IPv4 address.
//! 4. **Pin** the vetted address for the connection (`reqwest` `resolve`), so a
//!    second DNS answer (rebinding) is never used.
//! 5. Redirects are followed manually (max 3); every hop repeats 1–4.
//!
//! No cookies, no ambient credentials, bounded body size and time.

use std::{
    future::Future,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use ipnet::{Ipv4Net, Ipv6Net};
use url::Url;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// DNS resolution, injectable for tests.
pub trait Resolve: Send + Sync {
    fn resolve<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> BoxFuture<'a, std::io::Result<Vec<IpAddr>>>;
}

/// The system resolver (tokio / getaddrinfo).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemResolver;

impl Resolve for SystemResolver {
    fn resolve<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> BoxFuture<'a, std::io::Result<Vec<IpAddr>>> {
        Box::pin(async move {
            Ok(tokio::net::lookup_host((host, port))
                .await?
                .map(|a| a.ip())
                .collect())
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NetError {
    #[error("invalid URL")]
    BadUrl,
    #[error("scheme `{0}` not allowed (https only)")]
    Scheme(String),
    #[error("host `{0}` is not in the allowed domains")]
    DomainNotAllowed(String),
    #[error("URL must not contain credentials")]
    Credentials,
    #[error("host `{0}` resolves to a blocked address")]
    BlockedAddress(String),
    #[error("cannot resolve `{0}`")]
    Dns(String),
    #[error("too many redirects")]
    TooManyRedirects,
    #[error("request timed out")]
    Timeout,
    #[error("upstream error: {0}")]
    Upstream(String),
}

fn v4(net: &str) -> Ipv4Net {
    net.parse()
        .unwrap_or_else(|_| unreachable!("constant network {net}"))
}
fn v6(net: &str) -> Ipv6Net {
    net.parse()
        .unwrap_or_else(|_| unreachable!("constant network {net}"))
}

/// True if `ip` must never be contacted.
#[must_use]
pub fn is_blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => is_blocked_v4(a),
        IpAddr::V6(a) => is_blocked_v6(a),
    }
}

fn is_blocked_v4(a: Ipv4Addr) -> bool {
    a.is_private()
        || a.is_loopback()
        || a.is_link_local() // 169.254/16 incl. 169.254.169.254 metadata
        || a.is_unspecified()
        || a.is_broadcast()
        || a.is_multicast()
        || a.is_documentation()
        || [
            "0.0.0.0/8",       // "this network"
            "100.64.0.0/10",   // CGNAT
            "192.0.0.0/24",    // IETF protocol assignments
            "192.88.99.0/24",  // 6to4 relay anycast
            "198.18.0.0/15",   // benchmarking
            "240.0.0.0/4",     // reserved
        ]
        .iter()
        .any(|n| v4(n).contains(&a))
}

fn is_blocked_v6(a: Ipv6Addr) -> bool {
    if a.is_loopback() || a.is_unspecified() || a.is_multicast() {
        return true;
    }
    // Embedded IPv4: ::ffff:a.b.c.d (mapped), ::a.b.c.d (compatible), 64:ff9b::/96 (NAT64).
    let seg = a.segments();
    let embedded = Ipv4Addr::new(
        (seg[6] >> 8) as u8,
        (seg[6] & 0xff) as u8,
        (seg[7] >> 8) as u8,
        (seg[7] & 0xff) as u8,
    );
    if v6("::ffff:0:0/96").contains(&a)
        || v6("::/96").contains(&a)
        || v6("64:ff9b::/96").contains(&a)
    {
        return is_blocked_v4(embedded);
    }
    if v6("2002::/16").contains(&a) {
        // 6to4: the IPv4 address is in segments 1..2.
        let six = Ipv4Addr::new(
            (seg[1] >> 8) as u8,
            (seg[1] & 0xff) as u8,
            (seg[2] >> 8) as u8,
            (seg[2] & 0xff) as u8,
        );
        return is_blocked_v4(six);
    }
    [
        "fc00::/7",      // unique local
        "fe80::/10",     // link-local
        "fec0::/10",     // site-local (deprecated)
        "2001:db8::/32", // documentation
        "2001::/32",     // Teredo
        "100::/64",      // discard
    ]
    .iter()
    .any(|n| v6(n).contains(&a))
}

/// `host` equals an allowed domain or is a subdomain of one. Case-insensitive;
/// a trailing dot is ignored. IP literals never match a domain entry.
#[must_use]
pub fn domain_allowed(host: &str, allowed: &[String]) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    allowed.iter().any(|d| {
        let d = d
            .trim_end_matches('.')
            .trim_start_matches("*.")
            .to_ascii_lowercase();
        !d.is_empty() && (host == d || host.ends_with(&format!(".{d}")))
    })
}

/// Policy for one outbound request.
#[derive(Clone)]
pub struct NetPolicy {
    pub allow_http: bool,
    pub resolver: Arc<dyn Resolve>,
    /// Test-only escape hatch: addresses allowed despite [`is_blocked`] (e.g. a local wiremock).
    pub exempt: Vec<IpAddr>,
}

impl NetPolicy {
    #[must_use]
    pub fn new(allow_http: bool) -> Self {
        Self {
            allow_http,
            resolver: Arc::new(SystemResolver),
            exempt: Vec::new(),
        }
    }
}

impl std::fmt::Debug for NetPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetPolicy")
            .field("allow_http", &self.allow_http)
            .field("exempt", &self.exempt)
            .finish_non_exhaustive()
    }
}

/// A URL whose host has been resolved and vetted; connect only to `addr`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vetted {
    pub url: Url,
    pub host: String,
    pub addr: SocketAddr,
}

/// Validate scheme/host and resolve + vet the address (one DNS lookup).
///
/// # Errors
/// See [`NetError`].
pub async fn vet(
    url: &Url,
    allowed_domains: Option<&[String]>,
    policy: &NetPolicy,
) -> Result<Vetted, NetError> {
    match url.scheme() {
        "https" => {}
        "http" if policy.allow_http => {}
        other => return Err(NetError::Scheme(other.to_owned())),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(NetError::Credentials);
    }
    let host = url.host().ok_or(NetError::BadUrl)?;
    let port = url.port_or_known_default().ok_or(NetError::BadUrl)?;
    let (host_str, candidates) = match host {
        url::Host::Domain(d) => {
            if let Some(list) = allowed_domains
                && !domain_allowed(d, list)
            {
                return Err(NetError::DomainNotAllowed(d.to_owned()));
            }
            let ips = policy
                .resolver
                .resolve(d, port)
                .await
                .map_err(|_| NetError::Dns(d.to_owned()))?;
            (d.to_owned(), ips)
        }
        // IP literals (incl. decimal/octal forms the URL parser normalizes) never match a domain.
        url::Host::Ipv4(a) => {
            if allowed_domains.is_some() {
                return Err(NetError::DomainNotAllowed(a.to_string()));
            }
            (a.to_string(), vec![IpAddr::V4(a)])
        }
        url::Host::Ipv6(a) => {
            if allowed_domains.is_some() {
                return Err(NetError::DomainNotAllowed(a.to_string()));
            }
            (a.to_string(), vec![IpAddr::V6(a)])
        }
    };
    if candidates.is_empty() {
        return Err(NetError::Dns(host_str));
    }
    // Any blocked answer rejects the host: an attacker controls which one a client would pick.
    if candidates
        .iter()
        .any(|ip| is_blocked(*ip) && !policy.exempt.contains(ip))
    {
        return Err(NetError::BlockedAddress(host_str));
    }
    Ok(Vetted {
        url: url.clone(),
        host: host_str,
        addr: SocketAddr::new(candidates[0], port),
    })
}

/// Response of [`send`].
#[derive(Debug, Clone)]
pub struct Fetched {
    pub status: u16,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
    pub truncated: bool,
    pub final_url: String,
}

/// One outbound request description.
pub struct Outbound<'a> {
    pub method: reqwest::Method,
    pub url: &'a str,
    pub allowed_domains: Option<&'a [String]>,
    pub headers: Vec<(String, String)>,
    pub json_body: Option<&'a serde_json::Value>,
    pub max_bytes: usize,
    pub timeout: Duration,
    pub max_redirects: u8,
}

/// Send with vetting, IP pinning and manual redirects.
///
/// # Errors
/// See [`NetError`].
pub async fn send(req: &Outbound<'_>, policy: &NetPolicy) -> Result<Fetched, NetError> {
    tokio::time::timeout(req.timeout, send_inner(req, policy))
        .await
        .map_err(|_| NetError::Timeout)?
}

async fn send_inner(req: &Outbound<'_>, policy: &NetPolicy) -> Result<Fetched, NetError> {
    let mut url = Url::parse(req.url).map_err(|_| NetError::BadUrl)?;
    let mut method = req.method.clone();
    let mut body = req.json_body;
    for _hop in 0..=req.max_redirects {
        let vetted = vet(&url, req.allowed_domains, policy).await?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .resolve(&vetted.host, vetted.addr)
            .no_proxy()
            .timeout(req.timeout)
            .build()
            .map_err(|e| NetError::Upstream(e.to_string()))?;
        let mut rb = client.request(method.clone(), vetted.url.clone());
        for (k, v) in &req.headers {
            rb = rb.header(k, v);
        }
        if let Some(b) = body {
            rb = rb.json(b);
        }
        let mut res = rb.send().await.map_err(|e| {
            if e.is_timeout() {
                NetError::Timeout
            } else {
                NetError::Upstream(e.without_url().to_string())
            }
        })?;
        let status = res.status();
        if status.is_redirection() {
            let loc = res
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| NetError::Upstream("redirect without Location".into()))?;
            url = url.join(loc).map_err(|_| NetError::BadUrl)?;
            if status == reqwest::StatusCode::SEE_OTHER
                || ((status == reqwest::StatusCode::MOVED_PERMANENTLY
                    || status == reqwest::StatusCode::FOUND)
                    && method == reqwest::Method::POST)
            {
                method = reqwest::Method::GET;
                body = None;
            }
            continue;
        }
        let content_type = res
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let mut buf = Vec::new();
        let mut truncated = false;
        while let Some(chunk) = res
            .chunk()
            .await
            .map_err(|e| NetError::Upstream(e.without_url().to_string()))?
        {
            let room = req.max_bytes.saturating_sub(buf.len());
            if chunk.len() > room {
                buf.extend_from_slice(&chunk[..room]);
                truncated = true;
                break;
            }
            buf.extend_from_slice(&chunk);
        }
        return Ok(Fetched {
            status: status.as_u16(),
            content_type,
            body: buf,
            truncated,
            final_url: url.to_string(),
        });
    }
    Err(NetError::TooManyRedirects)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Resolver returning canned answers; counts lookups.
    struct Fake {
        answers: Vec<(String, Vec<IpAddr>)>,
        calls: AtomicUsize,
        /// Rebinding: answers after the first lookup of a host.
        rebind_to: Option<IpAddr>,
    }

    impl Resolve for Fake {
        fn resolve<'a>(
            &'a self,
            host: &'a str,
            _: u16,
        ) -> BoxFuture<'a, std::io::Result<Vec<IpAddr>>> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let out = match (n, self.rebind_to) {
                (n, Some(ip)) if n > 0 => Some(vec![ip]),
                _ => self
                    .answers
                    .iter()
                    .find(|(h, _)| h == host)
                    .map(|(_, ips)| ips.clone()),
            };
            Box::pin(async move { out.ok_or_else(|| std::io::Error::other("nxdomain")) })
        }
    }

    fn policy(answers: &[(&str, &[&str])], rebind_to: Option<&str>) -> (NetPolicy, Arc<Fake>) {
        let fake = Arc::new(Fake {
            answers: answers
                .iter()
                .map(|(h, ips)| {
                    (
                        (*h).to_owned(),
                        ips.iter().map(|i| i.parse().unwrap()).collect(),
                    )
                })
                .collect(),
            calls: AtomicUsize::new(0),
            rebind_to: rebind_to.map(|i| i.parse().unwrap()),
        });
        (
            NetPolicy {
                allow_http: false,
                resolver: fake.clone(),
                exempt: vec![],
            },
            fake,
        )
    }

    fn allow(d: &[&str]) -> Vec<String> {
        d.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn blocked_address_matrix() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "0.1.2.3",
            "255.255.255.255",
            "224.0.0.1",
            "198.18.0.1",
            "240.0.0.1",
            "192.0.2.1",
            "::1",
            "::",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "::127.0.0.1",
            "64:ff9b::a00:1",
            "2002:7f00:1::1",
            "2001:db8::1",
            "2001::1",
        ] {
            assert!(is_blocked(ip.parse().unwrap()), "{ip} must be blocked");
        }
        for ip in [
            "93.184.216.34",
            "1.1.1.1",
            "2606:4700:4700::1111",
            "::ffff:93.184.216.34",
            "2002:5db8:d822::1",
        ] {
            assert!(!is_blocked(ip.parse().unwrap()), "{ip} must be allowed");
        }
    }

    #[test]
    fn domain_matching() {
        let a = allow(&["example.com", "*.api.test"]);
        assert!(domain_allowed("example.com", &a));
        assert!(domain_allowed("WWW.Example.COM.", &a));
        assert!(domain_allowed("x.api.test", &a));
        assert!(!domain_allowed("evilexample.com", &a));
        assert!(!domain_allowed("example.com.evil.net", &a));
        assert!(!domain_allowed("127.0.0.1", &a));
    }

    #[tokio::test]
    async fn vet_rules() {
        let (p, _) = policy(
            &[
                ("example.com", &["93.184.216.34"]),
                ("internal.example.com", &["10.0.0.5"]),
                ("mixed.example.com", &["93.184.216.34", "127.0.0.1"]),
            ],
            None,
        );
        let ok = vet(
            &Url::parse("https://example.com/x").unwrap(),
            Some(&allow(&["example.com"])),
            &p,
        )
        .await
        .unwrap();
        assert_eq!(ok.addr, "93.184.216.34:443".parse().unwrap());

        let cases: &[(&str, NetError)] = &[
            ("http://example.com/", NetError::Scheme("http".into())),
            ("ftp://example.com/", NetError::Scheme("ftp".into())),
            ("file:///etc/passwd", NetError::Scheme("file".into())),
            ("https://user:pw@example.com/", NetError::Credentials),
            (
                "https://evil.net/",
                NetError::DomainNotAllowed("evil.net".into()),
            ),
            (
                "https://internal.example.com/",
                NetError::BlockedAddress("internal.example.com".into()),
            ),
            (
                "https://mixed.example.com/",
                NetError::BlockedAddress("mixed.example.com".into()),
            ),
            (
                "https://127.0.0.1/",
                NetError::DomainNotAllowed("127.0.0.1".into()),
            ),
            // Decimal / hex / octal IPv4 encodings are normalized by the URL parser to 127.0.0.1.
            (
                "https://2130706433/",
                NetError::DomainNotAllowed("127.0.0.1".into()),
            ),
            (
                "https://0x7f.0.0.1/",
                NetError::DomainNotAllowed("127.0.0.1".into()),
            ),
            (
                "https://0177.0.0.1/",
                NetError::DomainNotAllowed("127.0.0.1".into()),
            ),
            ("https://[::1]/", NetError::DomainNotAllowed("::1".into())),
            (
                "https://[::ffff:169.254.169.254]/",
                NetError::DomainNotAllowed("::ffff:169.254.169.254".into()),
            ),
        ];
        for (url, want) in cases {
            let got = vet(
                &Url::parse(url).unwrap(),
                Some(&allow(&["example.com"])),
                &p,
            )
            .await
            .unwrap_err();
            assert_eq!(&got, want, "{url}");
        }
        // Without a domain allowlist (registered HTTP tools), IP literals are vetted by address.
        let got = vet(
            &Url::parse("https://169.254.169.254/latest/meta-data").unwrap(),
            None,
            &p,
        )
        .await
        .unwrap_err();
        assert_eq!(got, NetError::BlockedAddress("169.254.169.254".into()));
    }

    #[tokio::test]
    async fn dns_rebinding_is_defeated_by_pinning() {
        // First answer public, every later answer loopback.
        let (p, fake) = policy(
            &[("rebind.example.com", &["93.184.216.34"])],
            Some("127.0.0.1"),
        );
        let v = vet(
            &Url::parse("https://rebind.example.com/").unwrap(),
            Some(&allow(&["example.com"])),
            &p,
        )
        .await
        .unwrap();
        assert_eq!(v.addr.ip(), "93.184.216.34".parse::<IpAddr>().unwrap());
        assert_eq!(
            fake.calls.load(Ordering::SeqCst),
            1,
            "exactly one lookup per hop; the connection is pinned to it"
        );
        // A second hop (e.g. a redirect) re-resolves and is re-vetted: the rebinding answer is caught.
        let again = vet(
            &Url::parse("https://rebind.example.com/next").unwrap(),
            Some(&allow(&["example.com"])),
            &p,
        )
        .await
        .unwrap_err();
        assert_eq!(again, NetError::BlockedAddress("rebind.example.com".into()));
    }

    #[tokio::test]
    async fn redirects_are_revalidated_and_bounded() {
        let server = wiremock::MockServer::start().await;
        let local: IpAddr = "127.0.0.1".parse().unwrap();
        let port = server.address().port();
        let resolver = Arc::new(Fake {
            answers: vec![
                ("site.test".into(), vec![local]),
                ("meta.test".into(), vec!["169.254.169.254".parse().unwrap()]),
            ],
            calls: AtomicUsize::new(0),
            rebind_to: None,
        });
        let p = NetPolicy {
            allow_http: true,
            resolver,
            exempt: vec![local],
        };
        use wiremock::{Mock, ResponseTemplate, matchers::path};
        Mock::given(path("/ok"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("hello world")
                    .insert_header("content-type", "text/plain"),
            )
            .mount(&server)
            .await;
        Mock::given(path("/to-ok"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/ok"))
            .mount(&server)
            .await;
        Mock::given(path("/to-meta"))
            .respond_with(
                ResponseTemplate::new(302).insert_header("location", "http://meta.test/latest"),
            )
            .mount(&server)
            .await;
        Mock::given(path("/to-evil"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "http://evil.net/"))
            .mount(&server)
            .await;
        Mock::given(path("/loop"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/loop"))
            .mount(&server)
            .await;
        Mock::given(path("/big"))
            .respond_with(ResponseTemplate::new(200).set_body_string("x".repeat(5000)))
            .mount(&server)
            .await;

        let allowed = allow(&["site.test", "meta.test"]);
        let req = |u: String| (u, allowed.clone());
        let run = |(url, allowed): (String, Vec<String>), max: usize| {
            let p = p.clone();
            async move {
                send(
                    &Outbound {
                        method: reqwest::Method::GET,
                        url: &url,
                        allowed_domains: Some(&allowed),
                        headers: vec![],
                        json_body: None,
                        max_bytes: max,
                        timeout: Duration::from_secs(5),
                        max_redirects: 3,
                    },
                    &p,
                )
                .await
            }
        };
        let base = format!("http://site.test:{port}");
        let ok = run(req(format!("{base}/to-ok")), 1000).await.unwrap();
        assert_eq!((ok.status, ok.body.as_slice()), (200, &b"hello world"[..]));
        assert!(ok.final_url.ends_with("/ok"));
        assert_eq!(
            run(req(format!("{base}/to-meta")), 1000).await.unwrap_err(),
            NetError::BlockedAddress("meta.test".into())
        );
        assert_eq!(
            run(req(format!("{base}/to-evil")), 1000).await.unwrap_err(),
            NetError::DomainNotAllowed("evil.net".into())
        );
        assert_eq!(
            run(req(format!("{base}/loop")), 1000).await.unwrap_err(),
            NetError::TooManyRedirects
        );
        let big = run(req(format!("{base}/big")), 100).await.unwrap();
        assert!(big.truncated && big.body.len() == 100);
    }
}
