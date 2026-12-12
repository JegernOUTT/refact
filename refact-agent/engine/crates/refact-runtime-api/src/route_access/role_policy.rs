use super::RouteMethod;
use crate::caller::{AccountId, AccountRole, Caller, MultiUserMode};
use crate::event_bus::topic_access::AccessClass;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RoleDecision {
    Allow,
    Deny,
    RequireScope(ScopeKind),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScopeKind {
    Chat,
    Task,
    OwnList,
    Workspace,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ItemDecision {
    Granted,
    Refused,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PathDecision {
    Validated,
    Rejected,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ScopeEvidence {
    Chat(ItemDecision),
    Task(ItemDecision),
    OwnList(AccountId),
    Workspace(PathDecision),
}

pub fn decide_route_access(
    mode: MultiUserMode,
    caller: &Caller,
    method: Option<RouteMethod>,
    class: Option<AccessClass>,
    scope: Option<&ScopeEvidence>,
) -> RoleDecision {
    let account = match (mode, caller) {
        (MultiUserMode::Off, _) | (MultiUserMode::On, Caller::Owner) => return RoleDecision::Allow,
        (MultiUserMode::On, Caller::Unauthenticated) => return RoleDecision::Deny,
        (MultiUserMode::On, Caller::Account(account)) => account,
    };
    let (Some(method), Some(class)) = (method, class) else {
        return RoleDecision::Deny;
    };
    match account.role {
        AccountRole::Admin => admin_decision(class),
        AccountRole::User => user_decision(&account.id, method, class, scope),
    }
}

fn admin_decision(class: AccessClass) -> RoleDecision {
    match class {
        AccessClass::Open
        | AccessClass::Chat
        | AccessClass::Task
        | AccessClass::OwnList
        | AccessClass::ReadOnly
        | AccessClass::Workspace
        | AccessClass::AdminOnly => RoleDecision::Allow,
        AccessClass::Host => RoleDecision::Deny,
    }
}

fn user_decision(
    account: &AccountId,
    method: RouteMethod,
    class: AccessClass,
    scope: Option<&ScopeEvidence>,
) -> RoleDecision {
    match class {
        AccessClass::Open => RoleDecision::Allow,
        AccessClass::ReadOnly if method == RouteMethod::Get => RoleDecision::Allow,
        AccessClass::Chat => scoped_decision(ScopeKind::Chat, account, scope),
        AccessClass::Task => scoped_decision(ScopeKind::Task, account, scope),
        AccessClass::OwnList => scoped_decision(ScopeKind::OwnList, account, scope),
        AccessClass::Workspace => scoped_decision(ScopeKind::Workspace, account, scope),
        AccessClass::ReadOnly | AccessClass::AdminOnly | AccessClass::Host => RoleDecision::Deny,
    }
}

fn scoped_decision(
    required: ScopeKind,
    account: &AccountId,
    scope: Option<&ScopeEvidence>,
) -> RoleDecision {
    let Some(evidence) = scope else {
        return RoleDecision::RequireScope(required);
    };
    let satisfied = match (required, evidence) {
        (ScopeKind::Chat, ScopeEvidence::Chat(decision))
        | (ScopeKind::Task, ScopeEvidence::Task(decision)) => *decision == ItemDecision::Granted,
        (ScopeKind::OwnList, ScopeEvidence::OwnList(key_account)) => key_account == account,
        (ScopeKind::Workspace, ScopeEvidence::Workspace(decision)) => {
            *decision == PathDecision::Validated
        }
        _ => false,
    };
    if satisfied {
        RoleDecision::Allow
    } else {
        RoleDecision::Deny
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::RoleDecision::{self, Allow, Deny, RequireScope};
    use super::{decide_route_access, ItemDecision, PathDecision, ScopeEvidence, ScopeKind};
    use crate::caller::{Account, AccountId, AccountRole, Caller, MultiUserMode};
    use crate::event_bus::topic_access::AccessClass::{
        self, AdminOnly, Chat, Host, Open, OwnList, ReadOnly, Task, Workspace,
    };
    use crate::route_access::RouteMethod::{self, Delete, Get, Head, Options, Patch, Post, Put, Trace};
    use crate::route_access::{route_access_class, IMPLICIT_METHODS, PROVIDER_MANAGEMENT_ROUTES};

    const KNOWN_METHODS: [RouteMethod; 8] = [Get, Head, Post, Put, Patch, Delete, Options, Trace];

    const CLASSES: [Option<AccessClass>; 9] = [
        Some(Open),
        Some(Chat),
        Some(Task),
        Some(OwnList),
        Some(ReadOnly),
        Some(Workspace),
        Some(AdminOnly),
        Some(Host),
        None,
    ];

    const SCOPE_NAMES: [&str; 10] = [
        "missing",
        "chat granted",
        "chat refused",
        "task granted",
        "task refused",
        "own list key",
        "other account list key",
        "case-variant list key",
        "path validated",
        "path rejected",
    ];

    const ADMIN_EXPECTED: [(Option<AccessClass>, RoleDecision); 9] = [
        (Some(Open), Allow),
        (Some(Chat), Allow),
        (Some(Task), Allow),
        (Some(OwnList), Allow),
        (Some(ReadOnly), Allow),
        (Some(Workspace), Allow),
        (Some(AdminOnly), Allow),
        (Some(Host), Deny),
        (None, Deny),
    ];

    const A: RoleDecision = Allow;
    const D: RoleDecision = Deny;
    const NEED_CHAT: RoleDecision = RequireScope(ScopeKind::Chat);
    const NEED_TASK: RoleDecision = RequireScope(ScopeKind::Task);
    const NEED_LIST: RoleDecision = RequireScope(ScopeKind::OwnList);
    const NEED_PATH: RoleDecision = RequireScope(ScopeKind::Workspace);

    const USER_EXPECTED: [(Option<AccessClass>, [RoleDecision; 10]); 8] = [
        (Some(Open), [A; 10]),
        (Some(Chat), [NEED_CHAT, A, D, D, D, D, D, D, D, D]),
        (Some(Task), [NEED_TASK, D, D, A, D, D, D, D, D, D]),
        (Some(OwnList), [NEED_LIST, D, D, D, D, A, D, D, D, D]),
        (Some(Workspace), [NEED_PATH, D, D, D, D, D, D, D, A, D]),
        (Some(AdminOnly), [D; 10]),
        (Some(Host), [D; 10]),
        (None, [D; 10]),
    ];

    const USER_READ_ONLY_EXPECTED: [(RouteMethod, RoleDecision); 8] = [
        (Get, Allow),
        (Head, Deny),
        (Post, Deny),
        (Put, Deny),
        (Patch, Deny),
        (Delete, Deny),
        (Options, Deny),
        (Trace, Deny),
    ];

    fn account(id: &str, role: AccountRole) -> Caller {
        Caller::Account(Account {
            id: AccountId::new(id).unwrap(),
            role,
        })
    }

    fn admin() -> Caller {
        account("acct-alice", AccountRole::Admin)
    }

    fn user() -> Caller {
        account("acct-bob", AccountRole::User)
    }

    fn callers() -> [Caller; 4] {
        [Caller::Owner, admin(), user(), Caller::Unauthenticated]
    }

    fn methods() -> Vec<Option<RouteMethod>> {
        KNOWN_METHODS
            .iter()
            .copied()
            .map(Some)
            .chain([None])
            .collect()
    }

    fn scopes() -> [Option<ScopeEvidence>; 10] {
        let list_key = |id: &str| Some(ScopeEvidence::OwnList(AccountId::new(id).unwrap()));
        [
            None,
            Some(ScopeEvidence::Chat(ItemDecision::Granted)),
            Some(ScopeEvidence::Chat(ItemDecision::Refused)),
            Some(ScopeEvidence::Task(ItemDecision::Granted)),
            Some(ScopeEvidence::Task(ItemDecision::Refused)),
            list_key("acct-bob"),
            list_key("acct-alice"),
            list_key("ACCT-BOB"),
            Some(ScopeEvidence::Workspace(PathDecision::Validated)),
            Some(ScopeEvidence::Workspace(PathDecision::Rejected)),
        ]
    }

    fn decide(
        mode: MultiUserMode,
        caller: &Caller,
        method: Option<RouteMethod>,
        class: Option<AccessClass>,
        scope: &Option<ScopeEvidence>,
    ) -> RoleDecision {
        decide_route_access(mode, caller, method, class, scope.as_ref())
    }

    fn assert_everywhere(mode: MultiUserMode, caller: &Caller, expected: RoleDecision) {
        let mut checked = 0;
        for class in CLASSES {
            for method in methods() {
                for scope in scopes() {
                    assert_eq!(
                        decide(mode, caller, method, class, &scope),
                        expected,
                        "{mode:?} {caller:?} {method:?} {class:?} {scope:?}"
                    );
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 9 * 9 * 10);
    }

    #[test]
    fn off_mode_allows_every_caller_class_method_and_scope() {
        for caller in callers() {
            assert_everywhere(MultiUserMode::Off, &caller, Allow);
        }
    }

    #[test]
    fn on_mode_owner_is_allowed_and_unauthenticated_is_denied_everywhere() {
        assert_everywhere(MultiUserMode::On, &Caller::Owner, Allow);
        assert_everywhere(MultiUserMode::On, &Caller::Unauthenticated, Deny);
    }

    #[test]
    fn on_mode_admin_is_refused_host_unclassified_and_unknown_methods() {
        let covered: HashSet<_> = ADMIN_EXPECTED.iter().map(|&(class, _)| class).collect();
        assert_eq!(covered, CLASSES.into_iter().collect::<HashSet<_>>());
        for (class, expected) in ADMIN_EXPECTED {
            for scope in scopes() {
                for method in KNOWN_METHODS {
                    assert_eq!(
                        decide(MultiUserMode::On, &admin(), Some(method), class, &scope),
                        expected,
                        "{method:?} {class:?} {scope:?}"
                    );
                }
                assert_eq!(
                    decide(MultiUserMode::On, &admin(), None, class, &scope),
                    Deny,
                    "unknown method {class:?} {scope:?}"
                );
            }
        }
    }

    #[test]
    fn on_mode_user_outcomes_follow_class_method_and_scope() {
        let mut covered: HashSet<_> = USER_EXPECTED.iter().map(|&(class, _)| class).collect();
        covered.insert(Some(ReadOnly));
        assert_eq!(covered, CLASSES.into_iter().collect::<HashSet<_>>());
        for (class, row) in USER_EXPECTED {
            for (name, (scope, expected)) in SCOPE_NAMES.iter().zip(scopes().into_iter().zip(row)) {
                for method in KNOWN_METHODS {
                    assert_eq!(
                        decide(MultiUserMode::On, &user(), Some(method), class, &scope),
                        expected,
                        "{method:?} {class:?} {name}"
                    );
                }
            }
        }
        for (method, expected) in USER_READ_ONLY_EXPECTED {
            for (name, scope) in SCOPE_NAMES.iter().zip(scopes()) {
                assert_eq!(
                    decide(
                        MultiUserMode::On,
                        &user(),
                        Some(method),
                        Some(ReadOnly),
                        &scope
                    ),
                    expected,
                    "{method:?} read-only {name}"
                );
            }
        }
        for class in CLASSES {
            for (name, scope) in SCOPE_NAMES.iter().zip(scopes()) {
                assert_eq!(
                    decide(MultiUserMode::On, &user(), None, class, &scope),
                    Deny,
                    "unknown method {class:?} {name}"
                );
            }
        }
    }

    #[test]
    fn registered_provider_routes_follow_role_policy() {
        let get_templates: Vec<&str> = PROVIDER_MANAGEMENT_ROUTES
            .iter()
            .filter(|&&(method, _)| method == Get)
            .map(|&(_, template)| template)
            .collect();
        let registered =
            PROVIDER_MANAGEMENT_ROUTES
                .iter()
                .copied()
                .chain(IMPLICIT_METHODS.iter().flat_map(|&(implicit, served_by)| {
                    assert_eq!((implicit, served_by), (Head, Get));
                    get_templates
                        .iter()
                        .map(move |&template| (implicit, template))
                }));
        let mut checked = 0;
        for (method, template) in registered {
            let class = route_access_class(method, template);
            assert_eq!(class, Some(AdminOnly), "{method:?} {template}");
            let expected = [Allow, Allow, Deny, Deny];
            for (caller, expected) in callers().iter().zip(expected) {
                assert_eq!(
                    decide(MultiUserMode::On, caller, Some(method), class, &None),
                    expected,
                    "{caller:?} {method:?} {template}"
                );
                assert_eq!(
                    decide(MultiUserMode::Off, caller, Some(method), class, &None),
                    Allow,
                    "off {caller:?} {method:?} {template}"
                );
            }
            checked += 1;
        }
        assert_eq!(checked, 29 + 13);
    }

    #[test]
    fn unregistered_routes_are_refused_for_every_account() {
        let unregistered = [
            (Put, "/providers/:name"),
            (Get, "/defaults"),
            (Get, "/providers/openai"),
            (Get, "/v1/providers"),
            (Get, "/providers/quotas/refresh"),
            (Post, "/auth/whoami"),
            (Get, "/auth/whoami/:id"),
            (Get, "/chats/:chat_id"),
        ];
        for (method, template) in unregistered {
            let class = route_access_class(method, template);
            assert_eq!(class, None, "{method:?} {template}");
            let expected = [Allow, Deny, Deny, Deny];
            for (caller, expected) in callers().iter().zip(expected) {
                for scope in scopes() {
                    assert_eq!(
                        decide(MultiUserMode::On, caller, Some(method), class, &scope),
                        expected,
                        "{caller:?} {method:?} {template} {scope:?}"
                    );
                }
            }
        }
    }
}
