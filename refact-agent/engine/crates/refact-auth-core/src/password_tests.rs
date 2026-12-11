use argon2::{Algorithm, Argon2, Params, PasswordHash, PasswordHasher, Version};

use crate::password::parse_verifier;
use crate::{hash_password, verify_password, PasswordError};

const PASSWORD: &str = "Tr0ub4dor & Caf\u{e9}";

fn hashed(password: &str) -> String {
    hash_password(password).unwrap_or_else(|error| panic!("{password:?} was refused: {error:?}"))
}

fn cheap_verifier(algorithm: Algorithm, version: Version) -> String {
    let params = Params::new(
        Params::MIN_M_COST,
        Params::MIN_T_COST,
        Params::MIN_P_COST,
        None,
    )
    .expect("minimum argon2 parameters are valid");
    Argon2::new(algorithm, version, params)
        .hash_password_with_salt(PASSWORD.as_bytes(), b"sixteen byte slt")
        .expect("fixture verifier is computable")
        .to_string()
}

#[test]
fn creation_requires_at_least_eight_characters() {
    for short in ["", "a", "1234567", "seven c", " 12345 "] {
        assert_eq!(
            hash_password(short),
            Err(PasswordError::TooShort),
            "{short:?}"
        );
    }
    let padded = " 123456 ";
    let encoded = hashed(padded);
    assert_eq!(verify_password(padded, &encoded), Ok(true));
    assert_eq!(verify_password("123456", &encoded), Ok(false));
}

#[test]
fn length_counts_characters_not_bytes() {
    let seven_cyrillic = "\u{43f}\u{430}\u{440}\u{43e}\u{43b}\u{44c}1";
    let seven_emoji = "\u{1f511}".repeat(7);
    assert_eq!(seven_cyrillic.chars().count(), 7);
    assert_eq!(seven_cyrillic.len(), 13);
    assert_eq!(seven_emoji.len(), 28);
    assert_eq!(hash_password(seven_cyrillic), Err(PasswordError::TooShort));
    assert_eq!(hash_password(&seven_emoji), Err(PasswordError::TooShort));
    let eight_emoji = "\u{1f511}".repeat(8);
    let encoded = hashed(&eight_emoji);
    assert_eq!(verify_password(&eight_emoji, &encoded), Ok(true));
    assert_eq!(verify_password(&seven_emoji, &encoded), Ok(false));
}

#[test]
fn only_the_exact_password_verifies() {
    let encoded = hashed(PASSWORD);
    assert_eq!(verify_password(PASSWORD, &encoded), Ok(true));
    let wrong = [
        "",
        "Tr0ub4dor & Caf",
        "Tr0ub4dor & Caf\u{e9} ",
        " Tr0ub4dor & Caf\u{e9}",
        "tr0ub4dor & caf\u{e9}",
        "TR0UB4DOR & CAF\u{c9}",
        "Tr0ub4dor & Cafe\u{301}",
        "Tr0ub4dor & Cafe",
        "Tr0ub4dor & Caf\u{e9}!",
    ];
    for candidate in wrong {
        assert_eq!(
            verify_password(candidate, &encoded),
            Ok(false),
            "{candidate:?}"
        );
    }
}

#[test]
fn each_hash_gets_a_fresh_random_salt() {
    let encoded = [hashed(PASSWORD), hashed(PASSWORD), hashed(PASSWORD)];
    let parsed: Vec<PasswordHash> = encoded
        .iter()
        .map(|value| PasswordHash::new(value).expect("verifier parses"))
        .collect();
    for (index, hash) in parsed.iter().enumerate() {
        assert_eq!(hash.salt.expect("salt is present").len(), 16);
        for other in &parsed[index + 1..] {
            assert_ne!(hash.salt, other.salt);
            assert_ne!(hash.hash, other.hash);
        }
    }
    for value in &encoded {
        assert_eq!(verify_password(PASSWORD, value), Ok(true));
    }
}

#[test]
fn verifiers_are_argon2id_phc_strings_with_library_defaults() {
    let encoded = hashed(PASSWORD);
    let prefix = format!(
        "$argon2id$v=19$m={},t={},p={}$",
        Params::DEFAULT_M_COST,
        Params::DEFAULT_T_COST,
        Params::DEFAULT_P_COST
    );
    assert!(encoded.starts_with(&prefix), "{encoded}");
    assert!(!encoded.contains(PASSWORD));
    let hash = PasswordHash::new(&encoded).expect("verifier parses");
    assert_eq!(hash.algorithm, argon2::ARGON2ID_IDENT);
    assert_eq!(hash.version, Some(19));
    assert_eq!(
        hash.hash.expect("output is present").len(),
        Params::DEFAULT_OUTPUT_LEN
    );
    assert_eq!(hash.to_string(), encoded);
    assert_eq!(
        parse_verifier(&encoded).map(|parsed| parsed.to_string()),
        Ok(encoded)
    );
}

#[test]
fn verifiers_keep_their_own_argon2id_cost_parameters() {
    let encoded = cheap_verifier(Algorithm::Argon2id, Version::V0x13);
    assert!(
        encoded.starts_with("$argon2id$v=19$m=8,t=1,p=1$"),
        "{encoded}"
    );
    assert_eq!(
        parse_verifier(&encoded).map(|parsed| parsed.to_string()),
        Ok(encoded.clone())
    );
    assert_eq!(verify_password(PASSWORD, &encoded), Ok(true));
    assert_eq!(verify_password("Tr0ub4dor & Cafe", &encoded), Ok(false));
}

#[test]
fn malformed_verifiers_are_errors_rather_than_mismatches() {
    let valid = cheap_verifier(Algorithm::Argon2id, Version::V0x13);
    let (without_output, output) = valid.rsplit_once('$').expect("output field");
    let (without_salt, _) = without_output.rsplit_once('$').expect("salt field");
    let malformed = [
        String::new(),
        PASSWORD.to_owned(),
        valid[1..].to_owned(),
        format!(" {valid}"),
        format!("{valid}\n"),
        format!("{valid}$"),
        without_output.to_owned(),
        without_salt.to_owned(),
        format!("{without_output}$!{output}"),
        format!("{without_salt}$c2FsdA${output}"),
        valid.replace("m=8,", "m=7,"),
        valid.replace("t=1,", "t=0,"),
        valid.replace("p=1$", "p=1,x=1$"),
        valid.replace("p=1$", "p=0$"),
        valid.replace("p=1$", "p=2$"),
        valid.replace("t=1,", "t=one,"),
    ];
    for encoded in &malformed {
        assert_eq!(
            verify_password(PASSWORD, encoded),
            Err(PasswordError::MalformedVerifier),
            "{encoded:?}"
        );
        assert_eq!(
            parse_verifier(encoded).err(),
            Some(PasswordError::MalformedVerifier),
            "{encoded:?}"
        );
    }
}

#[test]
fn verifiers_for_other_algorithms_or_versions_are_unsupported() {
    let valid = cheap_verifier(Algorithm::Argon2id, Version::V0x13);
    let unsupported = [
        cheap_verifier(Algorithm::Argon2i, Version::V0x13),
        cheap_verifier(Algorithm::Argon2d, Version::V0x13),
        cheap_verifier(Algorithm::Argon2id, Version::V0x10),
        valid.replace("$v=19$", "$"),
        valid.replace("$v=19$", "$v=20$"),
        "$scrypt$ln=16,r=8,p=1$aM15713r3Xsvxbi31lqr1Q$nFNh2CVHVjNldFVKDHDlm4CbdRSCdEBsjjJxD+iCs5E"
            .to_owned(),
        "$pbkdf2-sha256$i=600000$c2FsdHNhbHRzYWx0c2FsdA$Qe1A9ZY5jKYlMeoOdVCGaWOAnwbdRlYpx3cNgM9Fhd0"
            .to_owned(),
    ];
    for encoded in &unsupported {
        assert_eq!(
            verify_password(PASSWORD, encoded),
            Err(PasswordError::UnsupportedAlgorithm),
            "{encoded:?}"
        );
        assert_eq!(
            parse_verifier(encoded).err(),
            Some(PasswordError::UnsupportedAlgorithm),
            "{encoded:?}"
        );
    }
}

#[test]
fn errors_describe_the_failure() {
    assert_eq!(
        PasswordError::TooShort.to_string(),
        "password must be at least 8 characters long"
    );
    assert_eq!(
        PasswordError::HashingFailed.to_string(),
        "password hashing failed"
    );
    assert_eq!(
        PasswordError::MalformedVerifier.to_string(),
        "stored password verifier is malformed"
    );
    assert_eq!(
        PasswordError::UnsupportedAlgorithm.to_string(),
        "stored password verifier uses an unsupported algorithm"
    );
}
