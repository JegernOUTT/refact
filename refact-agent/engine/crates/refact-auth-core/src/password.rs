use std::fmt;

use argon2::password_hash::Error as HashError;
use argon2::{Argon2, Params, PasswordHash, PasswordHasher, PasswordVerifier, Version, ARGON2ID_IDENT};

const MIN_LENGTH: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasswordError {
    TooShort,
    HashingFailed,
    MalformedVerifier,
    UnsupportedAlgorithm,
}

pub fn hash_password(password: &str) -> Result<String, PasswordError> {
    if password.chars().count() < MIN_LENGTH {
        return Err(PasswordError::TooShort);
    }
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|hash| hash.to_string())
        .map_err(|_| PasswordError::HashingFailed)
}

pub fn verify_password(password: &str, encoded: &str) -> Result<bool, PasswordError> {
    let hash = parse_verifier(encoded)?;
    match Argon2::default().verify_password(password.as_bytes(), &hash) {
        Ok(()) => Ok(true),
        Err(HashError::PasswordInvalid) => Ok(false),
        Err(_) => Err(PasswordError::MalformedVerifier),
    }
}

pub(crate) fn parse_verifier(encoded: &str) -> Result<PasswordHash, PasswordError> {
    let hash = PasswordHash::new(encoded).map_err(|_| PasswordError::MalformedVerifier)?;
    if hash.algorithm != ARGON2ID_IDENT || hash.version != Some(Version::V0x13.into()) {
        return Err(PasswordError::UnsupportedAlgorithm);
    }
    if hash.salt.is_none() || hash.hash.is_none() {
        return Err(PasswordError::MalformedVerifier);
    }
    Params::try_from(&hash).map_err(|_| PasswordError::MalformedVerifier)?;
    Ok(hash)
}

impl fmt::Display for PasswordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            PasswordError::TooShort => "password must be at least 8 characters long",
            PasswordError::HashingFailed => "password hashing failed",
            PasswordError::MalformedVerifier => "stored password verifier is malformed",
            PasswordError::UnsupportedAlgorithm => {
                "stored password verifier uses an unsupported algorithm"
            }
        })
    }
}

impl std::error::Error for PasswordError {}
