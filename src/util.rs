//! Small helpers shared by every module: random ids, the clock, text, and files that are
//! replaced atomically.

use anyhow::{Context, Result};
use serde::Serialize;
use std::io::Write;
use std::path::Path;

/// Random string of `len` characters of `alphabet` (ASCII, at most 256), from the OS random source.
fn random_string(alphabet: &[u8], len: usize) -> String {
    // Bytes past the largest multiple of the alphabet are rejected, which keeps the choice uniform.
    let limit = 256 - 256 % alphabet.len();
    let mut out = String::with_capacity(len);
    let mut buf = [0u8; 64];
    while out.len() < len {
        getrandom::fill(&mut buf).expect("OS random source");
        let picked = buf.iter().map(|b| usize::from(*b)).filter(|b| *b < limit);
        out.extend(picked.take(len - out.len()).map(|b| alphabet[b % alphabet.len()] as char));
    }
    out
}

/// Random id of lowercase letters and digits that are hard to confuse (5 bits per character).
/// Safe in URLs and file names.
pub fn random_id(len: usize) -> String {
    random_string(b"abcdefghijkmnpqrstuvwxyz23456789", len)
}

/// Random secret of letters and digits (≈ 5.95 bits per character).
pub fn random_secret(len: usize) -> String {
    random_string(b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789", len)
}

/// Id of a stored record (a chat, an export, an import job).
pub fn record_id() -> String {
    random_id(12)
}

/// Compares secrets in constant time.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Local time as stored everywhere: `YYYY-MM-DDTHH:MM:SS`.
pub fn now_string() -> String {
    chrono::Local::now().naive_local().format("%Y-%m-%dT%H:%M:%S").to_string()
}

/// At most `max` characters of `s`, with an ellipsis when it was cut.
pub fn truncate(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &s[..end]),
        None => s.to_string(),
    }
}

/// `s` on one line: line breaks and runs of spaces become single spaces.
pub fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Installs the process-wide rustls crypto provider (ring) once.
pub fn ensure_crypto_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // An error only means that the embedding program installed one already.
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// How [`write_json`] formats a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonStyle {
    Compact,
    Pretty,
}

/// Serializes straight into a temporary file and renames it over `path`, so a crash never
/// leaves a half-written file and big values are never buffered in memory.
pub fn write_json(path: &Path, value: &impl Serialize, style: JsonStyle) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let tmp = path.with_extension(format!("tmp-{}", random_id(16)));
    let write = || -> Result<()> {
        let mut w = std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(&tmp)?);
        match style {
            JsonStyle::Compact => serde_json::to_writer(&mut w, value)?,
            JsonStyle::Pretty => serde_json::to_writer_pretty(&mut w, value)?,
        }
        w.flush()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    };
    write().with_context(|| format!("writing {}", path.display())).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Reads a JSON file, `None` when it doesn't exist.
pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).with_context(|| format!("parsing {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_strings_have_the_length_and_alphabet() {
        for len in [0, 1, 26, 200] {
            assert_eq!(random_id(len).len(), len);
            assert_eq!(random_secret(len).len(), len);
        }
        assert!(random_id(500).bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()));
        assert!(random_secret(500).bytes().all(|b| b.is_ascii_alphanumeric()));
        assert_ne!(random_id(26), random_id(26));
        assert_ne!(random_secret(16), random_secret(16));
    }

    #[test]
    fn truncates_at_characters() {
        assert_eq!(truncate("héllo", 5), "héllo");
        assert_eq!(truncate("héllo", 2), "hé…");
        assert_eq!(one_line(" a\n\n b  c "), "a b c");
    }

    #[test]
    fn json_files_are_replaced_and_missing_ones_are_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/value.json");
        assert_eq!(read_json::<Vec<u32>>(&path).unwrap(), None);
        write_json(&path, &vec![1, 2], JsonStyle::Pretty).unwrap();
        write_json(&path, &vec![3], JsonStyle::Compact).unwrap();
        assert_eq!(read_json::<Vec<u32>>(&path).unwrap(), Some(vec![3]));
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1, "no temporary file is left");
        std::fs::write(&path, "{").unwrap();
        assert!(read_json::<Vec<u32>>(&path).is_err());
    }
}
