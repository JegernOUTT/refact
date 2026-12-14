use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::caller::{AccountId, AccountRole, Caller};

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ResourceId(String);

impl ResourceId {
    pub fn new(value: impl Into<String>) -> Option<ResourceId> {
        let value = value.into();
        let valid =
            !value.is_empty() && !value.chars().any(|c| c.is_whitespace() || c.is_control());
        valid.then_some(ResourceId(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum ResourceKey {
    Chat(ResourceId),
    Task(ResourceId),
}

const CHAT_KIND: &str = "chat";
const TASK_KIND: &str = "task";

impl ResourceKey {
    pub fn id(&self) -> &ResourceId {
        match self {
            ResourceKey::Chat(id) | ResourceKey::Task(id) => id,
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            ResourceKey::Chat(_) => CHAT_KIND,
            ResourceKey::Task(_) => TASK_KIND,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidResourceKey {
    UnknownKind,
    InvalidId,
}

impl fmt::Display for InvalidResourceKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            InvalidResourceKey::UnknownKind => "access key must start with `chat:` or `task:`",
            InvalidResourceKey::InvalidId => {
                "access key id must be non-empty without whitespace or control characters"
            }
        })
    }
}

impl std::error::Error for InvalidResourceKey {}

impl fmt::Display for ResourceKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.kind(), self.id().as_str())
    }
}

impl FromStr for ResourceKey {
    type Err = InvalidResourceKey;

    fn from_str(value: &str) -> Result<ResourceKey, InvalidResourceKey> {
        let (kind, id) = value
            .split_once(':')
            .ok_or(InvalidResourceKey::UnknownKind)?;
        let variant = match kind {
            CHAT_KIND => ResourceKey::Chat,
            TASK_KIND => ResourceKey::Task,
            _ => return Err(InvalidResourceKey::UnknownKind),
        };
        ResourceId::new(id)
            .map(variant)
            .ok_or(InvalidResourceKey::InvalidId)
    }
}

impl Serialize for ResourceKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ResourceKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum Grant {
    // Existing grants and outstanding invites excluded resources without a recorded creator.
    Everything {},
    AllProject {},
    Selected { keys: BTreeSet<ResourceKey> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CreatedBy {
    Account(AccountId),
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resource {
    pub key: ResourceKey,
    pub created_by: CreatedBy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Allow,
    Deny,
}

pub fn resource_access(
    caller: &Caller,
    resource: &Resource,
    caller_grant: Option<&Grant>,
) -> Access {
    let allowed = match caller {
        Caller::Owner => true,
        Caller::Unauthenticated => false,
        Caller::Account(account) => match account.role {
            AccountRole::Admin => true,
            AccountRole::User => user_may_open(&account.id, resource, caller_grant),
        },
    };
    if allowed {
        Access::Allow
    } else {
        Access::Deny
    }
}

fn user_may_open(user: &AccountId, resource: &Resource, grant: Option<&Grant>) -> bool {
    if matches!(&resource.created_by, CreatedBy::Account(creator) if creator == user) {
        return true;
    }
    match grant {
        Some(Grant::AllProject {}) => true,
        Some(Grant::Everything {}) => matches!(resource.created_by, CreatedBy::Account(_)),
        Some(Grant::Selected {
            keys,
        }) => keys.contains(&resource.key),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caller::Account;

    const BOB: &str = "acct-bob";
    const CAROL: &str = "acct-carol";
    const ALICE: &str = "acct-alice";

    fn rid(value: &str) -> ResourceId {
        ResourceId::new(value).unwrap()
    }

    fn chat(value: &str) -> ResourceKey {
        ResourceKey::Chat(rid(value))
    }

    fn task(value: &str) -> ResourceKey {
        ResourceKey::Task(rid(value))
    }

    fn same_kind(key: &ResourceKey, value: &str) -> ResourceKey {
        match key {
            ResourceKey::Chat(_) => chat(value),
            ResourceKey::Task(_) => task(value),
        }
    }

    fn other_kind(key: &ResourceKey) -> ResourceKey {
        match key {
            ResourceKey::Chat(id) => ResourceKey::Task(id.clone()),
            ResourceKey::Task(id) => ResourceKey::Chat(id.clone()),
        }
    }

    fn account_id(value: &str) -> AccountId {
        AccountId::new(value).unwrap()
    }

    fn account(value: &str, role: AccountRole) -> Caller {
        Caller::Account(Account {
            id: account_id(value),
            role,
        })
    }

    fn selected(keys: &[ResourceKey]) -> Grant {
        Grant::Selected {
            keys: keys.iter().cloned().collect(),
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Made {
        ByBob,
        ByCarol,
        ByAlice,
        Legacy,
    }

    const MADE: [Made; 4] = [Made::ByBob, Made::ByCarol, Made::ByAlice, Made::Legacy];

    fn created_by(made: Made) -> CreatedBy {
        match made {
            Made::ByBob => CreatedBy::Account(account_id(BOB)),
            Made::ByCarol => CreatedBy::Account(account_id(CAROL)),
            Made::ByAlice => CreatedBy::Account(account_id(ALICE)),
            Made::Legacy => CreatedBy::Unknown,
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Given {
        Nothing,
        NoKeys,
        ThisKey,
        ThisAmongOthers,
        OtherKeys,
        SameIdOtherKind,
        SimilarIds,
        Everything,
        AllProject,
    }

    const GIVEN: [Given; 9] = [
        Given::Nothing,
        Given::NoKeys,
        Given::ThisKey,
        Given::ThisAmongOthers,
        Given::OtherKeys,
        Given::SameIdOtherKind,
        Given::SimilarIds,
        Given::Everything,
        Given::AllProject,
    ];

    fn grant(given: Given, key: &ResourceKey) -> Option<Grant> {
        match given {
            Given::Nothing => None,
            Given::NoKeys => Some(selected(&[])),
            Given::ThisKey => Some(selected(&[key.clone()])),
            Given::ThisAmongOthers => {
                Some(selected(&[chat("zz-other"), key.clone(), task("aa-other")]))
            }
            Given::OtherKeys => Some(selected(&[chat("other"), task("other")])),
            Given::SameIdOtherKind => Some(selected(&[other_kind(key)])),
            Given::SimilarIds => Some(selected(&[
                same_kind(key, "res-10"),
                same_kind(key, "res-"),
                same_kind(key, "RES-1"),
            ])),
            Given::Everything => Some(Grant::Everything {}),
            Given::AllProject => Some(Grant::AllProject {}),
        }
    }

    fn decide(caller: &Caller, key: &ResourceKey, made: Made, given: Given) -> Access {
        let resource = Resource {
            key: key.clone(),
            created_by: created_by(made),
        };
        resource_access(caller, &resource, grant(given, key).as_ref())
    }

    #[test]
    fn user_access_follows_ownership_and_grant() {
        use Access::{Allow, Deny};
        use Given::*;
        use Made::{ByBob, ByCarol, Legacy};
        let table = [
            (ByBob, Nothing, Allow),
            (ByBob, NoKeys, Allow),
            (ByBob, ThisKey, Allow),
            (ByBob, ThisAmongOthers, Allow),
            (ByBob, OtherKeys, Allow),
            (ByBob, SameIdOtherKind, Allow),
            (ByBob, SimilarIds, Allow),
            (ByBob, Everything, Allow),
            (ByCarol, Nothing, Deny),
            (ByCarol, NoKeys, Deny),
            (ByCarol, ThisKey, Allow),
            (ByCarol, ThisAmongOthers, Allow),
            (ByCarol, OtherKeys, Deny),
            (ByCarol, SameIdOtherKind, Deny),
            (ByCarol, SimilarIds, Deny),
            (ByCarol, Everything, Allow),
            (Legacy, Nothing, Deny),
            (Legacy, NoKeys, Deny),
            (Legacy, ThisKey, Allow),
            (Legacy, ThisAmongOthers, Allow),
            (Legacy, OtherKeys, Deny),
            (Legacy, SameIdOtherKind, Deny),
            (Legacy, SimilarIds, Deny),
            (Legacy, Everything, Deny),
            (ByBob, AllProject, Allow),
            (ByCarol, AllProject, Allow),
            (Legacy, AllProject, Allow),
        ];
        let bob = account(BOB, AccountRole::User);
        for key in [chat("res-1"), task("res-1")] {
            for (made, given, expected) in table {
                assert_eq!(
                    decide(&bob, &key, made, given),
                    expected,
                    "user bob, key {key}, {made:?}, {given:?}"
                );
            }
        }
    }

    #[test]
    fn owner_and_admin_allow_and_unauthenticated_denies_everywhere() {
        let callers = [
            (Caller::Owner, Access::Allow),
            (account(ALICE, AccountRole::Admin), Access::Allow),
            (account(BOB, AccountRole::Admin), Access::Allow),
            (Caller::Unauthenticated, Access::Deny),
        ];
        for (caller, expected) in &callers {
            for key in [chat("res-1"), task("res-1")] {
                for made in MADE {
                    for given in GIVEN {
                        assert_eq!(
                            decide(caller, &key, made, given),
                            *expected,
                            "{caller:?}, key {key}, {made:?}, {given:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn creator_match_is_exact_account_id() {
        let key = chat("res-1");
        for creator in ["acct-bo", "acct-bob2", "ACCT-BOB", "acct-bob ", " acct-bob"] {
            let resource = Resource {
                key: key.clone(),
                created_by: CreatedBy::Account(account_id(creator)),
            };
            assert_eq!(
                resource_access(&account(BOB, AccountRole::User), &resource, None),
                Access::Deny,
                "creator {creator:?}"
            );
        }
    }

    #[test]
    fn parses_and_displays_typed_keys() {
        let cases = [
            ("chat:abc", chat("abc")),
            ("task:abc", task("abc")),
            ("chat:a:b", chat("a:b")),
            ("task:chat:x", task("chat:x")),
            (
                "task:4f0c2c1e-7d1b-4c47-9a2e_1",
                task("4f0c2c1e-7d1b-4c47-9a2e_1"),
            ),
            ("chat:идентификатор", chat("идентификатор")),
        ];
        for (text, key) in cases {
            assert_eq!(text.parse::<ResourceKey>(), Ok(key.clone()), "{text:?}");
            assert_eq!(key.to_string(), text);
        }
        assert_ne!(chat("abc"), task("abc"));
        assert_eq!(task("abc").id(), chat("abc").id());
    }

    #[test]
    fn rejects_invalid_keys() {
        use InvalidResourceKey::{InvalidId, UnknownKind};
        let cases = [
            ("", UnknownKind),
            ("chat", UnknownKind),
            ("abc", UnknownKind),
            (":abc", UnknownKind),
            ("Chat:abc", UnknownKind),
            ("TASK:abc", UnknownKind),
            ("chats:abc", UnknownKind),
            ("agent:abc", UnknownKind),
            (" chat:abc", UnknownKind),
            ("chat :abc", UnknownKind),
            ("chat%3Aabc", UnknownKind),
            ("chat/abc", UnknownKind),
            ("chat:", InvalidId),
            ("task:", InvalidId),
            ("chat: abc", InvalidId),
            ("chat:abc ", InvalidId),
            ("task:a b", InvalidId),
            ("chat:a\tb", InvalidId),
            ("chat:a\nb", InvalidId),
            ("chat:a\u{0}b", InvalidId),
            ("task:a\u{7f}", InvalidId),
            ("chat:\u{a0}", InvalidId),
        ];
        for (text, error) in cases {
            assert_eq!(text.parse::<ResourceKey>(), Err(error), "{text:?}");
        }
        for value in ["", " ", "a b", "a\u{1b}"] {
            assert_eq!(ResourceId::new(value), None, "{value:?}");
        }
    }

    #[test]
    fn keys_serialize_as_canonical_strings() {
        assert_eq!(
            serde_json::to_string(&chat("abc")).unwrap(),
            r#""chat:abc""#
        );
        assert_eq!(
            serde_json::to_string(&task("abc")).unwrap(),
            r#""task:abc""#
        );
        assert_eq!(
            serde_json::from_str::<ResourceKey>(r#""task:abc""#).unwrap(),
            task("abc")
        );
        for json in [
            r#""chat:""#,
            r#""bogus""#,
            r#""CHAT:abc""#,
            "7",
            "null",
            r#"{"chat":"abc"}"#,
            r#"["chat","abc"]"#,
        ] {
            assert!(serde_json::from_str::<ResourceKey>(json).is_err(), "{json}");
        }
    }

    #[test]
    fn key_order_matches_serialized_text_order() {
        let keys = [
            task("Z"),
            chat("a:b"),
            chat("~"),
            task("0"),
            chat("b"),
            chat("a-b"),
            chat("B"),
            task("a"),
            chat("a"),
        ];
        let ordered: Vec<String> = keys
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            .iter()
            .map(ToString::to_string)
            .collect();
        let mut texts: Vec<String> = keys.iter().map(ToString::to_string).collect();
        texts.sort();
        assert_eq!(ordered, texts);
    }

    #[test]
    fn grants_round_trip_deterministically() {
        let canonical = r#"{"mode":"selected","keys":["chat:a","chat:z","task:a","task:b"]}"#;
        let cases = [
            (Grant::Everything {}, r#"{"mode":"everything"}"#),
            (Grant::AllProject {}, r#"{"mode":"all_project"}"#),
            (selected(&[]), r#"{"mode":"selected","keys":[]}"#),
            (
                selected(&[task("b"), chat("z"), task("a"), chat("a")]),
                canonical,
            ),
        ];
        for (grant, json) in cases {
            assert_eq!(serde_json::to_string(&grant).unwrap(), json);
            assert_eq!(serde_json::from_str::<Grant>(json).unwrap(), grant);
        }
        let shuffled =
            r#"{"keys":["task:b","chat:z","task:a","chat:a","chat:z"],"mode":"selected"}"#;
        let parsed: Grant = serde_json::from_str(shuffled).unwrap();
        assert_eq!(serde_json::to_string(&parsed).unwrap(), canonical);
        assert_eq!(
            serde_json::to_string(&serde_json::from_str::<Grant>(canonical).unwrap()).unwrap(),
            canonical
        );
    }

    #[test]
    fn rejects_invalid_grants() {
        for json in [
            r#"{"mode":"all"}"#,
            r#"{"mode":"Everything"}"#,
            r#"{"mode":"none"}"#,
            r#"{"mode":"selected"}"#,
            r#"{"mode":"selected","keys":["bogus"]}"#,
            r#"{"mode":"selected","keys":["chat:a","chat:"]}"#,
            r#"{"mode":"selected","keys":"chat:a"}"#,
            r#"{"mode":"selected","keys":null}"#,
            r#"{"mode":"selected","keys":[],"extra":1}"#,
            r#"{"mode":"all_project","keys":[]}"#,
            r#"{"mode":"everything","keys":[]}"#,
            r#"{"mode":"everything","keys":["chat:a"]}"#,
            r#"{"keys":["chat:a"]}"#,
            r#""everything""#,
            "{}",
            "null",
        ] {
            assert!(serde_json::from_str::<Grant>(json).is_err(), "{json}");
        }
    }
}
