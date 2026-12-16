//! Secret string newtype that never leaks through `Debug`/`Display`/logs.

use serde::{Deserialize, Serialize};
use std::fmt;

/// A credential value (API key, OAuth token, password hash, JWT secret...).
///
/// `Debug` and `Display` print a redacted form; call [`Secret::expose`] to get
/// the raw value at the exact point it must be sent upstream.
#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Raw secret value. Only call where the value is actually transmitted.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Masked preview used in logs (mirrors `log.maskKey`: first 4 + last 4).
    pub fn masked(&self) -> String {
        mask_key(&self.0)
    }
}

/// Mask a key for logs: `sk-a…wxyz`. Short values are fully hidden.
pub fn mask_key(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() <= 8 {
        return "****".to_string();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}...{tail}")
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Secret({})",
            if self.0.is_empty() {
                "<empty>"
            } else {
                "<redacted>"
            }
        )
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl From<String> for Secret {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for Secret {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_is_redacted() {
        let s = Secret::new("sk-ant-oat-very-secret");
        assert_eq!(format!("{s:?}"), "Secret(<redacted>)");
        assert_eq!(format!("{s}"), "<redacted>");
        assert_eq!(s.expose(), "sk-ant-oat-very-secret");
    }

    #[test]
    fn mask() {
        assert_eq!(mask_key("abc"), "****");
        assert_eq!(mask_key("sk-1234567890"), "sk-1...7890");
    }
}
