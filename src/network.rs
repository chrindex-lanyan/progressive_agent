//! Explicit outbound HTTP routing. A live setting is shared across catalog
//! replacements and already resolved models. Never change process-wide ENV.
use std::sync::{Arc, Mutex, RwLock};

use reqwest::{Client, ClientBuilder, Proxy, Url};

// The saved key and validation code predate workbench-wide routing.
pub(crate) const INVALID_PROXY: &str = "invalid_web_read_proxy";
const MAX_PROXY_BYTES: usize = 2_048;

/// Validates the workbench HTTP proxy shared by web.read, providers and MCP.
/// Accepts `http://` and `https://` proxies without embedded credentials, query,
/// fragment, or path segments so global settings never persist proxy secrets.
pub(crate) fn validate_proxy_url(raw: &str) -> Result<String, &'static str> {
    if raw.is_empty()
        || raw.len() > MAX_PROXY_BYTES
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

#[derive(Clone, Default)]
pub(crate) struct NetworkProxy(Arc<RwLock<Option<String>>>);

impl NetworkProxy {
    pub(crate) fn new(url: Option<String>) -> Self {
        Self(Arc::new(RwLock::new(url)))
    }

    pub(crate) fn get(&self) -> Option<String> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn set(&self, url: Option<String>) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = url;
    }

    /// Explicit provider routes win. Do not resolve external names locally
    /// just to choose a proxy, including for hosts only the proxy can resolve.
    pub(crate) fn route(&self, endpoint: &Url, explicit: Option<String>) -> Self {
        if explicit.is_some() || local_target(endpoint) {
            Self::new(explicit)
        } else {
            self.clone()
        }
    }
}

fn local_target(url: &Url) -> bool {
    use std::net::IpAddr;
    let address = match url.host() {
        Some(url::Host::Domain(host)) => {
            let host = host.trim_end_matches('.');
            return !host.contains('.')
                || host.ends_with(".localhost")
                || host.ends_with(".local")
                || host.ends_with(".home.arpa");
        }
        Some(url::Host::Ipv4(ip)) => IpAddr::V4(ip),
        Some(url::Host::Ipv6(ip)) => IpAddr::V6(ip).to_canonical(),
        None => return true,
    };
    match address {
        IpAddr::V4(ip) => {
            ip.is_loopback() || ip.is_unspecified() || ip.is_private() || ip.is_link_local()
        }
        IpAddr::V6(ip) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
        }
    }
}

pub(crate) fn build_http(builder: ClientBuilder, proxy: Option<&str>) -> reqwest::Result<Client> {
    let mut builder = builder.no_proxy();
    if let Some(url) = proxy {
        builder = builder.proxy(Proxy::all(url)?);
    }
    builder.build()
}

/// Keep connection pooling within a route. On a settings change, only new
/// requests switch pools; an in-flight response retains its original client.
pub(crate) struct RoutedHttp {
    pub(crate) proxy: NetworkProxy,
    builder: Box<dyn Fn() -> ClientBuilder + Send + Sync>,
    pool: Mutex<(Option<String>, Client)>,
}

impl RoutedHttp {
    pub(crate) fn new(
        proxy: NetworkProxy,
        builder: impl Fn() -> ClientBuilder + Send + Sync + 'static,
    ) -> reqwest::Result<Arc<Self>> {
        let url = proxy.get();
        let client = build_http(builder(), url.as_deref())?;
        Ok(Arc::new(Self {
            proxy,
            builder: Box::new(builder),
            pool: Mutex::new((url, client)),
        }))
    }

    pub(crate) fn client(&self) -> reqwest::Result<Client> {
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let url = self.proxy.get();
        if url != pool.0 {
            let client = build_http((self.builder)(), url.as_deref())?;
            *pool = (url, client);
        }
        Ok(pool.1.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_routes_and_explicit_provider_proxies_ignore_global_edits() {
        let network = NetworkProxy::default();
        let endpoint = Url::parse("https://provider.example/v1").unwrap();
        let external = network.route(&endpoint, None);
        let override_url = Some("http://private-proxy:7890".to_owned());
        let fixed = network.route(&endpoint, override_url.clone());
        network.set(Some("https://global.example".to_owned()));
        for host in [
            "localhost",
            "dev.localhost.",
            "ollama",
            "nas.local",
            "127.0.0.2",
            "[::1]",
            "[::ffff:127.0.0.1]",
            "192.168.1.2",
            "10.0.0.1",
            "172.16.1.2",
            "[fd00::1]",
        ] {
            let local = Url::parse(&format!("http://{host}:11434")).unwrap();
            assert!(network.route(&local, None).get().is_none(), "{host}");
        }
        assert_eq!(external.get().as_deref(), Some("https://global.example"));
        assert_eq!(fixed.get(), override_url);
        network.set(None);
        assert_eq!(external.get(), None);
        assert_eq!(fixed.get(), override_url);
    }
}
