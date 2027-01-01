//! Detect on the host only. Workers receive a snapshot, never the host
//! environment, proxy credentials or a command to run on an SSH target.
use super::{Url, validate_proxy_url};
use pa_plugin_protocol::proxy::matches_exception;
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProxyMode {
    #[default]
    Direct,
    Manual,
    Auto,
    System,
}

impl ProxyMode {
    pub(crate) fn legacy(url: Option<&str>) -> Self {
        if url.is_some() {
            Self::Manual
        } else {
            Self::Direct
        }
    }

    pub(crate) fn detect(self, manual: Option<String>) -> ProxyRoutes {
        match self {
            Self::Direct => ProxyRoutes::default(),
            Self::Manual => ProxyRoutes::fixed(manual),
            Self::System => system(),
            Self::Auto => automatic(|key| std::env::var(key).ok(), system),
        }
    }
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
enum Route {
    #[default]
    Direct,
    Proxy(String),
    Unsupported,
}

impl Route {
    fn address(raw: &str) -> Self {
        let raw = raw.trim();
        if raw.is_empty() {
            return Self::Direct;
        }
        let url = if raw.contains("://") {
            raw.to_owned()
        } else {
            format!("http://{raw}")
        };
        validate_proxy_url(&url)
            .map(Self::Proxy)
            .unwrap_or(Self::Unsupported)
    }
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProxyRoutes {
    http: Route,
    https: Route,
    bypass: Vec<String>,
}

impl ProxyRoutes {
    pub(crate) fn fixed(url: Option<String>) -> Self {
        let route = url.map(Route::Proxy).unwrap_or_default();
        Self {
            http: route.clone(),
            https: route,
            ..Default::default()
        }
    }

    fn unsupported() -> Self {
        Self {
            http: Route::Unsupported,
            https: Route::Unsupported,
            ..Default::default()
        }
    }

    pub(crate) fn exceptions(&mut self, list: &str) {
        self.bypass.extend(
            list.split([',', ';'])
                .map(str::trim)
                .filter(|v| !v.is_empty() && *v != "<local>")
                .map(|v| v.to_ascii_lowercase()),
        );
    }

    pub(crate) fn for_url(&self, url: &Url) -> Result<Option<&str>, &'static str> {
        if self.bypass.iter().any(|rule| matches_exception(rule, url)) {
            return Ok(None);
        }
        match if url.scheme() == "https" {
            &self.https
        } else {
            &self.http
        } {
            Route::Direct => Ok(None),
            Route::Proxy(address) => Ok(Some(address)),
            Route::Unsupported => Err(super::INVALID_PROXY),
        }
    }

    /// Translate host rules once per navigation. Chromium routes each resource
    /// by its own destination, even on a page whose main URL bypasses the proxy.
    pub(crate) fn browser(
        &self,
        url: &Url,
    ) -> Result<pa_plugin_protocol::workspace::BrowserProxy, &'static str> {
        use pa_plugin_protocol::workspace::BrowserProxy;
        if self.bypass.iter().any(|rule| rule == "*") {
            return Ok(BrowserProxy::default());
        }
        if !super::local_target(url) && self.for_url(url).is_err() {
            return Err("browser_proxy_unsupported");
        }
        let mut servers = Vec::new();
        let mut unsupported_schemes = Vec::new();
        for (scheme, route) in [("http", &self.http), ("https", &self.https)] {
            match route {
                Route::Proxy(address) => servers.push(format!("{scheme}={address}")),
                Route::Unsupported => unsupported_schemes.push(scheme.to_owned()),
                Route::Direct => {}
            }
        }
        if servers.is_empty() && unsupported_schemes.is_empty() {
            return Ok(BrowserProxy::default());
        }

        // Chromium implicitly bypasses loopback and link-local addresses.
        let mut bypass = String::from(
            "<local>;*.localhost;*.local;*.home.arpa;0.0.0.0;[::];10.0.0.0/8;172.16.0.0/12;192.168.0.0/16;fc00::/7",
        );
        for rule in &self.bypass {
            if !rule
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".-_*:[]/".contains(&c))
            {
                continue;
            }
            let host = rule.trim_start_matches('.');
            if host.is_empty() {
                continue;
            }
            bypass.push(';');
            bypass.push_str(host);
            // PA domain exceptions include the apex and all its subdomains.
            if !host.contains(['*', '/', '['])
                && host
                    .split(':')
                    .next()
                    .is_some_and(|name| name.parse::<std::net::IpAddr>().is_err())
                && host.matches(':').count() <= 1
            {
                bypass.push_str(";*.");
                bypass.push_str(host);
            }
        }
        Ok(BrowserProxy {
            server: servers.join(";"),
            bypass,
            unsupported_schemes,
        })
    }

    pub(crate) fn https(&self) -> Option<String> {
        match &self.https {
            Route::Proxy(address) => Some(address.clone()),
            _ => None,
        }
    }

    pub(crate) fn status(&self) -> &'static str {
        use Route::*;
        match (&self.http, &self.https) {
            (Unsupported, _) | (_, Unsupported) => "unsupported",
            (Proxy(_), Proxy(_)) => "both",
            (Proxy(_), Direct) => "http",
            (Direct, Proxy(_)) => "https",
            _ => "direct",
        }
    }
}

fn automatic(
    read: impl Fn(&str) -> Option<String>,
    fallback: impl FnOnce() -> ProxyRoutes,
) -> ProxyRoutes {
    let env = |key: &str| {
        [key.to_lowercase(), key.to_owned()]
            .iter()
            .filter_map(|name| read(name))
            .find(|s| !s.trim().is_empty())
    };
    let all = env("ALL_PROXY");
    let http = env("HTTP_PROXY").or_else(|| all.clone());
    let https = env("HTTPS_PROXY").or(all);
    let mut routes = if http.is_none() || https.is_none() {
        fallback()
    } else {
        ProxyRoutes::default()
    };
    if let Some(value) = http {
        routes.http = Route::address(&value);
    }
    if let Some(value) = https {
        routes.https = Route::address(&value);
    }
    if let Some(value) = env("NO_PROXY") {
        routes.exceptions(&value);
    }
    routes
}

#[cfg(any(windows, test))]
fn windows_settings(server: &str, exceptions: &str) -> ProxyRoutes {
    let mut routes = ProxyRoutes::default();
    for entry in server.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        if let Some((scheme, address)) = entry.split_once('=') {
            // The key is the destination protocol. Both values normally
            // designate a plain HTTP proxy, including for CONNECT.
            match scheme.trim().to_ascii_lowercase().as_str() {
                "http" => routes.http = Route::address(address),
                "https" => routes.https = Route::address(address),
                _ => {}
            }
        } else {
            routes.http = Route::address(entry);
            routes.https = routes.http.clone();
        }
    }
    if !server.is_empty() && routes.status() == "direct" {
        routes = ProxyRoutes::unsupported();
    }
    routes.exceptions(exceptions);
    routes
}

#[cfg(windows)]
fn system() -> ProxyRoutes {
    use windows_sys::Win32::{
        Foundation::GlobalFree,
        Networking::WinHttp::{
            WINHTTP_CURRENT_USER_IE_PROXY_CONFIG, WinHttpGetIEProxyConfigForCurrentUser,
        },
    };
    let mut config = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG::default();
    // SAFETY: the output structure lives through the call. On success all
    // non-null strings are NUL-terminated and individually owned by us.
    unsafe {
        if WinHttpGetIEProxyConfigForCurrentUser(&mut config) == 0 {
            return ProxyRoutes::default();
        }
        let copy = |ptr: *mut u16| {
            if ptr.is_null() {
                return String::new();
            }
            let mut len = 0;
            while *ptr.add(len) != 0 {
                len += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
        };
        let mut routes = windows_settings(&copy(config.lpszProxy), &copy(config.lpszProxyBypass));
        if config.lpszProxy.is_null() && !config.lpszAutoConfigUrl.is_null() {
            routes = ProxyRoutes::unsupported();
        }
        for ptr in [
            config.lpszProxy,
            config.lpszProxyBypass,
            config.lpszAutoConfigUrl,
        ] {
            if !ptr.is_null() {
                GlobalFree(ptr.cast());
            }
        }
        routes
    }
}

#[cfg(not(windows))]
fn system() -> ProxyRoutes {
    if std::env::var("XDG_CURRENT_DESKTOP")
        .is_ok_and(|s| s.split(':').any(|de| de.eq_ignore_ascii_case("KDE")))
    {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|p| std::path::PathBuf::from(p).join(".config"))
            });
        return config
            .and_then(|dir| std::fs::read_to_string(dir.join("kioslaverc")).ok())
            .map(|contents| kde(&contents))
            .unwrap_or_default();
    }
    // Run the host utility with its own GLib rather than AppImage's libraries.
    std::process::Command::new("/usr/bin/gsettings")
        .args(["list-recursively", "org.gnome.system.proxy"])
        .env_remove("LD_LIBRARY_PATH")
        .env_remove("GSETTINGS_SCHEMA_DIR")
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| gnome(&String::from_utf8_lossy(&out.stdout)))
        .unwrap_or_default()
}

#[cfg(any(not(windows), test))]
fn gnome(text: &str) -> ProxyRoutes {
    let mut routes = ProxyRoutes::default();
    let get = |key: &str| {
        text.lines()
            .find_map(|line| {
                line.strip_prefix("org.gnome.system.proxy")
                    .and_then(|s| s.strip_prefix(key))
                    .map(|s| s.trim().trim_matches('\''))
            })
            .unwrap_or("")
    };
    match get(" mode ") {
        "manual" => {}
        "auto" => return ProxyRoutes::unsupported(),
        _ => return routes,
    }
    let address = |host: &str, port: &str| {
        if host.is_empty() || port == "0" {
            return Route::Direct;
        }
        let host = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.to_owned()
        };
        Route::address(&format!("{host}:{port}"))
    };
    routes.http = address(get(".http host "), get(".http port "));
    if get(".http use-authentication ") == "true" && routes.http != Route::Direct {
        routes.http = Route::Unsupported;
    }
    routes.https = address(get(".https host "), get(".https port "));
    if routes.https == Route::Direct {
        routes.https = routes.http.clone();
    }
    if routes.status() == "direct" && !get(".socks host ").is_empty() {
        routes = ProxyRoutes::unsupported();
    }
    for token in get(" ignore-hosts ").trim_matches(['[', ']']).split(',') {
        routes.exceptions(token.trim().trim_matches('\''));
    }
    routes
}

#[cfg(any(not(windows), test))]
fn kde(text: &str) -> ProxyRoutes {
    let mut routes = ProxyRoutes::default();
    let section = text
        .lines()
        .skip_while(|line| line.trim() != "[Proxy Settings]")
        .skip(1)
        .take_while(|line| !line.starts_with('['));
    let get = |key: &str| {
        section
            .clone()
            .find_map(|line| {
                line.split_once('=')
                    .filter(|(k, _)| *k == key)
                    .map(|(_, s)| s.trim())
            })
            .unwrap_or("")
    };
    match get("ProxyType") {
        "1" => {}
        "" | "0" => return routes,
        _ => return ProxyRoutes::unsupported(),
    }
    routes.http = Route::address(&get("httpProxy").replace(' ', ":"));
    routes.https = Route::address(&get("httpsProxy").replace(' ', ":"));
    if get("ReversedException") == "true"
        || (routes.status() == "direct" && !get("socksProxy").is_empty())
    {
        return ProxyRoutes::unsupported();
    }
    routes.exceptions(get("NoProxyFor"));
    routes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::NetworkProxy;

    fn url(raw: &str) -> Url {
        Url::parse(raw).unwrap()
    }

    #[test]
    fn browser_uses_per_scheme_routes_and_expands_domain_exceptions() {
        let site = url("https://example.org");
        assert!(
            ProxyRoutes::default()
                .browser(&site)
                .unwrap()
                .server
                .is_empty()
        );
        let rules = automatic(
            |key| match key {
                "HTTPS_PROXY" => Some("https://proxy.test:8888".into()),
                "NO_PROXY" => Some(".corp.test,other.test:8443,100.64.0.0/10".into()),
                _ => None,
            },
            || windows_settings("http=127.0.0.1:7890", "*.skip.test;<local>"),
        );
        let browser = rules.browser(&site).unwrap();
        assert_eq!(
            browser.server,
            "http=http://127.0.0.1:7890;https=https://proxy.test:8888"
        );
        assert!(browser.bypass.contains(
            ";*.skip.test;corp.test;*.corp.test;other.test:8443;*.other.test:8443;100.64.0.0/10"
        ));
        assert!(browser.bypass.contains("192.168.0.0/16"));
        let rules = windows_settings("http=127.0.0.1:7890;https=socks5://proxy.test", "");
        let mixed = rules.browser(&url("http://example.org")).unwrap();
        assert_eq!(mixed.server, "http=http://127.0.0.1:7890");
        assert_eq!(mixed.unsupported_schemes, ["https"]);
        assert!(rules.browser(&site).is_err());
        let mut rules = ProxyRoutes::unsupported();
        assert!(rules.browser(&site).is_err());
        rules.exceptions("corp.test");
        let local = rules.browser(&url("http://localhost")).unwrap();
        assert_eq!(local.unsupported_schemes, ["http", "https"]);
        assert!(local.bypass.contains(";corp.test;*.corp.test"));
    }

    #[test]
    fn auto_prefers_environment_per_scheme_and_honors_exceptions() {
        let rules = automatic(
            |key| match key {
                "https_proxy" => Some("127.0.0.1:3456".into()),
                "NO_PROXY" => {
                    Some("example.net,.internal.test,other.org:8443,100.64.0.0/10".into())
                }
                _ => None,
            },
            || {
                windows_settings(
                    "http=proxy.test:80;https=other.test:3080",
                    "*.skip.test;<local>",
                )
            },
        );
        assert_eq!(
            rules.for_url(&url("http://example.org")).unwrap(),
            Some("http://proxy.test")
        );
        assert_eq!(
            rules.for_url(&url("https://example.org")).unwrap(),
            Some("http://127.0.0.1:3456")
        );
        for direct in [
            "https://example.net",
            "https://x.Example.net",
            "http://a.internal.test",
            "http://www.skip.test",
            "https://other.org:8443",
            "http://100.95.0.3",
        ] {
            assert_eq!(rules.for_url(&url(direct)).unwrap(), None, "{direct}");
        }
        assert!(
            rules
                .for_url(&url("https://notexample.net"))
                .unwrap()
                .is_some()
        );
        assert!(rules.for_url(&url("https://other.org")).unwrap().is_some());
    }

    #[test]
    fn all_proxy_skips_system_and_unusable_addresses_are_not_forwarded() {
        let rules = automatic(
            |key| (key == "ALL_PROXY").then(|| "http://localhost:7890".into()),
            || panic!(),
        );
        assert_eq!(rules.status(), "both");
        let rules = automatic(
            |key| (key == "all_proxy").then(|| "http://name:secret@localhost:7890".into()),
            || panic!(),
        );
        assert_eq!(rules.status(), "unsupported");
        assert!(rules.for_url(&url("https://example.org")).is_err());
        assert!(!serde_json::to_string(&rules).unwrap().contains("secret"));
    }

    #[test]
    fn desktop_proxy_rules_remain_live_for_previously_resolved_endpoints() {
        let network = NetworkProxy::default();
        let target = network.route(&url("https://api.example.org"), None);
        let local = network.route(&url("http://localhost:8090"), None);
        let rules = gnome(
            "org.gnome.system.proxy mode 'manual'\norg.gnome.system.proxy.http host 'localhost'\norg.gnome.system.proxy.http port 8080\norg.gnome.system.proxy ignore-hosts ['*.example.org', '127.0.0.1']",
        );
        assert_eq!(rules.https().as_deref(), Some("http://localhost:8080"));
        network.publish(rules);
        assert!(target.resolve().unwrap().is_none());
        network.publish(kde(
            "[Proxy Settings]\nProxyType=1\nhttpsProxy=http://localhost 8118\nNoProxyFor=other.org",
        ));
        assert_eq!(
            target.resolve().unwrap().as_deref(),
            Some("http://localhost:8118")
        );
        network.publish(windows_settings(
            "https=localhost:8888;http=localhost:9999",
            "",
        ));
        assert_eq!(
            target.resolve().unwrap().as_deref(),
            Some("http://localhost:8888")
        );
        assert!(local.resolve().unwrap().is_none());
        network.publish(ProxyRoutes::default());
        assert!(target.resolve().unwrap().is_none());
    }
}
