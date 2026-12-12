# Multi-user mode: operator guide

> **Status: not yet delivered.** Multi-user mode is still being built. No released
> version of Refact can turn it on, and a running Refact today has no per-person
> sign-in, accounts, named access or public links. Some pieces exist in the source tree but are
> not connected to a running server.
>
> This guide describes the approved design and the procedures you will follow once the
> mode ships. Every section that depends on unfinished work is marked **Planned**. This
> guide makes no release claims; the release notes will record what actually shipped
> and which checks it passed.

Contents:

1. [What changes and what does not](#what-changes-and-what-does-not)
2. [Who is who](#who-is-who)
3. [Turning the mode on](#turning-the-mode-on)
4. [Safe transport](#safe-transport)
5. [Turning the mode off and recovering access](#turning-the-mode-off-and-recovering-access)
6. [Managing people](#managing-people)
7. [Named access and public links](#named-access-and-public-links)
8. [Limits of the design](#limits-of-the-design)
9. [Verification procedures](#verification-procedures)

## What changes and what does not

Multi-user mode is an optional sign-in layer. It is **off by default**, and with it off
Refact behaves exactly as it does today: no sign-in form, no session cookie, no new
`401` responses.

With it on, people sign in with a username and password, admins choose which chats and
tasks each person can open, messages show who wrote them, and the model sees the
author's username. Owners and admins can also create public read-only links to a single
message, chat or published App.

| Capability | Status |
| --- | --- |
| Turning the mode on and off from the Users page | Planned |
| `refact multi-user` and `refact users` commands | Planned |
| Sign-in, invite and password-reset forms served by the standalone engine | Planned |
| Roles and admin-only areas enforced by the engine | Planned |
| Named access to chats and tasks | Planned |
| Author names on messages and in what the model reads | Planned |
| Public read-only links to a message, a chat or a published App | Planned |
| The same feature behind `refact daemon`, with IDE panels acting as the owner | Planned |

## Who is who

**Planned.** Every request is resolved once to one caller, and every later check uses
that result.

| Caller | How Refact recognises it | What it may do |
| --- | --- | --- |
| **Owner** | The host machine itself: a browser on the host at `localhost`, a VS Code or JetBrains panel, the daemon token, or the daemon's shared password. The owner never signs in. | Everything, including host-level operations: engine update, runtime selection, bind address and shutdown. |
| **Admin** | A signed-in account with the admin role. | Everything inside projects, plus the Users page, roles, invites, reset links, named access and public links. Not host-level operations. |
| **User** | A signed-in account with the user role. | Only the chats and tasks they started or were given, and the areas listed in [What a user cannot reach](#what-a-user-cannot-reach). |
| **Public link visitor** | Anyone holding a public link. No sign-in and no account. | Read the one message, chat or published App the link points to. Nothing else. |

When the mode is turned on, the owner creates the first admin account. That account is
the owner's account: it is always an admin, and messages sent from the host (IDE panels
and `localhost`) are signed with it.

With the mode on, a request is resolved in this order, the same in both runtimes:

1. The daemon token or the daemon's existing shared password: owner. This applies to the
   daemon only and keeps the command line and automation working.
2. A loopback caller whose `Origin` is absent, a loopback address or a recognised IDE
   webview, and whose request carries no forwarding header (`Forwarded`,
   `X-Forwarded-*` or `X-Real-IP`): owner.
3. A valid `refact_session` cookie: that account.
4. Anything else is not signed in. API calls get a JSON `401` with no
   `WWW-Authenticate` header, so the browser never shows its own password prompt. The UI
   page and its static files still load, so the sign-in form can appear.

A valid session cookie never outranks rule 2: any browser on the host itself is the
owner, even after someone signs in there. Public link visitors are not resolved by these
rules; their links are served on separate read-only routes.

### What a user cannot reach

**Planned.** Every API route and event-bus topic has a class. Anything without a class is
refused for users, so a route added later is closed until someone classifies it.

| Area | For a user |
| --- | --- |
| Model and mode catalogs, tool list, voice | Allowed |
| A chat or task | Allowed only when they may open it ([Named access](#named-access)) |
| Chat list, task list, activity and notification lists | Their own filtered copy |
| Knowledge and Code Intelligence | Read only |
| File and Git panels | Allowed, except paths under `.refact/` |
| Settings, providers, integrations, MCP, marketplaces, privacy, scheduler, raw trajectory files, Users, access | Refused |
| Terminal and direct command execution | Refused |

Two chat commands that insert arbitrary messages, `deliver_messages` and
`restore_messages`, are refused for users. The activity, attention, worktrees,
organization, metrics and review panels are admin-only in the first version and hidden
for users until each is filtered per person.

The UI hides what a user cannot use, but the engine refuses it regardless of the UI.

## Turning the mode on

**Planned.** Turning the mode on is always a deliberate step by the owner.

Before you start:

- Read [Safe transport](#safe-transport) and decide how people will reach Refact.
- Read [Limits of the design](#limits-of-the-design). The mode keeps honest people in their
  own chats; it does not contain a determined user.
- Use a machine where you are the owner: you need a browser on the host, an IDE panel, or
  the daemon token.

The on/off state lives in a shared account file, `multiuser.json`, which is planned to sit
in the Refact config directory next to `daemon.yaml`. The standalone engine, the daemon
and the command line all read it live, so switching needs no restart. The file is
written atomically under a lock with owner-only permissions. It holds password hashes and
hashes of session and link codes, never the plain values.

Until per-person access to chats and tasks is delivered, the switch is shown only when
the engine runs with `--experimental`. Do not turn the mode on for real people in that
state: they could still see every chat.

### Standalone engine

A standalone engine (`refact` with no arguments, or `refact-lsp`) serves the UI and the
API itself.

1. On the host, open `http://localhost:<port>`. You are the owner.
2. Open **Users** from the menu and turn on **Multi-user mode**.
3. In **Create your admin account**, choose a username and a password of at least 8
   characters. The mode turns on and this browser is signed in as the first admin.
4. Invite people from the Users page ([Managing people](#managing-people)).

Alternatively, run `refact multi-user on` on the host. The command prompts for the first
admin's password; it never takes a password as a command-line argument.
`refact multi-user status` shows whether the mode is on.

A standalone engine started with `--http-host 0.0.0.0` checks nobody while the mode is
off; it only logs a warning. Do not expose a standalone engine on a network you do not
trust unless the mode is on.

### Daemon

`refact daemon` is what the IDE plugins start. It binds to `127.0.0.1` by default and
serves one engine per project under `/p/<project>/`.

With the mode on, the daemon:

- stops sending the browser's Basic password prompt and serves the UI page and static
  files publicly, so the sign-in form can load;
- always creates its daemon token;
- accepts the mode as authentication for a non-loopback `bind`;
- lets a user open only the projects where an admin gave them access;
- keeps the daemon dashboard and `/daemon/v1/*` for the owner and admins, apart from
  status and the sign-in routes, because the dashboard shows chat titles across
  projects.

The daemon token and the shared password from `daemon.yaml` keep working, and whoever
holds them is the owner. IDE panels need no change and never sign in.

### Docker

The Docker image listens on `0.0.0.0` and requires `REFACT_DAEMON_TOKEN` for that bind.
Whoever holds the token is the owner and can turn the mode on from the UI.

## Safe transport

Refact does not terminate TLS. Keep these points in mind before people sign in over a
network. The cookie, same-origin and forwarding-header rules arrive with the mode
(**Planned**); the points about plain HTTP, SSH tunnels and IDE links apply today.

- **Plain HTTP is readable on the network.** Passwords and session cookies cross it
  unencrypted, and browsers label the page "Not secure". Use plain HTTP only on a network
  you trust, or put a TLS reverse proxy in front.
- **The session cookie** is `refact_session`: `HttpOnly`, `SameSite=Strict`, `Path=/`,
  valid for ten years. Over plain HTTP it is sent without `Secure`. Refact never trusts
  forwarded headers to decide that a connection was encrypted.
- **State changes must be same-origin.** A cookie-authenticated request that changes
  something is refused when it comes from another site.
- **A reverse proxy on the host must add a forwarding header.** Refact treats a loopback
  request with no forwarding header as the owner. Configure the proxy to add
  `X-Forwarded-For` or `Forwarded` to every request; otherwise every visitor arriving
  through it is the owner.
- **Planned:** the exact reverse-proxy contract, including which headers Refact reads and
  how the cookie gets `Secure` behind a TLS proxy, is not settled. Check the release
  notes before relying on a proxy setup.
- **An SSH tunnel is the owner.** Refact cannot tell a tunnelled browser from a local one.
  Give tunnel access only to people you would trust with the host.
- **Do not share IDE "open in browser" links.** Today the VS Code plugin adds the daemon
  token to that link as `?daemon_token=...`, and anyone holding it is the owner.

## Turning the mode off and recovering access

**Planned.**

- An owner or admin turns the mode off from the Users page, or the owner runs
  `refact multi-user off` on the host. Accounts and named access are kept, so turning it
  on again restores them.
- With the mode off, every request Refact admits today is treated as the owner, exactly
  as now. On a standalone engine bound to a network address that means no check at all.
- The daemon refuses to turn the mode off while it listens on a network address and has
  no other credential (daemon token or shared password), because it would be left with
  no check.
- **If every admin is locked out,** open `http://localhost:<port>` on the host, which is
  the owner, or run `refact multi-user off` there. The command edits the account file
  under its lock, so it works whether or not Refact is running.

## Managing people

**Planned.** Owners and admins manage people from the Users page, or the owner uses the
command line on the host.

| Task | How |
| --- | --- |
| Add someone | Create an invite link with a role, a number of uses, an expiry and the chats and tasks they start with. Opening it lets the recipient choose a username and password and signs them in. |
| Change a role | Change it on the Users page. You cannot change your own role, and the owner's account is always an admin. |
| Reset a password | Choose **Create password reset link…** for the person and give them the link; it expires after 24 hours. Setting a new password signs that account out of every browser. |
| Sign someone out of every browser | Use the per-person sign-out action on the Users page. Their open browsers lose access within seconds. |
| Remove someone | Choose **Remove** for the person and confirm. Their sessions end and their open views close. |
| List or remove from the host | `refact users list`, `refact users reset-password <name>`, `refact users remove <name>`. |

Usernames are 2 to 32 letters, digits, dots, dashes or underscores, start with a letter
or digit and are unique ignoring case. Names that look like a chat's small name (such as
`fern-27`) and the reserved words `owner`, `parent`, `peer`, `agent`, `system` and
`refact` are refused, so people, agents and message headers stay distinguishable.

A sign-in session does not expire on its own. It ends on sign-out, when an admin signs
that person out of every browser, on a password reset or when the account is removed.

## Named access and public links

**Planned.** There are two separate ways to let someone see a chat. Choose deliberately:
they grant different things and are revoked differently.

| | Named access | Public link |
| --- | --- | --- |
| Who gets in | One signed-in account | Anyone holding the URL, with no sign-in |
| What it covers | A chat (with its subagents, branches and handoffs) or a task (with its planner and card chats), or "Everything" in a project | Exactly one message, one chat or one published App |
| What they can do | Read and post, like any participant | Read only |
| Updates | Live | Message or chat: a snapshot by default, live only when the sharer chooses it. App: view only |
| Given by | An owner or admin, through the access sheet, the Share control or an invite | An owner or admin, from the **Public link** dialog |
| Taken back by | Removing the grant or the account | Revoking the link |

### Named access

- One grant covers a whole chat tree: a subagent, branch or handoff follows its root
  chat, and planner and card-agent chats follow their task.
- A user can always open what they started. Admins and the owner can open everything.
- Chats created before the mode was turned on have no recorded starter and are visible
  to admins only until someone shares them.
- Removing a grant closes that chat or task in the person's open browser without a
  reload.
- Everyone who can open a chat can post in it. There are no read-only members.

### Public links

- **Planned.** A public link is a bearer secret. Treat it like a password: anyone who has
  the URL can read what it points to, until you revoke it.
- A message link shows that one message and nothing around it: not the rest of the chat,
  its attachments or its tools, and it never gives the visitor chat membership.
- A chat link shows that chat read-only.
- An App link opens one published App read-only, even for a signed-in viewer: no App
  actions, no saved changes, no drafts or other Apps, and never the sharer's
  permissions.
- Choosing **Live** for a message or chat means later edits, and for a chat new replies,
  become visible to everyone with the link.
- Revoking stops the link and any live view it has open. Copies of content people already
  saved cannot be taken back.
- A public link never works as a sign-in credential for the normal API.

## Limits of the design

These follow from decisions already made and apply once the mode ships. They are listed
so nobody is surprised.

1. **Agents are not confined.** Agents run with the host account's rights and keep full
   access to every chat, by design. A user can ask an agent to read another chat's files,
   the project's access grants or the daemon token, and the agent can. The access rules cover the UI
   and the API only. Give an account only to people you would trust with what the host
   account can read.
2. **Plain HTTP is not private** ([Safe transport](#safe-transport)).
3. **Anyone at `localhost` on the host is the owner,** including through an SSH tunnel.
4. **Names in brackets can be typed.** The model sees each message prefixed with
   `[username]`, but anyone in a chat can type `[olga] ...` in their own message text.
5. **A standalone engine with the mode off stays open,** exactly as today.
6. **Some panels are admin-only in the first version** until each one is filtered per
   person.
7. **A user's chat list refreshes slightly later than an admin's,** because it is rebuilt
   as a snapshot.
8. **Everyone who can open a chat can post in it.** Only public links are read-only.

Out of scope: single sign-on, OAuth or LDAP; per-user provider keys, quotas, privacy zones
or usage accounting; an audit log; TLS inside Refact; confining agents or tools per user;
IDE plugins connecting to Refact on another machine.

## Verification procedures

**Planned.** Run these on a disposable trial instance with made-up accounts: a separate OS
user, virtual machine or container, so the trial account file and grants never touch
your real configuration. Never trial the mode on an instance other people rely on.

Record each check as passed, failed or not run, with the browser or IDE version and what
you observed. A check you could not run is not a pass.

### Automated checks

In the checkout being verified, run each group from the directory named in its comment:

```bash
# refact-agent/engine
cargo fmt --check
cargo check --workspace --profile ci-test
RUST_MIN_STACK=67108864 cargo test --workspace --profile ci-test --lib
RUST_MIN_STACK=67108864 cargo test --workspace --profile ci-test --test '*'
cargo test --workspace --profile ci-test --doc

# refact-agent/gui
npm run test && npm run format:check && npm run types && npm run lint && npm run build
npm run lint:css && npm run lint:boundaries && npm run build-storybook
```

See [Rust testing guidance](rust-test-policy.md) for how to report these runs.

### Mode off

1. Start a fresh instance without turning the mode on.
2. Open the UI from the host and, if it is bound to a network address, from another
   machine. Both behave exactly as before: no sign-in form and no `refact_session`
   cookie in the browser's storage.
3. On the daemon, the existing daemon token and shared password still work.

### Sign-in and password managers

Repeat in Chrome, Firefox and Safari, over plain HTTP from another machine:

1. Open the UI. The sign-in form appears, showing the host name.
2. Submit a wrong password. The form shows one generic "Wrong username or password."
   message, the same for an unknown username.
3. Sign in correctly. The browser offers to save the password. Save it.
4. Reload. You are still signed in.
5. Sign out, then open the form again. The browser offers the saved username and
   password.
6. Open a single-use invite link in a private window and create the account. You are
   signed in. Note whether the browser offers to save the new password. Open the same
   link again: it is refused.
7. Open a reset link and set a new password. Note whether the browser offers to update
   the saved password. The account's other browsers are signed out.

### Roles and named access

1. As a user, call an admin-only route directly, for example the providers list: the
   response is `403`.
2. Sign in as two different users in two different browsers. Share one chat with both.
   Each sees the other's messages live, with name and avatar.
3. Open a chat that is not shared with the user by pasting its link. The UI shows the
   locked state.
4. Remove the grant while the chat is open in the user's browser. The chat closes without
   a reload.
5. On the host, open `http://localhost:<port>`. No sign-in is needed.

### Public link views

1. Create a message link, a chat link and an App link. Open each in a private window
   without signing in.
2. The message link shows only that message. The chat link is read-only. The App link
   offers no actions and saves nothing.
3. Change the message or chat. A snapshot link does not change; a live link does.
4. Revoke each link. Reloading shows a generic denied page, and an open live view stops
   updating.
5. Confirm that a signed-in user who opens a link gets nothing beyond the link, and
   that their normal access elsewhere is unchanged.

### IDE panels

With the mode on under `refact daemon`, bound to a network address:

1. Open the Refact panel in VS Code on the host. It works with no sign-in, as the owner.
2. Repeat in JetBrains.
3. Send a message from each panel. It is signed with the owner's account.
4. From another machine, the same daemon shows the sign-in form.
