use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidSettingsToken;

impl fmt::Display for InvalidSettingsToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid settings token")
    }
}

impl std::error::Error for InvalidSettingsToken {}

/// Mint once per live chat incarnation; never restore from a trajectory or reuse on reload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SettingsIncarnation(Uuid);

impl SettingsIncarnation {
    pub fn fresh() -> Self {
        Self(Uuid::new_v4())
    }

    pub fn from_uuid(id: Uuid) -> Result<Self, InvalidSettingsToken> {
        if id.is_nil() {
            return Err(InvalidSettingsToken);
        }
        Ok(Self(id))
    }
}

impl fmt::Display for SettingsIncarnation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.simple())
    }
}

/// Compare the whole opaque token, not just its sequence or the settings values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SettingsRevision {
    incarnation: SettingsIncarnation,
    sequence: u64,
}

impl SettingsRevision {
    pub fn initial(incarnation: SettingsIncarnation) -> Self {
        Self {
            incarnation,
            sequence: 0,
        }
    }

    pub fn incarnation(self) -> SettingsIncarnation {
        self.incarnation
    }

    pub fn checked_next(self) -> Option<Self> {
        Some(Self {
            sequence: self.sequence.checked_add(1)?,
            ..self
        })
    }
}

impl From<SettingsRevision> for String {
    fn from(revision: SettingsRevision) -> Self {
        format!(
            "{}.{:016x}",
            revision.incarnation.0.simple(),
            revision.sequence
        )
    }
}

impl TryFrom<String> for SettingsRevision {
    type Error = InvalidSettingsToken;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl FromStr for SettingsRevision {
    type Err = InvalidSettingsToken;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        fn lowercase_hex(value: &str) -> bool {
            value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }

        if value.len() != 49 {
            return Err(InvalidSettingsToken);
        }
        let (incarnation, sequence) = value.split_once('.').ok_or(InvalidSettingsToken)?;
        if incarnation.len() != 32 || !lowercase_hex(incarnation) || !lowercase_hex(sequence) {
            return Err(InvalidSettingsToken);
        }
        let incarnation = SettingsIncarnation::from_uuid(
            Uuid::try_parse(incarnation).map_err(|_| InvalidSettingsToken)?,
        )?;
        let sequence = u64::from_str_radix(sequence, 16).map_err(|_| InvalidSettingsToken)?;
        Ok(Self {
            incarnation,
            sequence,
        })
    }
}

/// A client-generated identifier. Its base and normalized patch are bound by the engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "Uuid", into = "Uuid")]
pub struct SettingsMutationId(Uuid);

impl TryFrom<Uuid> for SettingsMutationId {
    type Error = InvalidSettingsToken;

    fn try_from(id: Uuid) -> Result<Self, Self::Error> {
        if id.is_nil() {
            return Err(InvalidSettingsToken);
        }
        Ok(Self(id))
    }
}

impl From<SettingsMutationId> for Uuid {
    fn from(id: SettingsMutationId) -> Self {
        id.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const SCOPE: &str = "123456789abc4def8abc123456789abc";

    #[test]
    fn revision_roundtrips_as_one_opaque_string_even_above_js_integer_range() {
        let raw = format!("{SCOPE}.ffffffffffffffff");
        let revision: SettingsRevision = raw.parse().unwrap();
        assert_eq!(
            serde_json::from_value::<SettingsRevision>(json!(raw)).unwrap(),
            revision
        );
        assert_eq!(serde_json::to_value(revision).unwrap(), json!(raw));
        assert!(revision.checked_next().is_none());
        let initial = SettingsRevision::initial(revision.incarnation());
        let next = initial.checked_next().unwrap();
        assert_eq!(next.incarnation(), initial.incarnation());
        assert_ne!(next, initial);
        assert_eq!(String::from(next), format!("{SCOPE}.0000000000000001"));
    }

    #[test]
    fn malformed_or_unscoped_revisions_do_not_deserialize() {
        for raw in [
            json!(1),
            Value::Null,
            json!({"sequence": 1}),
            json!(""),
            json!(format!("{SCOPE}.1")),
            json!(format!("{SCOPE}.10000000000000000")),
            json!(format!("{SCOPE}.+000000000000001")),
            json!(format!("{SCOPE}.fffffffffffffffG")),
            json!(format!("{}.0000000000000000", SCOPE.to_uppercase())),
            json!("00000000000000000000000000000000.0000000000000000"),
            json!("é".repeat(25)),
        ] {
            assert!(
                serde_json::from_value::<SettingsRevision>(raw.clone()).is_err(),
                "{raw}"
            );
        }
    }

    #[test]
    fn mutation_id_has_fixed_size_and_cannot_be_nil() {
        let raw = json!("12345678-9abc-4def-8abc-123456789abc");
        let id = serde_json::from_value::<SettingsMutationId>(raw.clone()).unwrap();
        assert_eq!(serde_json::to_value(id).unwrap(), raw);
        for invalid in [
            json!(""),
            json!("0".repeat(200)),
            Value::Null,
            json!(42),
            json!("00000000-0000-0000-0000-000000000000"),
        ] {
            assert!(serde_json::from_value::<SettingsMutationId>(invalid).is_err());
        }
    }
}
