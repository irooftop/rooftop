//! Errors that callers tell apart by type instead of by their text.

/// Something the request names doesn't exist (any more): "chat not found".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotFound(pub &'static str);

impl std::fmt::Display for NotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} not found", self.0)
    }
}

impl std::error::Error for NotFound {}
