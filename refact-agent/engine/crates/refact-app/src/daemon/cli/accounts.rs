use std::io::{self, IsTerminal, Read, Write};
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::UNIX_EPOCH;

use refact_auth_core::{
    AccountRole, AccountState, AccountStore, AccountStoreError, AccountSummary,
    AdministrationActor::VerifiedHostOwner, AdministrationError, MultiUserMode, Username,
};
use serde_json::json;

use super::{print_json, print_value, write_error, CliCommand, CliError, CliOptions};
use crate::daemon::{auth, config, paths, state};

#[cfg(test)]
mod tests;

pub(super) const USERS_HELP: &str = "refact users list [--json]
refact users reset-password <name> --password-stdin [--json]
refact users remove <name> [--json]

Manage local accounts without starting a daemon. The owner is protected. A reset
reads one UTF-8 password (up to 4096 bytes) from a private pipe or file, never
from a terminal or command argument.
It signs out the account and invalidates its outstanding password reset link.";

pub(super) const MODE_HELP: &str = "refact multi-user status [--json]
refact multi-user on [--admin <name> --password-stdin] [--json]
refact multi-user off [--json]

First setup requires --admin and one UTF-8 password (up to 4096 bytes) from a
private pipe or file. Omit both setup options to re-enable existing accounts.
Turning the mode off keeps accounts and requires another configured credential
on a network bind. Isolate standalone engines sharing the store before disabling.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountCommand {
    List,
    ResetPassword(String),
    Remove(String),
    Status,
    On { admin: Option<String> },
    Off,
}

pub(super) fn parse(group: &str, args: &[String]) -> Result<CliOptions, String> {
    let help = if group == "users" {
        USERS_HELP
    } else {
        MODE_HELP
    };
    let mut json = false;
    let mut password_stdin = false;
    let mut admin = None;
    let mut words = Vec::new();
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--json" if !json => json = true,
            "--password-stdin" if !password_stdin => password_stdin = true,
            "--admin" if group == "multi-user" && admin.is_none() => {
                admin = Some(valid_name(args.next().ok_or(help)?)?);
            }
            _ if arg.starts_with('-') => return Err(help.into()),
            _ => words.push(arg),
        }
    }
    // Do not echo unexpected arguments: a password may have been supplied by mistake.
    let command = match (group, words.as_slice()) {
        ("users", ["list"]) if !password_stdin => AccountCommand::List,
        ("users", ["remove", name]) if !password_stdin => AccountCommand::Remove(valid_name(name)?),
        ("users", ["reset-password", name]) if password_stdin => {
            AccountCommand::ResetPassword(valid_name(name)?)
        }
        ("multi-user", ["on"]) if password_stdin == admin.is_some() => AccountCommand::On {
            admin,
        },
        ("multi-user", ["off"]) if !password_stdin && admin.is_none() => AccountCommand::Off,
        ("multi-user", ["status"]) if !password_stdin && admin.is_none() => AccountCommand::Status,
        _ => return Err(help.into()),
    };
    Ok(CliOptions {
        command: CliCommand::Accounts {
            command,
            json,
        },
    })
}

fn valid_name(name: &str) -> Result<String, String> {
    Username::parse(name).map_err(|error| error.to_string())?;
    Ok(name.to_owned())
}

fn read_password(input: impl Read, terminal: bool) -> Result<String, CliError> {
    if terminal {
        return Err(CliError::runtime(
            "--password-stdin requires a pipe or file, not a terminal",
        ));
    }
    const MAX_BYTES: usize = 4096;
    let mut password = String::new();
    input
        .take((MAX_BYTES + 3) as u64)
        .read_to_string(&mut password)
        .map_err(|_| CliError::runtime("could not read a UTF-8 password from stdin"))?;
    if password.ends_with('\n') {
        password.pop();
        if password.ends_with('\r') {
            password.pop();
        }
    }
    if password.is_empty() || password.len() > MAX_BYTES || password.contains(['\r', '\n']) {
        return Err(CliError::runtime(
            "supply one password of at most 4096 bytes on stdin",
        ));
    }
    Ok(password)
}

struct LocalFiles {
    accounts: PathBuf,
    config: PathBuf,
    discovery: PathBuf,
}

pub(super) async fn run(
    command: AccountCommand,
    json: bool,
    out: &mut dyn Write,
) -> Result<i32, CliError> {
    let files = LocalFiles {
        accounts: paths::multiuser_config_path().map_err(account_error)?,
        config: paths::daemon_config_path(),
        discovery: paths::daemon_json_path(),
    };
    files
        .run(command, json, out, || {
            let stdin = io::stdin();
            let terminal = stdin.is_terminal();
            read_password(stdin.lock(), terminal)
        })
        .await
}

fn account_error(error: impl std::fmt::Display) -> CliError {
    CliError::runtime(error.to_string())
}

impl LocalFiles {
    async fn run(
        &self,
        command: AccountCommand,
        json: bool,
        out: &mut dyn Write,
        password: impl FnOnce() -> Result<String, CliError>,
    ) -> Result<i32, CliError> {
        let store = AccountStore::new(self.accounts.clone()).map_err(account_error)?;
        let state = store.state().map_err(account_error)?;
        let enabled = state.mode() == MultiUserMode::On;
        match command {
            AccountCommand::List => list(&state, json, out)?,
            AccountCommand::ResetPassword(name) => {
                let user = target(&state, &name)?;
                store
                    .set_password(VerifiedHostOwner, user.id(), &password()?)
                    .map_err(account_error)?;
                let name = user.username().as_str();
                print_value(
                    out,
                    json,
                    &json!({"password_reset": name}),
                    &format!("Password reset for {name}."),
                )?;
            }
            AccountCommand::Remove(name) => {
                let user = target(&state, &name)?;
                store
                    .remove_account(VerifiedHostOwner, user.id())
                    .map_err(account_error)?;
                let name = user.username().as_str();
                print_value(
                    out,
                    json,
                    &json!({"removed": name}),
                    &format!("Removed {name}."),
                )?;
            }
            AccountCommand::Status => {
                let mode = if enabled { "on" } else { "off" };
                let initialized = state.owner().is_some();
                let setup = if initialized {
                    ""
                } else {
                    " (not initialized)"
                };
                print_value(
                    out,
                    json,
                    &json!({"mode": mode, "initialized": initialized}),
                    &format!("Multi-user mode: {mode}{setup}"),
                )?;
            }
            AccountCommand::On {
                admin,
            } => {
                match (state.owner(), admin) {
                    (None, Some(name)) => {
                        let password = password()?;
                        store.ensure_directory().map_err(account_error)?;
                        store
                            .bootstrap_first_admin(&name, &password)
                            .map_err(account_error)?;
                    }
                    (None, None) => {
                        return Err(CliError::runtime(
                            "first setup requires --admin <name> --password-stdin",
                        ))
                    }
                    (Some(_), Some(_)) => {
                        return Err(account_error(AccountStoreError::AlreadyInitialized))
                    }
                    (Some(_), None) if !enabled => store
                        .set_mode(VerifiedHostOwner, MultiUserMode::On)
                        .map_err(account_error)?,
                    (Some(_), None) => {}
                }
                print_value(out, json, &json!({"mode": "on"}), "Multi-user mode: on")?;
            }
            AccountCommand::Off => {
                if enabled {
                    self.check_disable().await?;
                    store
                        .set_mode(VerifiedHostOwner, MultiUserMode::Off)
                        .map_err(account_error)?;
                }
                print_value(out, json, &json!({"mode": "off"}), "Multi-user mode: off")?;
            }
        }
        Ok(0)
    }

    async fn check_disable(&self) -> Result<(), CliError> {
        let unverified = || {
            CliError::runtime(
                "cannot verify daemon network settings; check daemon.yaml and daemon.json",
            )
        };
        let config = config::load_from_path(&self.config)
            .await
            .map_err(|_| unverified())?;
        let bind = config.bind.parse::<IpAddr>().map_err(|_| unverified())?;
        let info = state::read_daemon_info(&self.discovery)
            .await
            .map_err(|_| unverified())?;
        let active_bind = info
            .as_ref()
            .map(|info| info.bind.parse::<IpAddr>())
            .transpose()
            .map_err(|_| unverified())?;
        if bind.is_loopback() && active_bind.is_none_or(|ip| ip.is_loopback()) {
            return Ok(());
        }
        if !auth::daemon_lan_auth_ok(&config) {
            return Err(CliError::runtime("cannot turn off multi-user mode on a network bind without a configured daemon token or username and password"));
        }
        if let Some(info) = info {
            // A transport token minted for multi-user mode is not a legacy credential.
            let modified = std::fs::metadata(&self.config)
                .and_then(|meta| meta.modified())
                .map_err(|_| unverified())?
                .duration_since(UNIX_EPOCH)
                .map_err(|_| unverified())?;
            let expected = config
                .auth
                .token
                .as_deref()
                .filter(|value| !value.is_empty());
            let actual = info
                .auth_token
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(unverified)?;
            if active_bind != Some(bind)
                || modified.as_millis() > u128::from(info.started_at_ms)
                || expected.is_some_and(|expected| !auth::token_matches(actual, expected))
            {
                return Err(CliError::runtime("daemon network settings may have changed; restart the daemon before turning off multi-user mode"));
            }
        }
        Ok(())
    }
}

fn target<'a>(state: &'a AccountState, name: &str) -> Result<&'a AccountSummary, CliError> {
    if state.mode() != MultiUserMode::On {
        return Err(account_error(AdministrationError::Disabled));
    }
    let user = state
        .accounts()
        .iter()
        .find(|user| user.username().as_str().eq_ignore_ascii_case(name))
        .ok_or_else(|| account_error(AdministrationError::UnknownAccount))?;
    if state.owner() == Some(user.id()) {
        return Err(account_error(AdministrationError::OwnerProtected));
    }
    Ok(user)
}

fn list(state: &AccountState, json: bool, out: &mut dyn Write) -> Result<(), CliError> {
    let users = state.accounts().iter().map(|user| {
        let role = match user.role() {
            AccountRole::Admin => "admin",
            AccountRole::User => "user",
        };
        (
            user.username().as_str(),
            role,
            state.owner() == Some(user.id()),
        )
    });
    if json {
        let rows = users
            .map(|(username, role, owner)| {
                json!({"username": username, "role": role, "owner": owner})
            })
            .collect::<Vec<_>>();
        print_json(out, &json!({"users": rows}))
    } else {
        writeln!(out, "USERNAME\tROLE").map_err(write_error)?;
        for (username, role, owner) in users {
            let suffix = if owner { " (owner)" } else { "" };
            writeln!(out, "{username}\t{role}{suffix}").map_err(write_error)?;
        }
        Ok(())
    }
}
