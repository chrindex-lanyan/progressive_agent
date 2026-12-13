//! WebView navigation and download URL policy.
//!
//! Only the exact loopback origin Core was started on may load in the WebView.
//! Other HTTP(S) links leave through the system browser; local and executable
//! schemes are denied. This runs in the Rust shell, not in page JavaScript.

use url::Url;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavigationDecision {
    Allow,
    OpenExternal,
    Deny,
}

pub fn origin_for(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

/// Tauri serves bundled placeholder assets from its custom protocol. The
/// placeholder is replaced by the loopback page once Core is ready.
pub fn is_app_asset_url(url: &Url) -> bool {
    matches!(url.scheme(), "tauri" | "http" | "https")
        && url
            .host_str()
            .is_some_and(|host| host == "tauri.localhost" || host == "localhost")
        && (url.scheme() == "tauri" || url.host_str() == Some("tauri.localhost"))
}

fn is_http_external(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https") && url.host_str().is_some()
}

fn same_origin(url: &Url, app_origin: &str) -> bool {
    Url::parse(app_origin)
        .map(|origin| url.origin() == origin.origin())
        .unwrap_or(false)
}

pub fn navigation_decision(url: &Url, app_origin: Option<&str>) -> NavigationDecision {
    if is_app_asset_url(url) {
        return NavigationDecision::Allow;
    }
    if let Some(origin) = app_origin
        && same_origin(url, origin)
    {
        return NavigationDecision::Allow;
    }
    if is_http_external(url) {
        return NavigationDecision::OpenExternal;
    }
    NavigationDecision::Deny
}

/// Downloads may only target the application origin or a blob emitted by that
/// origin. Blob URLs carry their creator origin in the URL itself, which is
/// enough to reject an arbitrary `blob:` string supplied by page content.
pub fn download_allowed(url: &Url, app_origin: &str) -> bool {
    if same_origin(url, app_origin) {
        return true;
    }
    let prefix = format!("blob:{}/", app_origin.trim_end_matches('/'));
    url.scheme() == "blob" && url.as_str().starts_with(&prefix)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(value: &str) -> Url {
        Url::parse(value).unwrap()
    }

    #[test]
    fn exact_loopback_origin_is_allowed() {
        let origin = origin_for(41234);
        assert_eq!(
            navigation_decision(&parse("http://127.0.0.1:41234/"), Some(&origin)),
            NavigationDecision::Allow
        );
        assert_eq!(
            navigation_decision(&parse("http://127.0.0.1:41234/session/1"), Some(&origin)),
            NavigationDecision::Allow
        );
    }

    #[test]
    fn lookalike_and_remote_http_origins_are_external() {
        let origin = origin_for(41234);
        for url in [
            "http://127.0.0.1:41235/",
            "http://localhost:41234/",
            "https://127.0.0.1:41234/",
            "https://example.com/",
        ] {
            assert_eq!(
                navigation_decision(&parse(url), Some(&origin)),
                NavigationDecision::OpenExternal,
                "{url}"
            );
        }
    }

    #[test]
    fn unsafe_schemes_are_denied() {
        let origin = origin_for(41234);
        for url in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,hello",
            "about:blank",
        ] {
            assert_eq!(
                navigation_decision(&parse(url), Some(&origin)),
                NavigationDecision::Deny,
                "{url}"
            );
        }
    }

    #[test]
    fn app_assets_are_allowed_before_core_is_ready() {
        for url in ["tauri://localhost/index.html", "http://tauri.localhost/"] {
            assert_eq!(
                navigation_decision(&parse(url), None),
                NavigationDecision::Allow,
                "{url}"
            );
        }
    }

    #[test]
    fn downloads_only_accept_the_app_origin_or_its_blobs() {
        let origin = origin_for(41234);
        assert!(download_allowed(
            &parse("http://127.0.0.1:41234/export"),
            &origin
        ));
        assert!(download_allowed(
            &parse("blob:http://127.0.0.1:41234/1234"),
            &origin
        ));
        assert!(!download_allowed(
            &parse("blob:http://127.0.0.1:41235/1234"),
            &origin
        ));
        assert!(!download_allowed(
            &parse("https://example.com/file"),
            &origin
        ));
    }
}
