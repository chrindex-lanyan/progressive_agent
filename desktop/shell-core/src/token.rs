//! One-time ingress token generation and redacted storage.

use std::fmt;

use zeroize::Zeroize;

use crate::{Error, Result};

/// Core requires at least 32 printable ASCII characters; 32 random bytes encode
/// to 64 hex characters, i.e. 256 bits of entropy.
pub const TOKEN_BYTES: usize = 32;
const MIN_TOKEN_CHARS: usize = 32;
const MAX_TOKEN_CHARS: usize = 4096;

/// A token that never renders its value through `Debug`, and clears its buffer
/// on drop. The value is exposed only where it is copied into a child process
/// environment or an HTTP login body.
pub struct SecretToken(String);

impl SecretToken {
    pub fn generate() -> Result<Self> {
        let mut bytes = [0_u8; TOKEN_BYTES];
        getrandom::fill(&mut bytes)
            .map_err(|error| Error::message(format!("cannot read OS randomness: {error}")))?;
        let mut token = String::with_capacity(TOKEN_BYTES * 2);
        for byte in bytes {
            use std::fmt::Write as _;
            let _ = write!(token, "{byte:02x}");
        }
        bytes.zeroize();
        Self::from_value(token)
    }

    /// Validate a token read from the environment or supplied by a test.
    pub fn from_value(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        if !(MIN_TOKEN_CHARS..=MAX_TOKEN_CHARS).contains(&value.len())
            || !value.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err(Error::message(
                "ingress token must be 32..=4096 printable ASCII characters",
            ));
        }
        Ok(Self(value))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl Drop for SecretToken {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl fmt::Debug for SecretToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SecretToken(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_tokens_are_32_bytes_of_hex() {
        let token = SecretToken::generate().unwrap();
        assert_eq!(token.expose().len(), TOKEN_BYTES * 2);
        assert!(token.expose().bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert!(!token.expose().bytes().all(|byte| byte == b'0'));
    }

    #[test]
    fn generated_tokens_differ() {
        let first = SecretToken::generate().unwrap();
        let second = SecretToken::generate().unwrap();
        assert_ne!(first.expose(), second.expose());
    }

    #[test]
    fn debug_never_prints_the_value() {
        let token = SecretToken::from_value("a".repeat(32)).unwrap();
        let rendered = format!("{token:?}");
        assert_eq!(rendered, "SecretToken(<redacted>)");
        assert!(!rendered.contains(&"a".repeat(32)));
    }

    #[test]
    fn rejects_short_or_non_graphic_tokens() {
        assert!(SecretToken::from_value("short").is_err());
        assert!(SecretToken::from_value(format!("{} ", "a".repeat(32))).is_err());
        assert!(SecretToken::from_value("é".repeat(32)).is_err());
    }
}
