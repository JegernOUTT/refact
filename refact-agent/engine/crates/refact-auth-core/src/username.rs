use std::fmt;
use std::ops::RangeInclusive;

const LENGTH: RangeInclusive<usize> = 2..=32;
const ALIAS_DIGITS: RangeInclusive<usize> = 2..=8;
const RESERVED: [&str; 6] = ["owner", "parent", "peer", "agent", "system", "refact"];

#[derive(Clone, Debug)]
pub struct Username {
    display: String,
    key: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsernameError {
    InvalidLength,
    InvalidFirstCharacter,
    InvalidCharacter,
    Reserved,
    LooksLikeChatAlias,
}

impl Username {
    pub fn parse(value: &str) -> Result<Username, UsernameError> {
        if !LENGTH.contains(&value.chars().count()) {
            return Err(UsernameError::InvalidLength);
        }
        let mut chars = value.chars();
        if !chars.next().is_some_and(|c| c.is_ascii_alphanumeric()) {
            return Err(UsernameError::InvalidFirstCharacter);
        }
        if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')) {
            return Err(UsernameError::InvalidCharacter);
        }
        let key = value.to_ascii_lowercase();
        if RESERVED.contains(&key.as_str()) {
            return Err(UsernameError::Reserved);
        }
        if looks_like_chat_alias(&key) {
            return Err(UsernameError::LooksLikeChatAlias);
        }
        Ok(Username {
            display: value.to_owned(),
            key,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.display
    }

    pub fn key(&self) -> &str {
        &self.key
    }
}

fn looks_like_chat_alias(key: &str) -> bool {
    key.split_once('-').is_some_and(|(word, number)| {
        word.bytes().all(|byte| byte.is_ascii_lowercase())
            && ALIAS_DIGITS.contains(&number.len())
            && number.bytes().all(|byte| byte.is_ascii_digit())
    })
}

impl fmt::Display for UsernameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            UsernameError::InvalidLength => "username must be 2 to 32 characters long",
            UsernameError::InvalidFirstCharacter => {
                "username must start with an ASCII letter or digit"
            }
            UsernameError::InvalidCharacter => {
                "username may only contain ASCII letters, digits, dots, dashes and underscores"
            }
            UsernameError::Reserved => "username is reserved",
            UsernameError::LooksLikeChatAlias => "username looks like a chat's small name",
        })
    }
}

impl std::error::Error for UsernameError {}
