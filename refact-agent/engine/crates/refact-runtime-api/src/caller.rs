#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountId(String);

impl AccountId {
    pub fn new(value: impl Into<String>) -> Option<AccountId> {
        let value = value.into();
        (!value.is_empty()).then_some(AccountId(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountRole {
    Admin,
    User,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub id: AccountId,
    pub role: AccountRole,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Caller {
    Owner,
    Account(Account),
    Unauthenticated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MultiUserMode {
    Off,
    On,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Server {
    Standalone,
    Daemon(DaemonCredential),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DaemonCredential {
    Verified,
    Unverified,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Peer {
    Loopback,
    Remote,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Absent,
    Loopback,
    TrustedIde,
    Untrusted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Forwarding {
    Absent,
    Present,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Session {
    Verified(Account),
    Unverified,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallerFacts {
    pub server: Server,
    pub peer: Peer,
    pub origin: Origin,
    pub forwarding: Forwarding,
    pub session: Session,
}

impl CallerFacts {
    fn has_verified_daemon_credential(&self) -> bool {
        matches!(self.server, Server::Daemon(DaemonCredential::Verified))
    }

    fn is_trusted_direct_loopback(&self) -> bool {
        matches!(self.peer, Peer::Loopback)
            && matches!(self.forwarding, Forwarding::Absent)
            && matches!(
                self.origin,
                Origin::Absent | Origin::Loopback | Origin::TrustedIde
            )
    }
}

pub fn resolve_caller(mode: MultiUserMode, facts: CallerFacts) -> Caller {
    if mode == MultiUserMode::Off
        || facts.has_verified_daemon_credential()
        || facts.is_trusted_direct_loopback()
    {
        return Caller::Owner;
    }
    match facts.session {
        Session::Verified(account) => Caller::Account(account),
        Session::Unverified => Caller::Unauthenticated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STANDALONE: Server = Server::Standalone;
    const DAEMON_VERIFIED: Server = Server::Daemon(DaemonCredential::Verified);
    const DAEMON_UNVERIFIED: Server = Server::Daemon(DaemonCredential::Unverified);

    fn account(id: &str, role: AccountRole) -> Account {
        Account {
            id: AccountId::new(id).unwrap(),
            role,
        }
    }

    fn alice_admin() -> Account {
        account("acct-alice", AccountRole::Admin)
    }

    fn bob_user() -> Account {
        account("acct-bob", AccountRole::User)
    }

    fn local(server: Server) -> CallerFacts {
        CallerFacts {
            server,
            peer: Peer::Loopback,
            origin: Origin::Absent,
            forwarding: Forwarding::Absent,
            session: Session::Unverified,
        }
    }

    fn remote(server: Server) -> CallerFacts {
        local(server).with_peer(Peer::Remote)
    }

    impl CallerFacts {
        fn with_peer(self, peer: Peer) -> CallerFacts {
            CallerFacts {
                peer,
                ..self
            }
        }

        fn with_origin(self, origin: Origin) -> CallerFacts {
            CallerFacts {
                origin,
                ..self
            }
        }

        fn forwarded(self) -> CallerFacts {
            CallerFacts {
                forwarding: Forwarding::Present,
                ..self
            }
        }

        fn signed_in(self, account: Account) -> CallerFacts {
            CallerFacts {
                session: Session::Verified(account),
                ..self
            }
        }
    }

    #[test]
    fn resolves_exact_caller_for_each_trust_scenario() {
        use MultiUserMode::{Off, On};
        let cases = [
            (
                "standalone loopback without origin",
                On,
                local(STANDALONE),
                Caller::Owner,
            ),
            (
                "standalone loopback with loopback origin",
                On,
                local(STANDALONE).with_origin(Origin::Loopback),
                Caller::Owner,
            ),
            (
                "standalone loopback with IDE webview origin",
                On,
                local(STANDALONE).with_origin(Origin::TrustedIde),
                Caller::Owner,
            ),
            (
                "daemon loopback without credential",
                On,
                local(DAEMON_UNVERIFIED),
                Caller::Owner,
            ),
            (
                "daemon credential from remote peer",
                On,
                remote(DAEMON_VERIFIED),
                Caller::Owner,
            ),
            (
                "daemon credential outranks forwarded untrusted signed-in request",
                On,
                remote(DAEMON_VERIFIED)
                    .with_origin(Origin::Untrusted)
                    .forwarded()
                    .signed_in(bob_user()),
                Caller::Owner,
            ),
            (
                "standalone remote without session",
                On,
                remote(STANDALONE),
                Caller::Unauthenticated,
            ),
            (
                "daemon remote without credential or session",
                On,
                remote(DAEMON_UNVERIFIED),
                Caller::Unauthenticated,
            ),
            (
                "remote peer with IDE-looking origin",
                On,
                remote(STANDALONE).with_origin(Origin::TrustedIde),
                Caller::Unauthenticated,
            ),
            (
                "remote peer with loopback origin",
                On,
                remote(DAEMON_UNVERIFIED).with_origin(Origin::Loopback),
                Caller::Unauthenticated,
            ),
            (
                "loopback peer with untrusted origin",
                On,
                local(STANDALONE).with_origin(Origin::Untrusted),
                Caller::Unauthenticated,
            ),
            (
                "loopback peer with forwarding indicators",
                On,
                local(STANDALONE).forwarded(),
                Caller::Unauthenticated,
            ),
            (
                "forwarded loopback peer with IDE webview origin",
                On,
                local(DAEMON_UNVERIFIED)
                    .with_origin(Origin::TrustedIde)
                    .forwarded(),
                Caller::Unauthenticated,
            ),
            (
                "unknown peer without origin",
                On,
                local(STANDALONE).with_peer(Peer::Unknown),
                Caller::Unauthenticated,
            ),
            (
                "remote admin session",
                On,
                remote(STANDALONE).signed_in(alice_admin()),
                Caller::Account(alice_admin()),
            ),
            (
                "remote user session",
                On,
                remote(DAEMON_UNVERIFIED).signed_in(bob_user()),
                Caller::Account(bob_user()),
            ),
            (
                "remote IDE-looking origin with user session",
                On,
                remote(STANDALONE)
                    .with_origin(Origin::TrustedIde)
                    .signed_in(bob_user()),
                Caller::Account(bob_user()),
            ),
            (
                "untrusted origin on loopback keeps the verified account",
                On,
                local(STANDALONE)
                    .with_origin(Origin::Untrusted)
                    .signed_in(alice_admin()),
                Caller::Account(alice_admin()),
            ),
            (
                "forwarded loopback keeps the verified account",
                On,
                local(DAEMON_UNVERIFIED).forwarded().signed_in(bob_user()),
                Caller::Account(bob_user()),
            ),
            (
                "unknown peer keeps the verified account",
                On,
                local(STANDALONE)
                    .with_peer(Peer::Unknown)
                    .signed_in(bob_user()),
                Caller::Account(bob_user()),
            ),
            (
                "direct loopback outranks a user session cookie",
                On,
                local(STANDALONE).signed_in(bob_user()),
                Caller::Owner,
            ),
            (
                "direct loopback with IDE webview origin outranks an admin session cookie",
                On,
                local(DAEMON_UNVERIFIED)
                    .with_origin(Origin::TrustedIde)
                    .signed_in(alice_admin()),
                Caller::Owner,
            ),
            (
                "legacy off keeps owner for a forwarded remote request",
                Off,
                remote(STANDALONE)
                    .with_origin(Origin::Untrusted)
                    .forwarded(),
                Caller::Owner,
            ),
            (
                "legacy off ignores account sessions",
                Off,
                remote(DAEMON_UNVERIFIED).signed_in(bob_user()),
                Caller::Owner,
            ),
            (
                "legacy off keeps owner for an unknown peer",
                Off,
                local(STANDALONE).with_peer(Peer::Unknown),
                Caller::Owner,
            ),
        ];
        for (name, mode, facts, expected) in cases {
            assert_eq!(resolve_caller(mode, facts), expected, "{name}");
        }
    }

    #[test]
    fn owner_requires_daemon_credential_or_trusted_direct_loopback() {
        let servers = [STANDALONE, DAEMON_VERIFIED, DAEMON_UNVERIFIED];
        let peers = [Peer::Loopback, Peer::Remote, Peer::Unknown];
        let origins = [
            Origin::Absent,
            Origin::Loopback,
            Origin::TrustedIde,
            Origin::Untrusted,
        ];
        let forwardings = [Forwarding::Absent, Forwarding::Present];
        let sessions = [
            Session::Unverified,
            Session::Verified(alice_admin()),
            Session::Verified(bob_user()),
        ];
        let mut checked = 0;
        for server in servers {
            for peer in peers {
                for origin in origins {
                    for forwarding in forwardings {
                        for session in &sessions {
                            let facts = CallerFacts {
                                server,
                                peer,
                                origin,
                                forwarding,
                                session: session.clone(),
                            };
                            let owner = server == DAEMON_VERIFIED
                                || (peer == Peer::Loopback
                                    && forwarding == Forwarding::Absent
                                    && origin != Origin::Untrusted);
                            let expected = match (owner, session) {
                                (true, _) => Caller::Owner,
                                (false, Session::Verified(account)) => {
                                    Caller::Account(account.clone())
                                }
                                (false, Session::Unverified) => Caller::Unauthenticated,
                            };
                            assert_eq!(
                                resolve_caller(MultiUserMode::On, facts.clone()),
                                expected,
                                "{facts:?}"
                            );
                            assert_eq!(
                                resolve_caller(MultiUserMode::Off, facts.clone()),
                                Caller::Owner,
                                "{facts:?}"
                            );
                            checked += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(checked, 216);
    }

    #[test]
    fn account_id_rejects_empty_value() {
        assert_eq!(AccountId::new(""), None);
        assert_eq!(
            AccountId::new("acct-alice").as_ref().map(AccountId::as_str),
            Some("acct-alice")
        );
    }
}
