//! Live supervision authority: the in-memory mandate grants that guard supervised chat
//! commands, native worker jobs and edit scopes (moved from `buddy::supervision_authority`;
//! the durable mandate records stay in Buddy's operator store).

pub mod authority;
