use serde::{Serialize, Serializer};

use crate::caller::{AccountId, AccountRole, Caller, MultiUserMode};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DisplayAccount {
    #[serde(serialize_with = "serialize_id")]
    id: AccountId,
    username: String,
    #[serde(serialize_with = "serialize_role")]
    role: AccountRole,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WhoamiResponse {
    #[serde(serialize_with = "serialize_mode")]
    mode: MultiUserMode,
    caller: WhoamiCaller,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WhoamiCaller {
    Owner { account: Option<DisplayAccount> },
    Account { account: DisplayAccount },
    Unauthenticated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WhoamiError {
    ImpossibleCaller,
    UnexpectedAccount,
    MissingAccount,
    IdMismatch,
    RoleMismatch,
}

impl DisplayAccount {
    pub fn new(
        id: AccountId,
        username: impl Into<String>,
        role: AccountRole,
    ) -> Option<DisplayAccount> {
        let username = username.into();
        (!username.is_empty()).then_some(DisplayAccount {
            id,
            username,
            role,
        })
    }
}

impl WhoamiResponse {
    pub fn project(
        mode: MultiUserMode,
        caller: &Caller,
        account: Option<DisplayAccount>,
    ) -> Result<WhoamiResponse, WhoamiError> {
        let caller = match (mode, caller) {
            (MultiUserMode::Off, Caller::Owner) => {
                if account.is_some() {
                    return Err(WhoamiError::UnexpectedAccount);
                }
                WhoamiCaller::Owner {
                    account: None,
                }
            }
            (MultiUserMode::Off, Caller::Account(_) | Caller::Unauthenticated) => {
                return Err(WhoamiError::ImpossibleCaller);
            }
            (MultiUserMode::On, Caller::Unauthenticated) => {
                if account.is_some() {
                    return Err(WhoamiError::UnexpectedAccount);
                }
                WhoamiCaller::Unauthenticated
            }
            (MultiUserMode::On, Caller::Owner) => {
                let account = account.ok_or(WhoamiError::MissingAccount)?;
                if account.role != AccountRole::Admin {
                    return Err(WhoamiError::RoleMismatch);
                }
                WhoamiCaller::Owner {
                    account: Some(account),
                }
            }
            (MultiUserMode::On, Caller::Account(signed_in)) => {
                let account = account.ok_or(WhoamiError::MissingAccount)?;
                if account.id != signed_in.id {
                    return Err(WhoamiError::IdMismatch);
                }
                if account.role != signed_in.role {
                    return Err(WhoamiError::RoleMismatch);
                }
                WhoamiCaller::Account {
                    account,
                }
            }
        };
        Ok(WhoamiResponse {
            mode,
            caller,
        })
    }
}

fn serialize_mode<S: Serializer>(mode: &MultiUserMode, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(match mode {
        MultiUserMode::Off => "off",
        MultiUserMode::On => "on",
    })
}

fn serialize_id<S: Serializer>(id: &AccountId, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(id.as_str())
}

fn serialize_role<S: Serializer>(role: &AccountRole, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(match role {
        AccountRole::Admin => "admin",
        AccountRole::User => "user",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caller::Account;

    const ALICE: &str = "5f0c9a3e7b2d4c18a6e9f1b03d7c2a64";
    const BOB: &str = "c41e8b7a0d9f4e2b8a1c6d3f5e7b9a02";

    fn account_id(value: &str) -> AccountId {
        AccountId::new(value).unwrap()
    }

    fn summary(id: &str, username: &str, role: AccountRole) -> Option<DisplayAccount> {
        Some(DisplayAccount::new(account_id(id), username, role).unwrap())
    }

    fn signed_in(id: &str, role: AccountRole) -> Caller {
        Caller::Account(Account {
            id: account_id(id),
            role,
        })
    }

    fn whoami_json(mode: MultiUserMode, caller: Caller, account: Option<DisplayAccount>) -> String {
        let response = WhoamiResponse::project(mode, &caller, account).unwrap();
        serde_json::to_string(&response).unwrap()
    }

    #[test]
    fn off_mode_reports_owner_with_null_account() {
        assert_eq!(
            whoami_json(MultiUserMode::Off, Caller::Owner, None),
            r#"{"mode":"off","caller":{"kind":"owner","account":null}}"#
        );
    }

    #[test]
    fn on_mode_reports_unauthenticated_caller_without_account() {
        assert_eq!(
            whoami_json(MultiUserMode::On, Caller::Unauthenticated, None),
            r#"{"mode":"on","caller":{"kind":"unauthenticated"}}"#
        );
    }

    #[test]
    fn on_mode_reports_owner_with_linked_admin_account() {
        assert_eq!(
            whoami_json(
                MultiUserMode::On,
                Caller::Owner,
                summary(ALICE, "Alice", AccountRole::Admin)
            ),
            r#"{"mode":"on","caller":{"kind":"owner","account":{"id":"5f0c9a3e7b2d4c18a6e9f1b03d7c2a64","username":"Alice","role":"admin"}}}"#
        );
    }

    #[test]
    fn on_mode_reports_signed_in_admin_and_user_accounts() {
        assert_eq!(
            whoami_json(
                MultiUserMode::On,
                signed_in(ALICE, AccountRole::Admin),
                summary(ALICE, "Alice", AccountRole::Admin)
            ),
            r#"{"mode":"on","caller":{"kind":"account","account":{"id":"5f0c9a3e7b2d4c18a6e9f1b03d7c2a64","username":"Alice","role":"admin"}}}"#
        );
        assert_eq!(
            whoami_json(
                MultiUserMode::On,
                signed_in(BOB, AccountRole::User),
                summary(BOB, "bob.smith", AccountRole::User)
            ),
            r#"{"mode":"on","caller":{"kind":"account","account":{"id":"c41e8b7a0d9f4e2b8a1c6d3f5e7b9a02","username":"bob.smith","role":"user"}}}"#
        );
    }

    #[test]
    fn refuses_impossible_or_mismatched_inputs_without_leaking_identity() {
        use AccountRole::{Admin, User};
        use MultiUserMode::{Off, On};
        use WhoamiError::{
            IdMismatch, ImpossibleCaller, MissingAccount, RoleMismatch, UnexpectedAccount,
        };
        let cases = [
            (
                "off mode with signed-in caller",
                Off,
                signed_in(ALICE, Admin),
                summary(ALICE, "Alice", Admin),
                ImpossibleCaller,
            ),
            (
                "off mode with unauthenticated caller",
                Off,
                Caller::Unauthenticated,
                None,
                ImpossibleCaller,
            ),
            (
                "off mode owner with account",
                Off,
                Caller::Owner,
                summary(ALICE, "Alice", Admin),
                UnexpectedAccount,
            ),
            (
                "unauthenticated caller with account",
                On,
                Caller::Unauthenticated,
                summary(BOB, "bob.smith", User),
                UnexpectedAccount,
            ),
            (
                "owner without linked account",
                On,
                Caller::Owner,
                None,
                MissingAccount,
            ),
            (
                "signed-in caller without account",
                On,
                signed_in(BOB, User),
                None,
                MissingAccount,
            ),
            (
                "owner linked to user account",
                On,
                Caller::Owner,
                summary(BOB, "bob.smith", User),
                RoleMismatch,
            ),
            (
                "user caller shown as admin",
                On,
                signed_in(BOB, User),
                summary(BOB, "bob.smith", Admin),
                RoleMismatch,
            ),
            (
                "admin caller shown as user",
                On,
                signed_in(ALICE, Admin),
                summary(ALICE, "Alice", User),
                RoleMismatch,
            ),
            (
                "caller shown as another account",
                On,
                signed_in(BOB, User),
                summary(ALICE, "Alice", User),
                IdMismatch,
            ),
            (
                "user caller shown as another admin",
                On,
                signed_in(BOB, User),
                summary(ALICE, "Alice", Admin),
                IdMismatch,
            ),
        ];
        for (name, mode, caller, account, expected) in cases {
            let refused = WhoamiResponse::project(mode, &caller, account).unwrap_err();
            assert_eq!(refused, expected, "{name}");
            let rendered = format!("{refused:?}");
            for identity in [ALICE, BOB, "Alice", "bob.smith"] {
                assert!(!rendered.contains(identity), "{name}: {rendered}");
            }
        }
    }

    #[test]
    fn display_account_requires_nonempty_username() {
        assert_eq!(
            DisplayAccount::new(account_id(ALICE), "", AccountRole::Admin),
            None
        );
    }
}
