# Multi-user mode: operator guide

> **Unreleased.** This guide describes this checkout. Keep trials on an isolated host
> with disposable accounts. Multi-user mode controls access to the UI and API. It does
> not sandbox agents. [Native HTTPS](https.md) is on locally by default. LAN access
> and multi-user mode are separate choices.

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

Multi-user mode is an optional sign-in layer, **off by default**. With it
off, existing access checks stay in place. The mode adds no sign-in form, session
cookie or new `401` responses.

With it on, people sign in with a username and password, admins choose which chats and
tasks each person can open, messages show who wrote them, and the model sees the
author's username. Owners and admins can also create public read-only links to a single
message, chat or published App.

Use the standalone engine for a single project or open a project under
`/p/<project>/` on the daemon. Use the project's **Users** page to manage access.
The accounts are shared across runtimes using the same configuration, while each
project has its own grants. Account setup and project sharing require a single
configured workspace root. Do not share a workspace URL carrying a daemon token.

## Who is who

Every request is resolved once to one caller, and every later check uses
that result.

| Caller | How Refact recognises it | What it may do |
| --- | --- | --- |
| **Owner** | Direct local browser or IDE, paired HTTPS browser, daemon token or configured shared password, or standalone HTTPS owner password. Separate from account sign-in. | Full host access, including tools, engine updates, runtime selection and shutdown. Network access settings and pairing require the local owner. |
| **Admin** | A signed-in account with the admin role. | Project administration, terminal tabs, the project browser, the Users page, roles, invites, reset links, named access and public links. Not host-level controls such as engine updates or shutdown. |
| **User** | A signed-in account with the user role. | Only the [operations allowed for users](#what-a-user-cannot-reach), under the conditions listed there. For chats and tasks, they must also have started them or been granted access. |
| **Public link visitor** | Anyone holding a public link. No sign-in and no account. | Read the one message, chat or published App the link points to. Nothing else. |

The first admin account is the account used to sign messages from the host (IDE
panels and `localhost`). It is always an admin. Signing in to that account from another
machine gives you admin rights, not host-level controls.

**Give admin access only to people you trust with a shell on the engine machine.**
In the browser, admins and the owner can open a terminal, read running process
output, send input to interactive sessions and stop processes. Sharing a chat with
an ordinary user does not share its terminal tabs.

The **Browser** button opens the project browser beside the current chat. The
owner and signed-in admins share its tabs, site sessions, history and downloads.
For signed-in admins, the pane stays local to their view and is not added to
shared layouts. Sharing a chat or publishing a link does not grant browser access.

With the mode on, a request is resolved in this order, the same in both runtimes:

1. A valid daemon token or shared password, standalone HTTPS owner password, or
   paired browser over direct HTTPS: owner. These credentials are independent of
   accounts. Pairing with the daemon grants ownership across all its projects.
2. A direct loopback caller using a loopback origin or a recognised IDE webview,
   with no forwarding header (`Forwarded`, `X-Forwarded-*` or `X-Real-IP`): owner.
   When a request omits `Origin`, Refact checks `Host` if present.
3. A valid `refact_session` cookie: that account.
4. Anything else is not signed in. Protected API calls normally get a JSON `401`
   without a browser password prompt. The UI page and static files still load so the
   sign-in form can appear.

An account cookie never outranks owner access. Use an unpaired profile without cached
owner credentials to sign in as a member. A custom hostname does not grant local owner
access even if it resolves to loopback. Public links use separate read-only routes.

### What a user cannot reach

Every API route and event-bus topic has a class. Anything without a class is
refused for users, so a route added later is closed until someone classifies it.

| Area | For a user |
| --- | --- |
| Model and mode catalogs, tool list, voice transcription | Allowed (Voice Calls require a host owner) |
| A chat or task | Allowed only when they may open it ([Named access](#named-access)) |
| Chat list, task list, activity and notification lists | Their own filtered copy |
| Published project Apps | Open and interact in a sandbox. State stays in the current view. No drafts, saved host state, live sources, host actions, or App management. |
| Knowledge and Code Intelligence | Read only |
| File and Git panels | Allowed, except paths under `.refact/` |
| Settings, providers, integrations, MCP, marketplaces, privacy, scheduler, raw trajectory files, Users, access | Refused |
| Terminal, direct command execution and the project browser | Refused |

Two chat commands that insert arbitrary messages, `deliver_messages` and
`restore_messages`, are refused for users. The activity, attention, worktrees,
organization, metrics and review panels are admin-only in this design and hidden
for users until each is filtered per person.

The UI hides what a user cannot use, but the engine refuses it regardless of the UI.

## Turning the mode on

While the mode is off, **anyone who can open the project workspace in a browser
can create the first admin** or turn existing accounts back on. Setup is not
limited to `localhost`. Keep access restricted to trusted people during setup.

Before you start:

- Read [Safe transport](#safe-transport) and decide how people will reach Refact.
- Keep Refact off untrusted networks, even with the mode on.
- Read [Limits of the design](#limits-of-the-design). The mode keeps honest people in their
  own chats; it does not contain a determined user.
- Use the project in a browser, not an IDE panel or the daemon dashboard.

The on/off state lives in `multiuser.json` next to `daemon.yaml` in the Refact
config directory (or in `REFACT_DAEMON_DIR` when overridden). The standalone engine, the daemon
and the command line all read it live, so switching needs no restart. The file is
written atomically under a lock with owner-only permissions. It holds password hashes and
hashes of session and link codes, never the plain values.

### Standalone engine

A standalone engine (`refact` with no arguments, or `refact-lsp --http-port 8001`)
serves the UI and API itself. Keep it local during setup. An existing LAN `bind` or
`--http-host 0.0.0.0` exposes **HTTPS**, not the local HTTP port.

1. On the host, open the workspace at the **Local HTTP** URL from `refact https status`.
2. Open **Menu → Users** and turn on **Multi-user mode**.
3. In **Create your admin account**, choose a [username](#managing-people) and a
   nonempty password. The mode turns on and this browser signs in as the first admin.
4. For LAN users, follow [Safe transport](#safe-transport), then invite people from
   the Users page ([Managing people](#managing-people)).

For first setup from the command line, use
`refact multi-user on --admin <name> --password-stdin`. Supply the
password as a single UTF-8 line from a private pipe or protected file, never as an
argument. The command refuses a terminal as password input. Check the mode with
`refact multi-user status`. To restore previously configured accounts, use the **Users**
switch in any admitted project browser or `refact multi-user on` without either
setup option. Turning accounts back on does not create a new session or replace
the original admin. Sign in if prompted.

### Daemon

`refact daemon` is what the IDE plugins start. It binds to `127.0.0.1` by default and
serves one engine per project under `/p/<project>/`. Open that project URL for
**Menu → Users**. Existing daemon access requirements still apply while the mode is off.
If the project allows setup but the daemon refuses the workspace stream at a custom
hostname, Refact opens **Users** alone. Turn on the mode there to continue.

With the mode on, the daemon:

- serves the UI page and static files publicly so the sign-in form can load;
- accepts account sign-in over LAN HTTPS without a shared owner password;
- shows members a project picker limited to projects where they have a grant or own work;
- keeps the daemon dashboard and `/daemon/v1/*` for the owner and admins, apart from
  status and the sign-in routes, because the dashboard shows chat titles across
  projects. Only the owner can add or forget a project, attach engines, change runtime
  settings, update the daemon or shut it down. Admins can manage existing project workers.

Paired browsers and valid daemon credentials still grant owner access. IDE panels
need no change and never sign in.

### Docker

The Docker entrypoint writes `daemon.yaml` with `bind: 0.0.0.0` by default and requires
`REFACT_DAEMON_TOKEN` for that bind. Protect it as an owner credential. Publishing
`8488` alone does not expose the UI: HTTP is loopback-only, and the entrypoint does
not set a fixed HTTPS port. Plan the TLS port mapping and hostname resolution first.

## Safe transport

1. [Enable LAN HTTPS](https.md) on the host. Verify and trust the public CA on each
   client. Use the advertised `.local` name and port. Disabling HTTPS never opens LAN HTTP.
2. Open the project at its LAN HTTPS address to create **account invites** in **Users**.
   Invite and reset links use the current browser address, so `localhost` won't work
   for others. Never send a pairing QR code or link instead. **Pairing grants full
   owner access, including tools**, even with multi-user mode on. Revoke paired
   browsers in **Network access**. Signing out of an account is not enough.
3. For owner password sign-in instead of the account form, open `/?owner` at the
   HTTPS root. The daemon needs configured Basic credentials for this. Remote Voice
   Calls require an owner using direct, trusted HTTPS.

Encryption protects traffic, not the host: [agents still run with the host account's rights](#limits-of-the-design).

- **Keep plain HTTP local.** A proxy exposing it to the network can leak passwords
  and session cookies. TLS is not a substitute for network isolation.
- **The session cookie** is `refact_session`: `HttpOnly`, `SameSite=Strict`, `Path=/`,
  valid for ten years. Native HTTPS sets `Secure`, including on cookies from a proxied
  worker. Plain HTTP does not. Refact never trusts
  forwarded headers to decide that a connection was encrypted.
- **State changes must be same-origin.** A cookie-authenticated request that changes
  something is refused when it comes from another site.
- **A reverse proxy on the host must add a forwarding header.** Preserve `Host` and
  add `X-Forwarded-For` or `Forwarded` to every request. Without that header a
  request through a loopback address can be treated as the owner.
- **Do not assume HTTPS proxy compatibility.** Native forms and account requests
  validate the origin against the transport seen by the server. A proxy that terminates
  TLS may cause these checks to fail. Forwarded headers do not opt a request into secure
  cookie handling. Do not remove the forwarding header to make the form work.
- **An SSH tunnel is the owner.** Refact cannot tell a tunnelled browser from a local one.
  Give tunnel access only to people you would trust with the host.
- **Do not share IDE "open in browser" links.** A VS Code link containing the daemon
  token as `?daemon_token=...` gives anyone holding it owner access.

## Turning the mode off and recovering access

With the mode off, admitted workspace clients have owner access. Standalone loopback
HTTP has no account check. Remote HTTPS access still needs owner credentials or an
approved pairing. Turning off accounts does not revoke either.

**Before turning the mode off, even for lockout recovery, isolate every standalone
engine that shares the account file.** Include engines bound only to loopback if a
proxy or tunnel makes them reachable remotely. Stop each engine or restrict it to
loopback and block access through all proxies and tunnels. Verify that remote clients
cannot reach it. Keep it isolated while the mode is off, including after a restart.

On a LAN bind the daemon refuses to turn the mode off without a configured daemon
token or shared password. Pairing does not satisfy this guard. Return to local access
with `refact https enable --local-only --daemon` first. The guard does not protect
standalone engines.

- **Normal use:** After isolation, an owner or admin can turn the mode off from the
  Users page, or the owner can run `refact multi-user off` on the host.
  Accounts and named access are kept. Revoke unwanted public links and sign out
  unwanted sessions before disabling: retained access can resume when the mode returns.
- **If every admin is locked out,** open `http://localhost:<port>` on the host as the
  owner to recover access without turning the mode off. If you must disable it, first
  complete the isolation steps above, then run `refact multi-user off` on the host.
  The command edits the account file under its lock, whether or not Refact is running.

## Managing people

Owners and admins manage people from the Users page, or the owner uses the
command line on the host.

| Task | How |
| --- | --- |
| Add someone | Create an invite link with a role, a number of uses, an expiry and the chats and tasks they start with. Opening it lets the recipient choose a username and password and signs them in. |
| Change a role | Change it on the Users page. You cannot change your own role, and the owner's account is always an admin. |
| Reset a password | Choose **Create password reset link…** for the person and give them the link; it expires after 24 hours. Setting a new password signs that account out of every browser. |
| Sign someone out of every browser | Use the per-person sign-out action on the Users page. Their open browsers lose access within seconds. |
| Remove someone | Choose **Remove** for the person and confirm. Their sessions end and their open views close. |
| List or remove from the host | `refact users list`, `refact users reset-password <name> --password-stdin`, `refact users remove <name>`. |

Passwords must not be empty. There are no other length or character requirements
beyond the form or CLI input limits. Spaces count and are not trimmed.

Usernames are 2 to 32 ASCII letters, digits, dots, dashes or underscores, start with a
letter or digit and are unique ignoring case. Names that look like a chat's small name (such as
`fern-27`) and the reserved words `owner`, `parent`, `peer`, `agent`, `system` and
`refact` are refused, so people, agents and message headers stay distinguishable.

A sign-in session does not expire on its own. It ends on sign-out, when an admin signs
that person out of every browser, on a password reset or when the account is removed.

## Named access and public links

There are two separate ways to let someone see a chat. Choose deliberately:
they grant different things and are revoked differently.

| | Named access | Public link |
| --- | --- | --- |
| Who gets in | One signed-in account | Anyone holding the URL, with no sign-in |
| What it covers | A chat (with its subagents, branches and handoffs) or a task (with its planner and card chats), or "Everything" in a project | Exactly one message, one chat or one published App |
| What they can do | Read and post, subject to [role restrictions](#what-a-user-cannot-reach) | Read only |
| Updates | Live | Message or chat: a snapshot by default, live only when the sharer chooses it. App: view only |
| Given by | An owner or admin, through the access sheet, the Share control or an invite | An owner or admin, from the **Public link** dialog |
| Taken back by | Removing the grant or the account | Revoking the link |

### Named access

- One grant covers a whole chat tree: a subagent, branch or handoff follows its root
  chat, and planner and card-agent chats follow their task.
- A user can always open what they started. Admins and the owner can open everything.
- **Everything** covers current and future chats and tasks in this project, including
  work from before multi-user mode. It never includes another project’s history.
- Older **Everything** grants and unused invites are now labeled **With a recorded
  creator**. They still exclude items without a recorded creator. To include those,
  open **Users → Manage access**, select **Everything** and save. To share only
  specific items, choose **Selected chats and tasks**. Saving replaces the old grant.
- Publishing an App makes its interface available to all project members, even those
  with an empty selection. Keep private data out of the published UI and its assets.
  Members can interact with the App locally, but cannot read or update the host’s
  saved state, use its connectors, or run privileged actions.
- Removing a grant closes that chat or task in the person's open browser without a
  reload.
- Everyone who can open a chat can post in it. There are no read-only members.
- A grant, even "Everything", does not enable operations refused for that person's role.
  An empty selection lets a member start new work without opening existing chats or tasks.
  Each project stores its named grants in `.refact/access.json`.

### Personal and named workspaces

**Default** is private to one account in one project. Its saved layout follows you
across browsers. The host and the first admin use the same account; other admins
and people with **Everything** access do not see that layout. There is no link
for Default. A chat or file address opens that item, not the whole layout.
Unsent drafts, chat artifacts and the rail's open state stay local.

To share a layout, choose **Workspaces → Save layout as…** and name the copy.
The copy is a separate workspace. People who already have the required access
can see and edit it, even before you send them its link. Copying a workspace
link grants no access. Changes to the copy do not rearrange Default.

On upgrade, the old project-wide Default stays with its recorded creator. A
Default without an account stays with the single-user host while the mode is off.
Other accounts start with their own layout. The project catalog upgrades on the
next successful write; older engines cannot read the new format.

### Public links

- A public link is a bearer secret. Treat it like a password: anyone who has
  the URL can read what it points to, until you revoke it.
- A message link shows that one message and nothing around it: not the rest of the chat,
  its attachments or its tools, and it never gives the visitor chat membership.
- A chat link shows a read-only transcript of that chat. A snapshot is a separate
  copy: editing or deleting the original does not withdraw it. Revoke it explicitly.
  Owners and admins can list and revoke links from **Users** even after the original
  message, chat or App is gone. The full link is available only when created.
- An App link opens one published App read-only, even for a signed-in viewer: no App
  actions, no saved changes, no drafts or other Apps, and never the sharer's
  permissions. Only supported static HTML up to 256 KiB can be shared. Publishing a new
  revision does not change an existing link.
- Chat views include the most recent visible user and assistant messages, up to 256
  messages and 256 KiB of text. They do not include tool output or hidden context.
  Message and chat links use the chat layout and Markdown formatting. Links and
  images are displayed as text; interactive previews are shown as code.
  Reading a saved transcript for a link requires a file no larger than 32 MiB.
- Link records and snapshot contents live in a project-specific database under
  `public-links/` in the engine configuration directory, not in the project checkout.
  Protect that directory and its backups like the original conversations.
- Choosing **Live** for a message or chat means later edits, and for a chat new replies,
  become visible to everyone with the link.
- Revoking stops the link and any live view it has open. Copies of content people already
  saved cannot be taken back.
- A public link never works as a sign-in credential for the normal API.

## Limits of the design

These limits apply even when the access checks work as designed.

1. **Agents are not confined.** Agents run with the host account's rights and keep full
   access to every chat, by design. A user can ask an agent to read another chat's files,
   the project's access grants or the daemon token, and the agent can. The access rules cover the UI
   and the API only. Give an account only to people you would trust with what the host
   account can read.
2. **Plain HTTP is not private** ([Safe transport](#safe-transport)).
3. **Anyone at `localhost` on the host is the owner,** including through an SSH tunnel.
4. **Names in brackets can be typed.** The model sees each message prefixed with
   `[username]`, but anyone in a chat can type `[olga] ...` in their own message text.
5. **Loopback HTTP can still be exposed through proxies and tunnels.**
   [Isolate it before disabling the mode](#turning-the-mode-off-and-recovering-access).
6. **Some panels are admin-only** until each one is filtered per person.
7. **A user's chat list refreshes slightly later than an admin's,** because it is rebuilt
   as a snapshot.
8. **Everyone who can open a chat can post in it.** Only public links are read-only.

Out of scope: single sign-on, OAuth or LDAP; per-user provider keys, quotas, privacy zones
or usage accounting; an audit log; confining agents or tools per user;
IDE plugins connecting to Refact on another machine.

## Verification procedures

Run these on a disposable trial instance with made-up accounts: a separate OS
user, virtual machine or container, so the trial account file and grants never touch
your real configuration. Never trial the mode on an instance other people rely on.
Keep all network checks on an isolated, trusted test network with only the trial
machines. Do not expose the trial instance to other clients.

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

The browser suite needs local Chromium for Playwright and Python with `aiohttp` and
`pytest-asyncio`. Build
from the same checkout, without `REFACT_SKIP_GUI_BUILD`, then pin both outputs. On
Linux with the default Cargo target directory, run from the repository root:

```bash
(cd refact-agent/engine && cargo build --locked --profile ci-test -p refact-app --bin refact-lsp --bin refact)
cd refact-agent/gui
export REFACT_TEST_BINARY="$PWD/../engine/target/ci-test/refact-lsp"
export REFACT_TEST_DAEMON="$PWD/../engine/target/ci-test/refact"
export REFACT_TEST_DAEMON_SHA256="$(sha256sum "$REFACT_TEST_DAEMON" | cut -d' ' -f1)"
export REFACT_TEST_BINARY_SHA256="$(sha256sum "$REFACT_TEST_BINARY" | cut -d' ' -f1)"
export REFACT_TEST_GUI_SHA256="$(sha256sum dist/chat/index.umd.cjs | cut -d' ' -f1)"
node_modules/.bin/playwright test -c playwright.multiuser.config.ts
```

Each test starts its own loopback engine, temporary project and local model fixture.
The suite checks the served bundle and executable hashes before opening a workspace.
It does not replace the password-manager, network or IDE checks below.

### Mode off

1. Start a fresh instance without turning the mode on. Do not disable a running instance
   for this check.
2. Open the UI directly on the host. It should show no account sign-in form and store
   no `refact_session` cookie.
3. On the isolated network, [enable LAN HTTPS and trust the public CA](https.md).
   Check that an unpaired browser without credentials cannot open the workspace.
   Pair a trial browser, confirm owner access, revoke it and retry. Check any
   configured daemon token and shared password separately.
4. From **Menu → Users** on the host, set up the first admin. Sign in as that admin
   over LAN HTTPS in an unpaired browser, then invite a member. Confirm the admin
   can manage people but the member cannot.

### Sign-in and password managers

Repeat in unpaired Chrome, Firefox and Safari profiles without cached owner credentials,
using trusted HTTPS from another machine on the isolated test network:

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
6. As a signed-in admin, open two terminals in the same chat, reload and switch tabs.
   Check that the owner also sees the running sessions, but a user with a grant to
   the chat has no terminal controls.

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

With the mode on under `refact daemon` and LAN HTTPS enabled:

1. Open the Refact panel in VS Code on the host. It works with no sign-in, as the owner.
2. Repeat in JetBrains.
3. Send a message from each panel. It is signed with the owner's account.
4. On another machine, an unpaired browser without owner credentials shows the
   daemon's sign-in form over trusted HTTPS.
