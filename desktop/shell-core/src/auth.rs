//! Health and login wire helpers shared by the shell and its tests.

use serde::Deserialize;

use crate::Result;

/// The workspace service uses a host-scoped cookie; the legacy single
/// workspace adapter uses `pa_session`. The shell reads whichever name the
/// running Core actually returned instead of assuming one mode.
pub const SESSION_COOKIE_NAMES: [&str; 2] = ["pa_workbench_session", "pa_session"];

/// Document-start initialization script injected by the desktop WebView before
/// the WebUI's parser-blocking `theme.js` executes.
///
/// The desktop shell pre-authenticates via `POST /api/login` and injects the
/// `HttpOnly` session cookie before navigating to `http://127.0.0.1:<port>/`.
/// On a cold WebView launch, `sessionStorage` is empty, so `theme.js` would
/// otherwise render `#login-view` briefly before `app.mjs` finishes its first
/// authenticated bootstrap request. Seeding `progressive-agent.ui-boot-hint`
/// once per origin activates WebUI's existing pre-paint cloak (with its 1500ms
/// failsafe) without re-hiding `#login-view` after an explicit logout.
pub const DESKTOP_BOOT_CLOAK_SCRIPT: &str = r#"(function(){if(window.location.protocol!=="http:"||window.location.hostname!=="127.0.0.1")return;try{if(!window.sessionStorage.getItem("progressive-agent.desktop-boot-seeded")){window.sessionStorage.setItem("progressive-agent.desktop-boot-seeded","1");window.sessionStorage.setItem("progressive-agent.ui-boot-hint","1");}}catch(_){}})();"#;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Health {
    pub ready: bool,
    #[serde(default)]
    pub version: Option<String>,
}

/// Parse `GET /healthz`. A non-boolean `ready` is a protocol error rather than
/// a "not ready yet" signal, because retrying cannot fix a malformed response.
pub fn parse_health(body: &[u8]) -> Result<Health> {
    let health: Health = serde_json::from_slice(body)?;
    Ok(health)
}

pub fn login_origin(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

pub fn login_body(token: &str) -> String {
    serde_json::json!({ "token": token }).to_string()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginStatus {
    Success,
    Unauthorized,
    RateLimited,
    NotReady,
    Other(u16),
}

impl LoginStatus {
    /// 401 means the shell generated or passed the wrong token; retrying the
    /// same token only burns the login limiter. 429 gets at most one backoff.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Unauthorized | Self::Other(_))
    }
}

pub fn classify_login_status(status: u16) -> LoginStatus {
    match status {
        200..=299 => LoginStatus::Success,
        401 => LoginStatus::Unauthorized,
        429 => LoginStatus::RateLimited,
        503 => LoginStatus::NotReady,
        other => LoginStatus::Other(other),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionCookie {
    pub name: String,
    pub value: String,
}

/// Extract the session cookie from a login response, accepting both the
/// workspace host cookie and the legacy adapter cookie.
pub fn session_cookie_from_headers(headers: &[String]) -> Option<SessionCookie> {
    SESSION_COOKIE_NAMES.iter().find_map(|name| {
        headers
            .iter()
            .find_map(|header| cookie_value(header, name))
            .map(|value| SessionCookie {
                name: (*name).to_owned(),
                value,
            })
    })
}

pub fn cookie_value(set_cookie: &str, name: &str) -> Option<String> {
    let (cookie_name, value) = set_cookie.split(';').next()?.split_once('=')?;
    if cookie_name.trim() != name {
        return None;
    }
    let value = value.trim();
    if value.is_empty()
        || value
            .bytes()
            .any(|byte| !(0x21..=0x7e).contains(&byte) || byte == b'"' || byte == b',')
    {
        return None;
    }
    Some(value.to_owned())
}

/// Build a single-shot same-origin login script used only when
/// `WebviewWindow::set_cookie` fails on a given WebKitGTK build.
///
/// The script guards against running on any other origin, sends the token in
/// the JSON POST body (never in a URL or web storage), and reloads once on
/// HTTP 2xx so the WebView adopts the `HttpOnly` cookie directly from `/api/login`.
pub fn build_fallback_login_script(expected_origin: &str, token: &str) -> Result<String> {
    let parsed = url::Url::parse(expected_origin)?;
    if parsed.scheme() != "http"
        || parsed.host_str() != Some("127.0.0.1")
        || parsed.port().is_none()
    {
        return Err(crate::Error::message(
            "fallback login origin must be http://127.0.0.1:<port>",
        ));
    }
    if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(crate::Error::message(
            "fallback login token must be non-empty printable ASCII",
        ));
    }
    let canonical_origin = parsed.origin().ascii_serialization();
    let origin_literal = serde_json::to_string(&canonical_origin)?.replace("</", "<\\/");
    let token_literal = serde_json::to_string(token)?.replace("</", "<\\/");
    Ok(format!(
        "(function(){{if(window.location.origin!=={origin_literal})return;fetch(\"/api/login\",{{method:\"POST\",credentials:\"same-origin\",headers:{{\"Content-Type\":\"application/json\"}},body:JSON.stringify({{token:{token_literal}}})}}).then(function(res){{if(res.ok){{try{{window.sessionStorage.setItem(\"progressive-agent.ui-boot-hint\",\"1\");}}catch(_){{}}window.location.reload();}}}}).catch(function(){{}});}})();"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_requires_ready_boolean() {
        assert_eq!(
            parse_health(br#"{"ready":true,"version":"0.1.0"}"#).unwrap(),
            Health {
                ready: true,
                version: Some("0.1.0".into())
            }
        );
        assert!(!parse_health(br#"{"ready":false}"#).unwrap().ready);
        assert!(parse_health(br#"{"ready":"yes"}"#).is_err());
        assert!(parse_health(br#"{"version":"0.1.0"}"#).is_err());
    }

    #[test]
    fn login_wire_values_are_exact() {
        assert_eq!(login_origin(45123), "http://127.0.0.1:45123");
        assert_eq!(login_body("abc"), r#"{"token":"abc"}"#.to_owned());
    }

    #[test]
    fn login_status_classification_is_stable() {
        assert_eq!(classify_login_status(200), LoginStatus::Success);
        assert_eq!(classify_login_status(401), LoginStatus::Unauthorized);
        assert_eq!(classify_login_status(429), LoginStatus::RateLimited);
        assert_eq!(classify_login_status(503), LoginStatus::NotReady);
        assert_eq!(classify_login_status(500), LoginStatus::Other(500));
        assert!(LoginStatus::Unauthorized.is_terminal());
        assert!(LoginStatus::Other(500).is_terminal());
        assert!(!LoginStatus::RateLimited.is_terminal());
        assert!(!LoginStatus::NotReady.is_terminal());
    }

    #[test]
    fn session_cookie_is_extracted_from_set_cookie() {
        let headers = vec![
            "other=1; Path=/".to_owned(),
            "pa_session=abc123; HttpOnly; SameSite=Strict; Path=/".to_owned(),
        ];
        assert_eq!(
            session_cookie_from_headers(&headers),
            Some(SessionCookie {
                name: "pa_session".into(),
                value: "abc123".into()
            })
        );
        assert_eq!(
            cookie_value("pa_session=abc123; Path=/", "pa_session").as_deref(),
            Some("abc123")
        );
    }

    #[test]
    fn workspace_host_cookie_is_preferred_when_both_are_present() {
        let headers = vec![
            "pa_session=legacy; Path=/".to_owned(),
            "pa_workbench_session=workspace; Path=/".to_owned(),
        ];
        assert_eq!(
            session_cookie_from_headers(&headers),
            Some(SessionCookie {
                name: "pa_workbench_session".into(),
                value: "workspace".into()
            })
        );
    }

    #[test]
    fn unknown_cookie_names_are_not_accepted_as_a_session() {
        let headers = vec!["some_other_cookie=abc; Path=/".to_owned()];
        assert_eq!(session_cookie_from_headers(&headers), None);
    }

    #[test]
    fn malformed_or_other_cookies_are_ignored() {
        assert_eq!(cookie_value("pa_session", "pa_session"), None);
        assert_eq!(cookie_value("pa_session=; Path=/", "pa_session"), None);
        assert_eq!(cookie_value("pa_session=a b; Path=/", "pa_session"), None);
        assert_eq!(cookie_value("other=abc; Path=/", "pa_session"), None);
    }

    #[test]
    fn fallback_login_script_guards_origin_and_escapes_token() {
        let script =
            build_fallback_login_script("http://127.0.0.1:45123/", "tok\"en</script>123").unwrap();
        assert!(script.contains(r#"window.location.origin!=="http://127.0.0.1:45123""#));
        assert!(script.contains(r#"fetch("/api/login""#));
        assert!(script.contains(r#"credentials:"same-origin""#));
        assert!(!script.contains("</script>"));
        assert!(build_fallback_login_script("https://example.com", "abc").is_err());
        assert!(build_fallback_login_script("http://127.0.0.1:45123", "").is_err());
    }

    #[test]
    fn desktop_boot_cloak_script_guards_loopback_origin_and_seeds_once() {
        assert!(DESKTOP_BOOT_CLOAK_SCRIPT.contains(r#"window.location.protocol!=="http:""#));
        assert!(DESKTOP_BOOT_CLOAK_SCRIPT.contains(r#"window.location.hostname!=="127.0.0.1""#));
        assert!(DESKTOP_BOOT_CLOAK_SCRIPT.contains("progressive-agent.desktop-boot-seeded"));
        assert!(DESKTOP_BOOT_CLOAK_SCRIPT.contains("progressive-agent.ui-boot-hint"));
        assert!(!DESKTOP_BOOT_CLOAK_SCRIPT.contains("</script>"));
    }
}
