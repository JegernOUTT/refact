use std::collections::BTreeSet;

use crate::{Username, UsernameError};

const ASCII_LETTERS_AND_DIGITS: &str =
    "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

fn accepted(value: &str) -> Username {
    Username::parse(value).unwrap_or_else(|error| panic!("{value:?} was refused: {error:?}"))
}

fn assert_accepted(values: &[&str]) {
    for value in values {
        assert_eq!(accepted(value).as_str(), *value);
    }
}

fn assert_refused(values: &[&str], expected: UsernameError) {
    for value in values {
        assert_eq!(Username::parse(value).err(), Some(expected), "{value:?}");
    }
}

#[test]
fn length_must_be_two_to_thirty_two_characters() {
    let thirty_two = "abcdefghij0123456789.-_ABCDEFGHI";
    let thirty_three = format!("{thirty_two}J");
    let very_long = "a".repeat(1000);
    assert_eq!(thirty_two.len(), 32);
    assert_eq!(thirty_three.len(), 33);
    assert_accepted(&["ab", "7z", thirty_two]);
    assert_refused(
        &["", "a", "7", &thirty_three, &very_long],
        UsernameError::InvalidLength,
    );
    let seventeen_cyrillic_letters = "\u{436}".repeat(17);
    assert_eq!(seventeen_cyrillic_letters.len(), 34);
    assert_refused(
        &[&seventeen_cyrillic_letters],
        UsernameError::InvalidFirstCharacter,
    );
}

#[test]
fn first_character_must_be_an_ascii_letter_or_digit() {
    for byte in 0u8..=127 {
        let first = char::from(byte);
        let value = format!("{first}ab");
        if ASCII_LETTERS_AND_DIGITS.contains(first) {
            assert_eq!(accepted(&value).as_str(), value);
        } else {
            assert_refused(&[&value], UsernameError::InvalidFirstCharacter);
        }
    }
}

#[test]
fn later_characters_may_add_only_dot_dash_and_underscore() {
    for byte in 0u8..=127 {
        let middle = char::from(byte);
        let value = format!("a{middle}b");
        if ASCII_LETTERS_AND_DIGITS.contains(middle) || ".-_".contains(middle) {
            assert_eq!(accepted(&value).as_str(), value);
        } else {
            assert_refused(&[&value], UsernameError::InvalidCharacter);
        }
    }
    assert_accepted(&[
        "maria.k",
        "dmitry-ivanov",
        "olga_s",
        "a.-_b",
        "x__..--y",
        "ab.",
        "ab-",
        "ab_",
    ]);
}

#[test]
fn surrounding_whitespace_is_refused_rather_than_trimmed() {
    assert_refused(
        &[" maria", "\tmaria", "\nmaria", "\u{0}maria"],
        UsernameError::InvalidFirstCharacter,
    );
    assert_refused(
        &[
            "maria ",
            "maria\t",
            "maria\n",
            "maria\r\n",
            "maria\u{0}",
            "maria\u{7f}",
        ],
        UsernameError::InvalidCharacter,
    );
}

#[test]
fn non_ascii_characters_are_refused() {
    assert_refused(
        &[
            "\u{f1}andu",
            "\u{e9}lan",
            "\u{430}gent",
            "\u{17f}ystem",
            "\u{212a}elvin",
            "\u{ff4d}\u{ff41}\u{ff52}\u{ff49}\u{ff41}",
            "\u{661}\u{662}",
            "\u{1f600}ab",
            "\u{feff}ab",
            "\u{a0}ab",
        ],
        UsernameError::InvalidFirstCharacter,
    );
    assert_refused(
        &[
            "mar\u{ed}a",
            "agen\u{442}",
            "fern-\u{ff12}\u{ff17}",
            "a\u{b2}",
            "ab\u{301}",
            "a\u{200b}b",
            "a\u{a0}b",
            "a\u{85}b",
            "a\u{2028}b",
            "a\u{202e}b",
            "ab\u{1f600}",
        ],
        UsernameError::InvalidCharacter,
    );
}

#[test]
fn reserved_names_are_refused_in_any_case() {
    assert_refused(
        &[
            "owner", "Owner", "OWNER", "oWnEr", "parent", "Parent", "PARENT", "pArEnT", "peer",
            "Peer", "PEER", "pEeR", "agent", "Agent", "AGENT", "aGeNt", "system", "System",
            "SYSTEM", "sYsTeM", "refact", "Refact", "REFACT", "rEfAcT",
        ],
        UsernameError::Reserved,
    );
}

#[test]
fn names_near_reserved_words_are_accepted() {
    assert_accepted(&[
        "owners",
        "owner1",
        "owner_",
        "co-owner",
        "parents",
        "grandparent",
        "peer2",
        "peers",
        "agent.k",
        "agents",
        "my_agent",
        "system32",
        "sys",
        "refactor",
        "refact.ai",
        "refact-ai",
        "ow",
    ]);
}

#[test]
fn chat_alias_lookalikes_are_refused_in_any_case() {
    assert_refused(
        &[
            "fern-27",
            "Fern-27",
            "FERN-27",
            "fErN-27",
            "otter-41",
            "a-00",
            "Z-99",
            "juniper-12345678",
            "maria-2024",
            "agent-007",
            "System-01",
        ],
        UsernameError::LooksLikeChatAlias,
    );
}

#[test]
fn names_near_the_chat_alias_shape_are_accepted() {
    assert_accepted(&[
        "fern-2",
        "fern-123456789",
        "fern27",
        "fern_27",
        "fern.27",
        "fern-27a",
        "fern-27.k",
        "k.fern-27",
        "fern2-27",
        "27-fern",
        "12-34",
        "fern--27",
        "fern-2-7",
        "fern-x7",
    ]);
}

#[test]
fn display_keeps_the_original_spelling_and_key_is_ascii_lowercase() {
    let name = accepted("Maria.K_99-Dev");
    assert_eq!(name.as_str(), "Maria.K_99-Dev");
    assert_eq!(name.key(), "maria.k_99-dev");
}

#[test]
fn equivalent_spellings_share_a_key_and_keep_their_display() {
    for spelling in ["Maria.K", "maria.k", "MARIA.K", "mArIa.k"] {
        let name = accepted(spelling);
        assert_eq!(name.as_str(), spelling);
        assert_eq!(name.key(), "maria.k");
    }
}

#[test]
fn keys_differ_whenever_names_differ_beyond_ascii_case() {
    let spellings = [
        "maria.k", "maria_k", "maria-k", "mariak", "maria.k2", "maria.kk",
    ];
    let keys: BTreeSet<String> = spellings
        .iter()
        .map(|spelling| accepted(spelling).key().to_owned())
        .collect();
    assert_eq!(keys.len(), spellings.len());
}

#[test]
fn errors_describe_the_refused_rule() {
    let messages = [
        (
            UsernameError::InvalidLength,
            "username must be 2 to 32 characters long",
        ),
        (
            UsernameError::InvalidFirstCharacter,
            "username must start with an ASCII letter or digit",
        ),
        (
            UsernameError::InvalidCharacter,
            "username may only contain ASCII letters, digits, dots, dashes and underscores",
        ),
        (UsernameError::Reserved, "username is reserved"),
        (
            UsernameError::LooksLikeChatAlias,
            "username looks like a chat's small name",
        ),
    ];
    for (error, message) in messages {
        assert_eq!(error.to_string(), message);
    }
}
