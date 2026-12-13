//! Health and login wire helpers shared by the shell and its tests.

use serde::Deserialize;

use crate::Result;

/// The workspace service uses a host-scoped cookie; the legacy single
/// workspace adapter uses `pa_session`. The shell reads whichever name the
/// running Core actually returned instead of assuming one mode.
pub const SESSION_COOKIE_NAMES: [&str; 2] = ["pa_workbench_session", "pa_session"];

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
}
