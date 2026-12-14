//! WebView navigation, download policy and window-title sanitization.
//!
//! Only the exact loopback origin Core was started on may load in the WebView.
//! Other HTTP(S) links leave through the system browser; local and executable
//! schemes are denied. This runs in the Rust shell, not in page JavaScript.

use std::path::Path;

use url::Url;

pub const DEFAULT_WINDOW_TITLE: &str = "Progressive Agent";
pub const DEFAULT_DOWNLOAD_NAME: &str = "download";
const MAX_FILENAME_CHARS: usize = 180;
const MAX_TITLE_CHARS: usize = 120;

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
    match url.scheme() {
        "tauri" => matches!(url.host_str(), Some("localhost" | "tauri.localhost")),
        "http" | "https" => url.host_str() == Some("tauri.localhost") && url.port().is_none(),
        _ => false,
    }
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
    let Ok(origin) = Url::parse(app_origin) else {
        return false;
    };
    if url.origin() == origin.origin() {
        return true;
    }
    let prefix = format!("blob:{}/", origin.origin().ascii_serialization());
    url.scheme() == "blob" && url.as_str().starts_with(&prefix)
}

fn sanitize_filename_component(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|ch| !ch.is_control())
        .map(|ch| if matches!(ch, '/' | '\\') { '_' } else { ch })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.chars().all(|ch| ch == '.')
    {
        return None;
    }
    if trimmed.chars().count() <= MAX_FILENAME_CHARS {
        return Some(trimmed.to_owned());
    }
    // Preserve a short extension when truncating very long filenames.
    if let Some((stem, ext)) = trimmed.rsplit_once('.') {
        let ext_chars = ext.chars().count();
        if !stem.is_empty() && (1..=16).contains(&ext_chars) {
            let keep = MAX_FILENAME_CHARS.saturating_sub(ext_chars + 1);
            let short_stem: String = stem.chars().take(keep).collect();
            if !short_stem.is_empty() {
                return Some(format!("{short_stem}.{ext}"));
            }
        }
    }
    Some(trimmed.chars().take(MAX_FILENAME_CHARS).collect())
}

/// Choose a safe suggested filename for a native save dialog.
///
/// Prefers the filename WebKitGTK populated into `destination` (from
/// `<a download>` or `Content-Disposition`), then falls back to the last URL
/// path segment for non-blob URLs, and finally `"download"`.
pub fn suggested_download_filename(url: &Url, destination: &Path) -> String {
    if let Some(name) = destination.file_name().and_then(|value| value.to_str())
        && let Some(clean) = sanitize_filename_component(name)
    {
        return clean;
    }
    if url.scheme() != "blob"
        && let Some(segments) = url.path_segments()
        && let Some(last) = segments.rev().find(|segment| !segment.is_empty())
        && let Some(clean) = sanitize_filename_component(last)
    {
        return clean;
    }
    DEFAULT_DOWNLOAD_NAME.to_owned()
}

/// Normalize a WebView `document.title` into a safe single-line native window
/// title, falling back to `"Progressive Agent"` when empty.
pub fn sanitize_window_title(raw: &str) -> String {
    let mut normalized = String::new();
    let mut prev_space = false;
    for ch in raw.chars() {
        let mapped = if ch.is_control() || ch.is_whitespace() {
            ' '
        } else {
            ch
        };
        if mapped == ' ' {
            if !normalized.is_empty() && !prev_space {
                normalized.push(' ');
                prev_space = true;
            }
        } else {
            normalized.push(mapped);
            prev_space = false;
        }
        if normalized.chars().count() >= MAX_TITLE_CHARS {
            break;
        }
    }
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        DEFAULT_WINDOW_TITLE.to_owned()
    } else {
        trimmed.to_owned()
    }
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
            "http://tauri.localhost:8080/",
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
        assert!(download_allowed(
            &parse("blob:http://127.0.0.1:41234/1234"),
            "http://127.0.0.1:41234/nested"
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

    #[test]
    fn suggested_download_filename_sanitizes_and_falls_back() {
        let origin_url = parse("http://127.0.0.1:41234/files/report.json?v=1");
        assert_eq!(
            suggested_download_filename(&origin_url, Path::new("/tmp/session-export.md")),
            "session-export.md"
        );
        assert_eq!(
            suggested_download_filename(&origin_url, Path::new("")),
            "report.json"
        );
        assert_eq!(
            suggested_download_filename(&origin_url, Path::new("/tmp/..")),
            "report.json"
        );
        assert_eq!(
            suggested_download_filename(
                &parse("blob:http://127.0.0.1:41234/550e8400-e29b-41d4-a716-446655440000"),
                Path::new("/tmp/image-1234.png")
            ),
            "image-1234.png"
        );
        assert_eq!(
            suggested_download_filename(
                &parse("blob:http://127.0.0.1:41234/550e8400-e29b-41d4-a716-446655440000"),
                Path::new("")
            ),
            "download"
        );
        let long_name = format!("{}.json", "a".repeat(250));
        let truncated = suggested_download_filename(&origin_url, Path::new(&long_name));
        assert!(truncated.chars().count() <= MAX_FILENAME_CHARS);
        assert!(truncated.ends_with(".json"));
    }

    #[test]
    fn sanitize_window_title_normalizes_and_bounds_text() {
        assert_eq!(sanitize_window_title(""), DEFAULT_WINDOW_TITLE);
        assert_eq!(sanitize_window_title(" \n\t "), DEFAULT_WINDOW_TITLE);
        assert_eq!(
            sanitize_window_title("会话\n标题   Progressive Agent"),
            "会话 标题 Progressive Agent"
        );
        let long = "x".repeat(200);
        assert_eq!(
            sanitize_window_title(&long).chars().count(),
            MAX_TITLE_CHARS
        );
    }
}
