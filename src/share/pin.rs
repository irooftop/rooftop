//! PINs of share links: only their Argon2id hash is stored.

use crate::util::ct_eq;
use anyhow::{Result, anyhow, bail};

/// Validates a PIN / passphrase chosen by the owner.
pub fn validate(pin: &str) -> Result<()> {
    let n = pin.chars().count();
    if !(4..=64).contains(&n) {
        bail!("the PIN must be 4–64 characters");
    }
    Ok(())
}

pub fn hash(pin: &str) -> Result<String> {
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).map_err(|e| anyhow!("no random source: {e}"))?;
    let mut out = [0u8; 32];
    argon2::Argon2::default().hash_password_into(pin.as_bytes(), &salt, &mut out).map_err(|e| anyhow!("hashing PIN: {e}"))?;
    Ok(format!("argon2id${}${}", hex::encode(salt), hex::encode(out)))
}

pub fn verify(stored: &str, pin: &str) -> bool {
    let mut parts = stored.split('$');
    let (Some("argon2id"), Some(salt), Some(hash), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let (Ok(salt), Ok(hash)) = (hex::decode(salt), hex::decode(hash)) else { return false };
    let mut out = vec![0u8; hash.len()];
    argon2::Argon2::default().hash_password_into(pin.as_bytes(), &salt, &mut out).is_ok() && ct_eq(&out, &hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_roundtrip() {
        let h = hash("4821").unwrap();
        assert!(verify(&h, "4821"));
        assert!(!verify(&h, "4822"));
        assert!(!verify("garbage", "4821"));
        assert_ne!(hash("4821").unwrap(), h, "salted");
    }
}
