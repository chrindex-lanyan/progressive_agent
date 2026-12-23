//! Explicit, bounded reads of public HTTP(S) documents.

use std::future::Future;
use std::io::{Cursor, Read};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use encoding_rs::Encoding;
use flate2::read::{DeflateDecoder, MultiGzDecoder, ZlibDecoder};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{
    ACCEPT, ACCEPT_ENCODING, ACCEPT_LANGUAGE, CONTENT_ENCODING, CONTENT_TYPE, LOCATION, USER_AGENT,
};
use reqwest::{Client, StatusCode};
use scraper::{ElementRef, Html};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

pub(crate) const READ_TIMEOUT: Duration = Duration::from_secs(25);
pub(crate) const MAX_URL_BYTES: usize = 2_048;
const SOURCE_BYTES: usize = 4 * 1024 * 1024;
const BODY_BYTES: usize = 98_304;
const TITLE_BYTES: usize = 1_024;
const MAX_REDIRECTS: usize = 5;
const MAX_ADDRESSES: usize = 64;
static REQUEST_SLOTS: Semaphore = Semaphore::const_new(8);
static DNS_SLOTS: Semaphore = Semaphore::const_new(2);
static PARSE_SLOTS: Semaphore = Semaphore::const_new(2);

const INVALID: &str = "invalid_web_read_arguments";
const DESTINATION: &str = "web_read_destination_denied";
const DNS: &str = "web_read_dns";
const BUSY: &str = "web_read_busy";
const HTTP: &str = "web_read_http";
const REDIRECT: &str = "web_read_redirect";
const REDIRECT_LIMIT: &str = "web_read_redirect_limit";
const MEDIA_TYPE: &str = "web_read_media_type";
const CONTENT_ENCODING_ERROR: &str = "web_read_content_encoding";
const PARSE: &str = "web_read_parse";
const TIMEOUT: &str = "web_read_timeout";
const CANCELLED: &str = "web_read_cancelled";
const INVALID_PROXY: &str = "invalid_web_read_proxy";

#[derive(Debug)]
pub(crate) struct WebReadError {
    code: &'static str,
    status: Option<u16>,
    detail: Option<String>,
}

impl WebReadError {
    fn new(code: &'static str) -> Self {
        Self {
            code,
            status: None,
            detail: None,
        }
    }

    fn with_detail(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            status: None,
            detail: Some(detail.into()),
        }
    }

    fn with_status(code: &'static str, status: StatusCode) -> Self {
        Self {
            code,
            status: Some(status.as_u16()),
            detail: None,
        }
    }

    fn with_status_detail(
        code: &'static str,
        status: StatusCode,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            code,
            status: Some(status.as_u16()),
            detail: Some(detail.into()),
        }
    }

    pub(crate) fn code(&self) -> &'static str {
        self.code
    }

    pub(crate) fn http_status(&self) -> Option<u16> {
        self.status
    }

    pub(crate) fn detail(&self) -> Option<&str> {
        self.detail.as_deref()
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.code == CANCELLED
    }
}

/// Validates and normalizes an explicit global `web.read` proxy URL.
/// Accepts `http://` and `https://` proxies without embedded credentials, query,
/// fragment, or path segments so global settings never persist proxy secrets.
pub(crate) fn validate_proxy_url(raw: &str) -> Result<String, &'static str> {
    if raw.is_empty()
        || raw.len() > MAX_URL_BYTES
        || raw.trim() != raw
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(INVALID_PROXY);
    }
    let url = Url::parse(raw).map_err(|_| INVALID_PROXY)?;
    let (_, rest) = raw.split_once("://").ok_or(INVALID_PROXY)?;
    let authority = rest.split('/').next().unwrap_or("");
    if raw.contains('\\')
        || !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "" | "/")
        || url.password().is_some()
        || !url.username().is_empty()
        || authority.contains('@')
    {
        return Err(INVALID_PROXY);
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

#[derive(Debug)]
pub(crate) struct WebReadRequest(Url);

impl WebReadRequest {
    pub(crate) fn parse(raw_arguments: &str) -> Result<Self, WebReadError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Arguments {
            url: String,
        }

        // Serde can decode a struct from an array. The tool accepts an object only.
        if !raw_arguments.trim_start().starts_with('{') {
            return Err(WebReadError::new(INVALID));
        }
        let args: Arguments =
            serde_json::from_str(raw_arguments).map_err(|_| WebReadError::new(INVALID))?;
        normalize_url(&args.url).map(Self)
    }

    pub(crate) fn url(&self) -> &str {
        self.0.as_str()
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct WebReadResult {
    requested_url: String,
    final_url: String,
    fetched_at: DateTime<Utc>,
    media_type: &'static str,
    status: u16,
    title: Option<String>,
    body: String,
    truncated: bool,
    source_sha256: String,
    untrusted: bool,
}

fn validate_url_text(raw: &str) -> Result<(), WebReadError> {
    if raw.is_empty()
        || raw.len() > MAX_URL_BYTES
        || raw
            .chars()
            .any(|c| c == '\\' || c.is_whitespace() || c.is_control())
    {
        return Err(WebReadError::new(INVALID));
    }
    Ok(())
}

fn normalize_url(raw: &str) -> Result<Url, WebReadError> {
    validate_url_text(raw)?;
    // Check the raw authority before WHATWG normalization loses empty userinfo.
    let (scheme, rest) = raw.split_once("://").ok_or(WebReadError::new(INVALID))?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(WebReadError::new(DESTINATION));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return Err(WebReadError::new(DESTINATION));
    }
    let mut url = Url::parse(raw).map_err(|_| WebReadError::new(INVALID))?;
    if url.port().is_some() || !url.username().is_empty() || url.password().is_some() {
        return Err(WebReadError::new(DESTINATION));
    }
    match url.host() {
        Some(Host::Domain(host)) if public_domain(host) => {}
        Some(Host::Ipv4(ip)) if public_address(ip.into()) => {}
        Some(Host::Ipv6(ip)) if public_address(ip.into()) => {}
        _ => return Err(WebReadError::new(DESTINATION)),
    }
    url.set_fragment(None);
    if url.as_str().len() > MAX_URL_BYTES {
        return Err(WebReadError::new(INVALID));
    }
    Ok(url)
}

fn public_domain(host: &str) -> bool {
    #[cfg(test)]
    if test_support::is_fixture_host(host) {
        return true;
    }
    if host.len() > 253
        || !host.contains('.')
        || host.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
    {
        return false;
    }
    ![
        ".localhost",
        ".local",
        ".home.arpa",
        ".internal",
        ".onion",
        ".test",
        ".invalid",
        ".alt",
        ".example",
    ]
    .iter()
    .any(|suffix| host.ends_with(suffix))
}

// Conservative policy based on IANA's IPv4/IPv6 special-purpose registries.
// Allow ordinary global unicast only, including when the caller supplies a literal.
fn public_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(ip) => !matches!(
            ip.octets(),
            [0 | 10 | 127 | 224..=255, _, _, _]
                | [100, 64..=127, _, _]
                | [169, 254, _, _]
                | [172, 16..=31, _, _]
                | [192, 0, 0 | 2, _]
                | [192, 31, 196, _]
                | [192, 52, 193, _]
                | [192, 88, 99, _]
                | [192, 168, _, _]
                | [192, 175, 48, _]
                | [198, 18 | 19, _, _]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        IpAddr::V6(ip) => {
            let [a, b, c, ..] = ip.segments();
            a & 0xe000 == 0x2000
                && !matches!(
                    (a, b, c),
                    (0x2001, 0..=0x1ff | 0xdb8, _)
                        | (0x2002, _, _)
                        | (0x2620, 0x4f, 0x8000)
                        | (0x3fff, 0..=0x0fff, _)
                )
        }
    }
}

fn redirect_url(current: &Url, location: &str) -> Result<Url, WebReadError> {
    let malformed = || WebReadError::with_detail(REDIRECT, "malformed redirect location");
    let map_norm = |err: WebReadError| match err.code {
        DESTINATION => {
            WebReadError::with_detail(REDIRECT, "redirect target is not an allowed public URL")
        }
        _ => malformed(),
    };
    validate_url_text(location).map_err(|_| malformed())?;
    let target = if let Some(rest) = location.strip_prefix("//") {
        normalize_url(&format!("{}://{rest}", current.scheme())).map_err(map_norm)?
    } else if Url::parse(location).is_ok() {
        normalize_url(location).map_err(map_norm)?
    } else {
        let joined = current.join(location).map_err(|_| malformed())?;
        normalize_url(joined.as_str()).map_err(map_norm)?
    };
    Ok(target)
}

struct FixedDns {
    host: String,
    addresses: Vec<SocketAddr>,
}

impl Resolve for FixedDns {
    fn resolve(&self, name: Name) -> Resolving {
        let addresses = (name.as_str() == self.host).then(|| self.addresses.clone());
        Box::pin(async move {
            match addresses {
                Some(addresses) => Ok(Box::new(addresses.into_iter()) as Addrs),
                None => Err(std::io::Error::other("unapproved DNS name").into()),
            }
        })
    }
}

fn checked_addresses(addresses: Vec<SocketAddr>) -> Result<Vec<SocketAddr>, WebReadError> {
    if addresses.is_empty() || addresses.len() > MAX_ADDRESSES {
        return Err(WebReadError::new(DNS));
    }
    if addresses
        .iter()
        .any(|address| !public_address(address.ip()))
    {
        return Err(WebReadError::new(DESTINATION));
    }
    Ok(addresses)
}

async fn destination(
    url: &Url,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<FixedDns, WebReadError> {
    check_time(cancel, deadline)?;
    let host = url
        .host_str()
        .ok_or(WebReadError::new(DESTINATION))?
        .to_owned();
    let port = url
        .port_or_known_default()
        .ok_or(WebReadError::new(DESTINATION))?;
    #[cfg(test)]
    if test_support::is_fixture_host(&host) {
        if let Ok(socket) = test_support::TRANSPORT.try_with(|socket| *socket) {
            return Ok(FixedDns {
                host,
                addresses: vec![socket],
            });
        }
        return Err(WebReadError::new(DNS));
    }
    let addresses = match url.host() {
        Some(Host::Ipv4(ip)) => vec![SocketAddr::new(ip.into(), port)],
        Some(Host::Ipv6(ip)) => vec![SocketAddr::new(ip.into(), port)],
        Some(Host::Domain(_)) => {
            let lookup_host = host.clone();
            let cancel = cancel.clone();
            blocking(&DNS_SLOTS, DNS, move || {
                // A queued worker must not begin resolution after cancellation.
                check_time(&cancel, deadline)?;
                // Prefer FQDN (trailing dot) to bypass local search domains;
                // fall back to bare hostname on resolvers that reject trailing dots
                // while still enforcing public_address on every returned IP.
                let fqdn = format!("{lookup_host}.");
                let resolved = match (fqdn.as_str(), port).to_socket_addrs() {
                    Ok(addresses) => Ok(addresses),
                    Err(_) => {
                        check_time(&cancel, deadline)?;
                        (lookup_host.as_str(), port).to_socket_addrs()
                    }
                };
                resolved
                    .map(|addresses| addresses.take(MAX_ADDRESSES + 1).collect())
                    .map_err(|_| WebReadError::with_detail(DNS, "DNS lookup failed"))
            })
            .await?
        }
        None => return Err(WebReadError::new(DESTINATION)),
    };
    Ok(FixedDns {
        host,
        addresses: checked_addresses(addresses)?,
    })
}

#[derive(Clone, Copy)]
enum Media {
    Html(&'static str),
    Plain(&'static str),
}

impl Media {
    fn as_str(self) -> &'static str {
        match self {
            Self::Html(s) | Self::Plain(s) => s,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ContentEncoding {
    Identity,
    Gzip,
    Deflate,
}

struct ResponseMeta {
    media: Media,
    encoding: ContentEncoding,
    charset: Option<&'static Encoding>,
}

fn response_meta(response: &reqwest::Response) -> Result<ResponseMeta, WebReadError> {
    let headers = response.headers();
    let mut encodings = headers.get_all(CONTENT_ENCODING).iter();
    let encoding = match encodings.next() {
        None => ContentEncoding::Identity,
        Some(value) => {
            if encodings.next().is_some() {
                return Err(WebReadError::with_detail(
                    CONTENT_ENCODING_ERROR,
                    "multiple Content-Encoding headers are unsupported",
                ));
            }
            let raw = value
                .to_str()
                .map_err(|_| WebReadError::new(CONTENT_ENCODING_ERROR))?
                .trim();
            if raw.is_empty() || raw.eq_ignore_ascii_case("identity") {
                ContentEncoding::Identity
            } else if raw.eq_ignore_ascii_case("gzip") || raw.eq_ignore_ascii_case("x-gzip") {
                ContentEncoding::Gzip
            } else if raw.eq_ignore_ascii_case("deflate") {
                ContentEncoding::Deflate
            } else {
                return Err(WebReadError::with_detail(
                    CONTENT_ENCODING_ERROR,
                    format!("unsupported content-encoding: {raw}"),
                ));
            }
        }
    };

    let mut types = headers.get_all(CONTENT_TYPE).iter();
    let value = types
        .next()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<mime::Mime>().ok())
        .ok_or_else(|| WebReadError::with_detail(MEDIA_TYPE, "missing or invalid Content-Type"))?;
    if types.next().is_some() {
        return Err(WebReadError::with_detail(
            MEDIA_TYPE,
            "multiple Content-Type headers",
        ));
    }
    let mut charsets = value.params().filter(|(name, _)| *name == mime::CHARSET);
    let charset = match charsets.next() {
        None => None,
        Some((_, label)) => {
            if charsets.next().is_some() {
                return Err(WebReadError::with_detail(
                    MEDIA_TYPE,
                    "multiple charset parameters",
                ));
            }
            Encoding::for_label(label.as_str().trim().as_bytes())
        }
    };
    let media = match value.essence_str() {
        "text/html" => Media::Html("text/html"),
        "application/xhtml+xml" => Media::Html("application/xhtml+xml"),
        "text/plain" => Media::Plain("text/plain"),
        "text/markdown" | "text/x-markdown" => Media::Plain("text/markdown"),
        "application/json" | "application/ld+json" => Media::Plain("application/json"),
        "application/xml" | "text/xml" => Media::Plain("application/xml"),
        "application/rss+xml" => Media::Plain("application/rss+xml"),
        "application/atom+xml" => Media::Plain("application/atom+xml"),
        other => {
            return Err(WebReadError::with_detail(
                MEDIA_TYPE,
                format!("unsupported media type: {other}"),
            ));
        }
    };
    Ok(ResponseMeta {
        media,
        encoding,
        charset,
    })
}

fn classify_reqwest_error(err: &reqwest::Error, has_proxy: bool) -> WebReadError {
    if err.is_timeout() {
        return WebReadError::with_detail(
            TIMEOUT,
            if has_proxy {
                "request timed out via configured proxy"
            } else {
                "request timed out"
            },
        );
    }
    let detail = if err.is_connect() {
        if has_proxy {
            "failed to connect to configured proxy or target"
        } else {
            "connection failed"
        }
    } else if err.is_body() || err.is_decode() {
        "response stream interrupted"
    } else {
        "HTTP transport error"
    };
    WebReadError::with_detail(HTTP, detail)
}

fn user_agent() -> String {
    format!(
        "Mozilla/5.0 (compatible; ProgressiveAgent/{})",
        pa_plugin_protocol::APP_VERSION
    )
}

fn build_client(
    dns: Option<Arc<FixedDns>>,
    proxy_url: Option<&str>,
) -> Result<Client, WebReadError> {
    let mut builder = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .referer(false)
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .pool_max_idle_per_host(0);
    if let Some(proxy_raw) = proxy_url {
        let proxy = reqwest::Proxy::all(proxy_raw)
            .map_err(|_| WebReadError::with_detail(INVALID_PROXY, "invalid web_read_proxy URL"))?;
        builder = builder.proxy(proxy);
    } else if let Some(dns) = dns {
        builder = builder.dns_resolver2(dns);
    }
    builder
        .build()
        .map_err(|_| WebReadError::with_detail(HTTP, "failed to build HTTP client"))
}

struct Entity {
    url: Url,
    fetched_at: DateTime<Utc>,
    meta: ResponseMeta,
    bytes: Vec<u8>,
    source_truncated: bool,
}

async fn read_entity(
    initial: &Url,
    proxy: Option<&str>,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<Entity, WebReadError> {
    let validated_proxy = match proxy {
        Some(raw) => Some(validate_proxy_url(raw).map_err(WebReadError::new)?),
        None => None,
    };
    let mut url = initial.clone();
    let mut current_target: Option<(String, u16, Arc<FixedDns>, Client)> = None;
    let proxy_client = match validated_proxy.as_deref() {
        Some(proxy_url) => Some(build_client(None, Some(proxy_url))?),
        None => None,
    };
    let ua = user_agent();

    for redirects in 0..=MAX_REDIRECTS {
        check_time(cancel, deadline)?;
        let (client, pinned_dns): (&Client, Option<&Arc<FixedDns>>) =
            if let Some(client) = proxy_client.as_ref() {
                (client, None)
            } else {
                let host = url
                    .host_str()
                    .ok_or(WebReadError::new(DESTINATION))?
                    .to_owned();
                let port = url
                    .port_or_known_default()
                    .ok_or(WebReadError::new(DESTINATION))?;
                let needs_new = current_target
                    .as_ref()
                    .is_none_or(|(h, p, _, _)| *h != host || *p != port);
                if needs_new {
                    let dns = Arc::new(destination(&url, cancel, deadline).await?);
                    let client = build_client(Some(dns.clone()), None)?;
                    current_target = Some((host, port, dns, client));
                }
                let (_, _, dns, client) = current_target.as_ref().unwrap();
                (client, Some(dns))
            };

        let mut response = client
            .get(url.clone())
            .header(USER_AGENT, &ua)
            .header(
                ACCEPT,
                "text/html, application/xhtml+xml, text/markdown, text/plain, application/json, application/xml;q=0.9, */*;q=0.1",
            )
            .header(ACCEPT_ENCODING, "gzip, deflate")
            .header(ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9,en;q=0.8")
            .send()
            .await
            .map_err(|err| classify_reqwest_error(&err, proxy_client.is_some()))?;
        let status = response.status();
        if let Some(dns) = pinned_dns
            && !response
                .remote_addr()
                .is_some_and(|address| dns.addresses.contains(&address))
        {
            return Err(WebReadError::new(DESTINATION));
        }
        if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
            if redirects == MAX_REDIRECTS {
                return Err(WebReadError::with_status(REDIRECT_LIMIT, status));
            }
            let mut locations = response.headers().get_all(LOCATION).iter();
            let location = locations
                .next()
                .and_then(|value| value.to_str().ok())
                .ok_or(WebReadError::with_status(REDIRECT, status))?;
            if locations.next().is_some() {
                return Err(WebReadError::with_status(REDIRECT, status));
            }
            url = redirect_url(&url, location).map_err(|error| match error.detail {
                Some(detail) => WebReadError::with_status_detail(error.code, status, detail),
                None => WebReadError::with_status(error.code, status),
            })?;
            continue;
        }
        if status != StatusCode::OK {
            return Err(WebReadError::with_status_detail(
                HTTP,
                status,
                format!("HTTP {}", status.as_u16()),
            ));
        }
        let meta = response_meta(&response)?;
        let mut source_truncated = response
            .content_length()
            .is_some_and(|length| length > SOURCE_BYTES as u64);
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|err| classify_reqwest_error(&err, proxy_client.is_some()))?
        {
            let remaining = SOURCE_BYTES.saturating_sub(bytes.len());
            if remaining == 0 {
                source_truncated = true;
                break;
            }
            if chunk.len() > remaining {
                bytes.extend_from_slice(&chunk[..remaining]);
                source_truncated = true;
                break;
            }
            bytes.extend_from_slice(&chunk);
        }
        return Ok(Entity {
            url,
            fetched_at: Utc::now(),
            meta,
            bytes,
            source_truncated,
        });
    }
    Err(WebReadError::new(REDIRECT_LIMIT))
}

fn check_time(cancel: &CancellationToken, deadline: Instant) -> Result<(), WebReadError> {
    if cancel.is_cancelled() {
        Err(WebReadError::new(CANCELLED))
    } else if Instant::now() >= deadline {
        Err(WebReadError::new(TIMEOUT))
    } else {
        Ok(())
    }
}

// A blocking worker owns its slot. Dropping the JoinHandle cannot free it early.
async fn blocking<T: Send + 'static>(
    slots: &'static Semaphore,
    failure: &'static str,
    work: impl FnOnce() -> Result<T, WebReadError> + Send + 'static,
) -> Result<T, WebReadError> {
    let permit = slots.acquire().await.map_err(|_| WebReadError::new(BUSY))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(|_| WebReadError::new(failure))?
}

async fn within<T>(
    cancel: &CancellationToken,
    deadline: Instant,
    work: impl Future<Output = Result<T, WebReadError>>,
) -> Result<T, WebReadError> {
    let value = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(WebReadError::new(CANCELLED)),
        _ = tokio::time::sleep_until(deadline) => return Err(WebReadError::new(TIMEOUT)),
        result = work => result,
    };
    check_time(cancel, deadline)?;
    value
}

pub(crate) async fn fetch(
    request: &WebReadRequest,
    proxy: Option<&str>,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<WebReadResult, WebReadError> {
    let deadline = deadline.min(Instant::now() + READ_TIMEOUT);
    within(cancel, deadline, async {
        // Bound both in-flight reads and accepted entities queued for parsing.
        let _permit = REQUEST_SLOTS
            .try_acquire()
            .map_err(|_| WebReadError::new(BUSY))?;
        let entity = read_entity(&request.0, proxy, cancel, deadline).await?;
        check_time(cancel, deadline)?;
        let requested = request.url().to_owned();
        let cancel = cancel.clone();
        blocking(&PARSE_SLOTS, PARSE, move || {
            extract(requested, entity, &cancel, deadline)
        })
        .await
    })
    .await
}

fn read_bounded_decoder(
    mut reader: impl Read,
    limit: usize,
    allow_truncated_eof: bool,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<(Vec<u8>, bool), WebReadError> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    let mut truncated = false;
    loop {
        check_time(cancel, deadline)?;
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let remaining = limit.saturating_sub(out.len());
                if remaining == 0 {
                    truncated = true;
                    break;
                }
                if n > remaining {
                    out.extend_from_slice(&buf[..remaining]);
                    truncated = true;
                    break;
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(_) if allow_truncated_eof && !out.is_empty() => {
                truncated = true;
                break;
            }
            Err(_) => {
                return Err(WebReadError::with_detail(
                    CONTENT_ENCODING_ERROR,
                    "failed to decompress response body",
                ));
            }
        }
    }
    Ok((out, truncated))
}

fn decompress_entity(
    encoding: ContentEncoding,
    raw: &[u8],
    source_truncated: bool,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<(Vec<u8>, bool), WebReadError> {
    match encoding {
        ContentEncoding::Identity => Ok((raw.to_vec(), source_truncated)),
        ContentEncoding::Gzip => {
            let (out, dec_truncated) = read_bounded_decoder(
                MultiGzDecoder::new(Cursor::new(raw)),
                SOURCE_BYTES,
                source_truncated,
                cancel,
                deadline,
            )?;
            Ok((out, source_truncated || dec_truncated))
        }
        ContentEncoding::Deflate => {
            match read_bounded_decoder(
                ZlibDecoder::new(Cursor::new(raw)),
                SOURCE_BYTES,
                source_truncated,
                cancel,
                deadline,
            ) {
                Ok((out, dec_truncated)) => Ok((out, source_truncated || dec_truncated)),
                Err(err) if err.code == CONTENT_ENCODING_ERROR => {
                    let (out, dec_truncated) = read_bounded_decoder(
                        DeflateDecoder::new(Cursor::new(raw)),
                        SOURCE_BYTES,
                        source_truncated,
                        cancel,
                        deadline,
                    )?;
                    Ok((out, source_truncated || dec_truncated))
                }
                Err(err) => Err(err),
            }
        }
    }
}

fn sniff_html_meta_charset(bytes: &[u8]) -> Option<&'static Encoding> {
    let prefix = &bytes[..bytes.len().min(4096)];
    let ascii = String::from_utf8_lossy(prefix).to_ascii_lowercase();
    let mut cursor = ascii.as_str();
    while let Some(pos) = cursor.find("charset") {
        cursor = &cursor[pos + "charset".len()..];
        let trimmed = cursor.trim_start();
        let Some(after_eq) = trimmed.strip_prefix('=') else {
            continue;
        };
        let after_eq = after_eq.trim_start();
        let label = if let Some(rest) = after_eq.strip_prefix('"') {
            rest.split('"').next().unwrap_or("")
        } else if let Some(rest) = after_eq.strip_prefix('\'') {
            rest.split('\'').next().unwrap_or("")
        } else {
            after_eq
                .split(|c: char| c.is_ascii_whitespace() || matches!(c, ';' | '>' | '"' | '\''))
                .next()
                .unwrap_or("")
        };
        if let Some(enc) = Encoding::for_label(label.trim().as_bytes()) {
            return Some(enc);
        }
    }
    None
}

struct Text {
    value: String,
    limit: usize,
    separator: Option<char>,
    truncated: bool,
}

impl Text {
    fn new(limit: usize) -> Self {
        Self {
            value: String::new(),
            limit,
            separator: None,
            truncated: false,
        }
    }

    fn push(&mut self, c: char) {
        if self.value.len() + c.len_utf8() > self.limit {
            self.truncated = true;
        } else if !self.truncated {
            self.value.push(c);
        }
    }

    fn separate(&mut self, c: char) {
        if !self.value.is_empty() && self.separator != Some('\n') {
            self.separator = Some(c);
        }
    }

    fn html(&mut self, text: &str) {
        for c in text.chars() {
            if self.truncated {
                break;
            }
            if c.is_whitespace() {
                self.separate(' ');
            } else if !c.is_control() {
                if let Some(separator) = self.separator.take() {
                    // Keep the returned body free of a separator without its next character.
                    if self.value.len() + separator.len_utf8() + c.len_utf8() > self.limit {
                        self.truncated = true;
                        break;
                    }
                    self.push(separator);
                }
                self.push(c);
            }
        }
    }
}

fn suppressed(element: ElementRef<'_>) -> bool {
    let value = element.value();
    matches!(
        value.name(),
        "script" | "style" | "template" | "noscript" | "iframe" | "object" | "svg" | "canvas"
    ) || value.attr("hidden").is_some()
}

fn block_element(name: &str) -> bool {
    matches!(
        name,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "br"
            | "dd"
            | "details"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hr"
            | "li"
            | "main"
            | "nav"
            | "ol"
            | "p"
            | "pre"
            | "section"
            | "summary"
            | "table"
            | "td"
            | "th"
            | "tr"
            | "ul"
    )
}

fn html_body(
    body: ElementRef<'_>,
    text: &mut Text,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<(), WebReadError> {
    if suppressed(body) {
        return Ok(());
    }
    // Iterative walk keeps hostile nesting away from the thread stack. Traversal
    // state is proportional to depth, and ignored subtrees are never visited.
    let mut stack = vec![(body.children(), false)];
    let mut steps = 0_u64;
    while let Some((children, block)) = stack.last_mut() {
        if steps.is_multiple_of(256) {
            check_time(cancel, deadline)?;
        }
        steps += 1;
        if text.truncated {
            break;
        }
        let Some(node) = children.next() else {
            if *block {
                text.separate('\n');
            }
            stack.pop();
            continue;
        };
        if let Some(node_text) = node.value().as_text() {
            text.html(node_text);
        } else if let Some(element) = ElementRef::wrap(node)
            && !suppressed(element)
        {
            let block = block_element(element.value().name());
            if block {
                text.separate('\n');
            }
            stack.push((element.children(), block));
        }
    }
    Ok(())
}

fn extract(
    requested_url: String,
    entity: Entity,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<WebReadResult, WebReadError> {
    check_time(cancel, deadline)?;
    let (decompressed, source_truncated) = decompress_entity(
        entity.meta.encoding,
        &entity.bytes,
        entity.source_truncated,
        cancel,
        deadline,
    )?;
    check_time(cancel, deadline)?;
    let digest = format!("{:x}", Sha256::digest(&decompressed));
    let encoding = entity
        .meta
        .charset
        .or_else(|| match entity.meta.media {
            Media::Html(_) => sniff_html_meta_charset(&decompressed),
            Media::Plain(_) => None,
        })
        .unwrap_or(encoding_rs::UTF_8);
    let (decoded, _, _) = encoding.decode(&decompressed);
    let source = decoded.strip_prefix('\u{feff}').unwrap_or(&decoded);
    let mut body = Text::new(BODY_BYTES);
    let mut title = Text::new(TITLE_BYTES);
    match entity.meta.media {
        Media::Html(_) => {
            let html = Html::parse_document(source);
            check_time(cancel, deadline)?;
            let root = html.root_element();
            if !suppressed(root) {
                if let Some(head) = root.child_elements().find(|e| e.value().name() == "head")
                    && !suppressed(head)
                    && let Some(element) =
                        head.child_elements().find(|e| e.value().name() == "title")
                    && !suppressed(element)
                {
                    for text in element.text() {
                        title.html(text);
                        if title.truncated {
                            break;
                        }
                    }
                }
                if let Some(element) = root.child_elements().find(|e| e.value().name() == "body") {
                    html_body(element, &mut body, cancel, deadline)?;
                }
            }
        }
        Media::Plain(_) => {
            for c in source
                .chars()
                .filter(|c| !c.is_control() || matches!(c, '\r' | '\n' | '\t'))
            {
                body.push(c);
                if body.truncated {
                    break;
                }
            }
        }
    }
    check_time(cancel, deadline)?;
    Ok(WebReadResult {
        requested_url,
        final_url: entity.url.to_string(),
        fetched_at: entity.fetched_at,
        media_type: entity.meta.media.as_str(),
        status: StatusCode::OK.as_u16(),
        title: (!title.value.is_empty()).then_some(title.value),
        body: body.value,
        truncated: source_truncated || title.truncated || body.truncated,
        source_sha256: digest,
        untrusted: true,
    })
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::future::Future;
    use std::net::SocketAddr;

    pub(super) const HOST: &str = "fixture.example";
    pub(super) const OTHER_HOST: &str = "other.fixture.example";
    tokio::task_local! {
        pub(super) static TRANSPORT: SocketAddr;
    }

    pub(super) fn is_fixture_host(host: &str) -> bool {
        host == HOST || host == OTHER_HOST
    }

    pub(crate) async fn with_transport<T>(
        socket: SocketAddr,
        future: impl Future<Output = T>,
    ) -> T {
        assert!(socket.ip().is_loopback());
        TRANSPORT.scope(socket, future).await
    }
}

#[cfg(test)]
mod tests;
