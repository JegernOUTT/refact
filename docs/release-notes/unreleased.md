# Refact — unreleased

## Highlights

- **Optional sign-in for trusted teams.** Owners and admins can invite people, manage
  accounts and choose which project chats and tasks each person can open. Multi-user
  mode is off by default. Anyone who can open the project while it is off can set up
  the first admin or re-enable accounts. Passwords must be nonempty. Multi-user mode
  does not confine agents or tools to a user account.
- **Shared conversations.** User bubbles show the sender and a color based on their
  nickname. New signed messages carry the same name into model requests; existing
  conversations keep their original history.
- **Terminal tabs.** Signed-in admins and the owner can view and control project
  terminals. Give admin access only to people you trust with shell access.
- **Read-only links.** Share one message or chat as a snapshot or live view, or share a
  static view of a published App. Shared messages keep their chat layout, Markdown
  and code formatting. Anyone with the link can read it until it is revoked.
- **Agent conversations.** Assignments, questions, replies and results identify the
  participating agents in the transcript, including when multi-user mode is off.
  Agent bubbles have a green edge. Use **Show more** to read a long message.
- **Refact in JetBrains Air, Zed and Xcode.** `refact acp` makes Refact an agent in editors that support the
  Agent Client Protocol. The chats are ordinary Refact chats, so you can continue them in Refact's own UI and back.
  The JetBrains plugin adds Refact to Air with one click. See [the guide](../acp.md).
- **Opening a chat from the IDE.** "Open Chat" in a notification now opens the right chat, even if the panel is still
  starting, has not loaded that chat or belongs to another project window. **Open Refact Chat by Link** is new in
  JetBrains IDEs.

See the [operator guide](../multiuser.md) for setup, host trust and network precautions.

## Behaviour changes

- **Chats in a worktree.** Configured commands, services and scheduled commands of such a chat run in its worktree.
  Before, they ran in the main checkout. Isolated jobs and automations cannot be created there.
- **Worktrees that started from a commit.** They have no branch to go back to by default, so merging one needs a target
  branch.
- **Child agents.** When a child agent needs your approval, the question says which agent wants to run what, and where.
  It stays open when you stop the parent chat, because the child goes on. It disappears when nobody waits for the answer
  any more.

## Fixes

- `@file`, `@tree` and the other @-commands were ignored in the first message of an agent chat. They work again, and the
  chat says what could not be attached.
- Reminders reach chats in a worktree.
- A chat in a worktree works with the files there, even if your IDE has the same files of the main checkout open.
- If a project is a subfolder of its repository, its privacy rules and skills apply in Refact's worktrees, too, the code
  tools find the right files there, and landing on a protected branch runs the repository's required checks.
- The web UI no longer drops code that contains a `style` attribute from code blocks and diffs, and it shows the whole
  command before you confirm it.
- If you pressed Stop just before a command started, the chat could stay busy or ask about a command that was already
  cancelled. If you stopped the very first reply, your next message could stay unanswered. Both are fixed.
- Refact could refuse to delete a chat that was idle, had failed or was only asking you something. It deletes them now.
  A chat that cannot be deleted keeps its background work.
- Some commands of child agents were refused even if you approved them: in Design mode, or if a script of the main agent
  asked you. Your approval counts now, and the script's question shows the command instead of an id.
- A chat can be copied even if it ends in the middle of a tool call, or if its worktree is gone.
