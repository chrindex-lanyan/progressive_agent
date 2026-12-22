//! Explicit, bounded reads of public HTTP(S) documents.

use std::future::Future;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{ACCEPT, ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_TYPE, LOCATION};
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
const SOURCE_BYTES: usize = 1_048_576;
const BODY_BYTES: usize = 98_304;
const TITLE_BYTES: usize = 1_024;
const MAX_REDIRECTS: usize = 3;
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
const REDIRECT_ORIGIN: &str = "web_read_redirect_origin";
const REDIRECT_LIMIT: &str = "web_read_redirect_limit";
const MEDIA_TYPE: &str = "web_read_media_type";
const CONTENT_ENCODING_ERROR: &str = "web_read_content_encoding";
const SOURCE_LIMIT: &str = "web_read_source_limit";
const UTF8: &str = "web_read_invalid_utf8";
const PARSE: &str = "web_read_parse";
const TIMEOUT: &str = "web_read_timeout";
const CANCELLED: &str = "web_read_cancelled";

#[derive(Debug)]
pub(crate) struct WebReadError {
    code: &'static str,
    status: Option<u16>,
}

impl WebReadError {
    fn new(code: &'static str) -> Self {
        Self { code, status: None }
    }

    fn with_status(code: &'static str, status: StatusCode) -> Self {
        Self {
            code,
            status: Some(status.as_u16()),
        }
    }

    pub(crate) fn code(&self) -> &'static str {
        self.code
    }

    pub(crate) fn http_status(&self) -> Option<u16> {
        self.status
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.code == CANCELLED
    }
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
    if host == test_support::HOST {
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

fn redirect_url(initial: &Url, current: &Url, location: &str) -> Result<Url, WebReadError> {
    let malformed = || WebReadError::new(REDIRECT);
    validate_url_text(location).map_err(|_| malformed())?;
    let target = if let Some(rest) = location.strip_prefix("//") {
        normalize_url(&format!("{}://{rest}", current.scheme())).map_err(|_| malformed())?
    } else if Url::parse(location).is_ok() {
        normalize_url(location).map_err(|_| malformed())?
    } else {
        let joined = current.join(location).map_err(|_| malformed())?;
        normalize_url(joined.as_str()).map_err(|_| malformed())?
    };
    if target.origin() != initial.origin() {
        return Err(WebReadError::new(REDIRECT_ORIGIN));
    }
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
    if host == test_support::HOST {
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
            let absolute = format!("{host}.");
            let cancel = cancel.clone();
            blocking(&DNS_SLOTS, DNS, move || {
                // A queued worker must not begin resolution after cancellation.
                check_time(&cancel, deadline)?;
                (absolute.as_str(), port)
                    .to_socket_addrs()
                    .map(|addresses| addresses.take(MAX_ADDRESSES + 1).collect())
                    .map_err(|_| WebReadError::new(DNS))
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
    Html,
    Plain,
}

impl Media {
    fn as_str(self) -> &'static str {
        match self {
            Self::Html => "text/html",
            Self::Plain => "text/plain",
        }
    }
}

fn response_media(response: &reqwest::Response) -> Result<Media, WebReadError> {
    let headers = response.headers();
    let mut encodings = headers.get_all(CONTENT_ENCODING).iter();
    if encodings
        .next()
        .is_some_and(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
        || encodings.next().is_some()
    {
        return Err(WebReadError::new(CONTENT_ENCODING_ERROR));
    }
    let mut types = headers.get_all(CONTENT_TYPE).iter();
    let value = types
        .next()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<mime::Mime>().ok())
        .ok_or(WebReadError::new(MEDIA_TYPE))?;
    let mut charsets = value.params().filter(|(name, _)| *name == mime::CHARSET);
    if types.next().is_some()
        || charsets
            .next()
            .is_some_and(|(_, value)| !value.as_str().eq_ignore_ascii_case("utf-8"))
        || charsets.next().is_some()
    {
        return Err(WebReadError::new(MEDIA_TYPE));
    }
    match value.essence_str() {
        "text/html" => Ok(Media::Html),
        "text/plain" => Ok(Media::Plain),
        _ => Err(WebReadError::new(MEDIA_TYPE)),
    }
}

struct Entity {
    url: Url,
    fetched_at: DateTime<Utc>,
    media: Media,
    bytes: Vec<u8>,
}

async fn read_entity(
    initial: &Url,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<Entity, WebReadError> {
    let dns = Arc::new(destination(initial, cancel, deadline).await?);
    let client = Client::builder()
        .dns_resolver2(dns.clone())
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .referer(false)
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .pool_max_idle_per_host(0)
        .build()
        .map_err(|_| WebReadError::new(HTTP))?;
    let mut url = initial.clone();
    for redirects in 0..=MAX_REDIRECTS {
        check_time(cancel, deadline)?;
        let mut response = client
            .get(url.clone())
            .header(ACCEPT, "text/html, text/plain")
            .header(ACCEPT_ENCODING, "identity")
            .send()
            .await
            .map_err(|_| WebReadError::new(HTTP))?;
        let status = response.status();
        if !response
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
            url = redirect_url(initial, &url, location)
                .map_err(|error| WebReadError::with_status(error.code, status))?;
            continue;
        }
        if status != StatusCode::OK {
            return Err(WebReadError::with_status(HTTP, status));
        }
        let media = response_media(&response)?;
        if response
            .content_length()
            .is_some_and(|length| length > SOURCE_BYTES as u64)
        {
            return Err(WebReadError::new(SOURCE_LIMIT));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| WebReadError::new(HTTP))?
        {
            if chunk.len() > SOURCE_BYTES - bytes.len() {
                return Err(WebReadError::new(SOURCE_LIMIT));
            }
            bytes.extend_from_slice(&chunk);
        }
        return Ok(Entity {
            url,
            fetched_at: Utc::now(),
            media,
            bytes,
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
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<WebReadResult, WebReadError> {
    let deadline = deadline.min(Instant::now() + READ_TIMEOUT);
    within(cancel, deadline, async {
        // Bound both in-flight reads and accepted entities queued for parsing.
        let _permit = REQUEST_SLOTS
            .try_acquire()
            .map_err(|_| WebReadError::new(BUSY))?;
        let entity = read_entity(&request.0, cancel, deadline).await?;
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
    let source = std::str::from_utf8(&entity.bytes).map_err(|_| WebReadError::new(UTF8))?;
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let mut body = Text::new(BODY_BYTES);
    let mut title = Text::new(TITLE_BYTES);
    match entity.media {
        Media::Html => {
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
        Media::Plain => {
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
        media_type: entity.media.as_str(),
        status: StatusCode::OK.as_u16(),
        title: (!title.value.is_empty()).then_some(title.value),
        body: body.value,
        truncated: title.truncated || body.truncated,
        source_sha256: format!("{:x}", Sha256::digest(&entity.bytes)),
        untrusted: true,
    })
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::future::Future;
    use std::net::SocketAddr;

    pub(super) const HOST: &str = "fixture.example";
    tokio::task_local! {
        pub(super) static TRANSPORT: SocketAddr;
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
