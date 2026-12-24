# Refact in JetBrains Air, Zed and Xcode

Refact can work as an agent inside editors that support the
[Agent Client Protocol](https://agentclientprotocol.com) (ACP). The editor starts `refact acp` and
shows the chat in its own agent panel. Refact still does the work, with your providers, models, modes and tools.

A session in the editor is an ordinary Refact chat. You can open it in Refact's own UI at any time, and you can
continue your existing Refact chats in the editor.

## What works where

| | JetBrains Air | Zed | Xcode |
|---|---|---|---|
| Set up with a button | Yes, in the Refact plugin | No | No |
| Set up with a command | `refact acp setup --client jetbrains` | `refact acp setup --client zed` | No |
| Set up by hand | `~/.jetbrains/acp.json` | Zed's `settings.json` | **Settings → Intelligence** |
| Works with your unsaved changes | No | Yes | No |

AI Assistant in JetBrains IDEs reads the same `acp.json`, so Refact appears there too.

In every editor you can mention a file or folder of the project in your message, as `@src/main.py`, `@src/` or
`` @`docs/read me.md` ``, and Refact reads it with the message. A folder needs the slash. If something cannot be attached,
for example because your privacy rules keep a file from the model, Refact says what and why, and answers without it.

What you see also depends on the editor. If it cannot show a form, Refact prints its questions as text, and your next
message answers them. If you send a picture instead, or write something else in Refact's own UI, the agent goes on with
that, and its question is over. Your unsaved changes are visible to Refact only in [some editors](#open-files).

## Before you start

1. Install Refact, or let the VS Code or JetBrains plugin install it. See the [README](../README.md#quickstart--install).
2. Set up a provider in Refact. The editor does not need your API keys.

You do not have to start Refact first. If its daemon is not running, `refact acp` starts it. A running daemon is used
as it is. It is never replaced or stopped. If you stop it while the editor is open, it stays stopped until you open a
session, send a prompt, or change a setting or the goal.

## JetBrains Air

There are three ways to add Refact. When you choose it for the first time, Air asks for an AI provider: click
**Agent sign-in**. Refact then uses the providers that you have set up in it.

### With the Refact plugin

1. Open **Settings → Tools → Refact.ai**.
2. In the **JetBrains Air** row, click **Add**.
3. Choose **Refact** in the list of agents in Air. If it is not there, restart the IDE.

You can also press Shift twice and run **Add Refact to JetBrains Air**.

The row shows the current state:

| Text | What to do |
|---|---|
| Refact is not in JetBrains Air | Click **Add** |
| Refact is in JetBrains Air | Nothing. **Remove** takes it out again |
| Refact is in JetBrains Air and runs from another path | Nothing, or click **Use This Refact** |
| JetBrains Air cannot start Refact, because the file does not exist | Click **Repair** |
| Another agent named Refact exists | Click **Replace…** if you do not need that agent |

The plugin uses the shared installation in `~/.refact/bin` when there is one, because the plugin's own folder is
replaced on every update. It never changes the entry unless you ask.

All JetBrains IDEs of your user account share this setting. You can add Refact from an IDE that does not have Air.

### With a command

```sh
refact acp setup --client jetbrains
```

Then choose **Refact** in the list of agents in Air. If it is not there, restart the IDE.

| Option | Effect |
|---|---|
| `--check` | Only report the state |
| `--remove` | Remove the Refact entry |
| `--replace` | Replace another agent named Refact |
| `--command <path>` | Use another `refact` program. The path must be absolute |
| `--file <path>` | Change another configuration file |
| `--json` | Print the result as JSON |

The command changes only the entry named `Refact`. Your other agents stay as they are, and so do keys that you added to
the entry, such as `env`. A new entry gives Refact the tools of the IDE (`use_idea_mcp`).

### By hand

Add this to `~/.jetbrains/acp.json` (`%USERPROFILE%\.jetbrains\acp.json` on Windows). Keep the other agents in the file.

```json
{
  "agent_servers": {
    "Refact": {
      "command": "/home/me/.refact/bin/refact",
      "args": ["acp"],
      "use_idea_mcp": true
    }
  }
}
```

- `command` must be an absolute path.
- `use_idea_mcp` gives Refact the tools of the IDE. See [Editor tools](#editor-tools).
- `use_custom_mcp` decides whether Refact gets the MCP servers that you added in the IDE. Setup leaves it out, so the
  default of the IDE applies. AI Assistant passes them unless you set it to `false`.

JetBrains describes this file in
[Add a custom ACP agent](https://www.jetbrains.com/help/air/air-in-ides-manage-agents.html#custom-acp-agent). Your
organization can turn custom agents off.

### What Air shows

| In Air | What it is |
|---|---|
| List of sessions | The Refact chats of the project. You can rename and archive them, and search in their text |
| **Goal** | The chat's goal with its tasks. You can edit, pause, resume and remove it |
| Subagents | The chat's child agents, each with its own transcript |
| **Background Tasks** | Commands and scripts that go on in the background. Air can stop commands, but not scripts |
| Changed files | All that changed in the project during the turn, also by commands or by you, but not [Refact's own records](#refacts-files-in-your-project). **Undo** takes back what you select |

If you go on with a chat in Refact's own UI or on your phone, Air adds what it missed when you open the chat again or
begin to type. If the agent is restarted, Air marks running calls as failed until they end.

## Zed

```sh
refact acp setup --client zed
```

The options are the same as for JetBrains. To do it by hand, run `zed: open settings file` and add:

```json
{
  "agent_servers": {
    "Refact": {
      "type": "custom",
      "command": "/home/me/.refact/bin/refact",
      "args": ["acp"]
    }
  }
}
```

Then start a **Refact** thread from the new-thread menu in the Agent Panel. See
[External Agents](https://zed.dev/docs/ai/external-agents) in the Zed documentation.

## Xcode

Xcode 27 or newer can run ACP agents. There is no setup command for it.

1. Open **Xcode → Settings → Intelligence**.
2. Under **Agents**, click **Add an Agent**.
3. Enter `Refact` as the name, the absolute path of `refact` as the executable, and `acp` as the argument. Leave the
   interpreter empty.
4. Click **Add**.

Xcode does not expand `~` and does not use your shell's `PATH`. Run `which refact` to find the path.

## Continue in Refact's own UI

The chat is the same everywhere, and both views stay up to date. Open the project in the browser UI, the VS Code or
JetBrains panel or an Apple app, and choose the chat from the history.

In a JetBrains IDE you can also run **Open Refact Chat by Link**. It accepts a chat ID or an address such as
`http://127.0.0.1:8488/p/<project>/?chat=<id>`. If the project of the chat is not open in the IDE, it offers the browser.

If you write while the agent works, your message goes in at the next step. The work is not stopped.

- **Stop** in the editor does what Stop does in Refact. It also withdraws what the agent has asked you, and pauses the
  chat's goal until your next message. Refact drops the message that it was writing. The editor may go on showing it, but
  the model no longer knows it.
- Closing a session stops the turn that the editor started. The chat stays in Refact.
- If the editor quits, a chat with an active goal goes on working. In other chats the turn that the editor started is
  stopped.
- Child agents in the background go on in all three cases. If one of them waits for your approval when you press **Stop**,
  Refact asks you again.
- If the editor kills the agent instead of closing it, everything goes on.
- Deleting a chat ends its scripts and commands in the background, but neither its child agents nor a server that the
  agent started as a process of its own. Stop those first. You cannot delete a chat that is at work, or one whose child
  agent waits for your approval.

Work that goes on is in Refact, and you can stop it there.

## Commands

Type `/` to see the commands of the project, your own commands and your skills. One command comes with Refact:

`/compact` makes a long conversation shorter. A model writes a summary, and Refact goes on from there, so there is room
for more work. You still see the whole chat. Refact does the same by itself when the context is full.

- Send the command alone. Refact cannot take instructions for the summary.
- It can take some minutes. Messages that you send meanwhile wait for it. After five minutes Refact gives up, and the
  conversation stays as it was.
- If the agent is at work, the command waits until the turn is over. If the agent works on a goal or has asked you
  something, Refact tells you what to do first.
- If you choose another model or mode in the editor meanwhile, or other approvals, that counts once the summary is done.
  If you change them in Refact's own UI, Refact throws the summary away, and you have to send the command again.
- **Stop** ends it, and the conversation stays as it was.

If you have a command or a skill named `compact`, that one runs instead.

## Approvals

Refact decides what needs your approval, by the rules of the chat's mode and your settings. The editor only shows the
question. An answer counts for exactly the question that was shown.

In the editor you choose for each chat how much Refact asks:

| Choice | Refact asks before |
|---|---|
| **Ask before risky steps** | Commands that can do harm, and edits in a project without Git |
| **Edit files without asking** | Commands that can do harm |
| **Run everything without asking** | Almost nothing |

In a project under Git, Refact never asks before it edits a file, because Git can bring the old version back. The shell
settings in Refact say which commands can do harm.

A mode can have rules of its own. In **Design** and **Shell** mode, for example, Refact asks before every command, unless
you let it run everything without asking. In **Debug** and **Learn** mode it runs almost every command without asking, even
one that can do harm, whatever you choose.

Refact's own settings are files, too, for example the privacy rules in `.refact/privacy.yaml`. In a project under Git,
Refact changes them without asking like any other file. That includes your global settings in `~/.config/refact`, although
Git does not keep those. In a project without Git, it asks before it edits its privacy rules, shell policy or integrations,
whatever you chose above.

If you close the dialog without an answer, nothing is decided. The question stays open, and you can answer it in Refact.
Only an explicit rejection rejects.

You can take your time. After a minute, a script that waits for you goes on in the background, and the agent may end its
reply. The question then comes up again, and your answer still counts.

When a child agent needs your approval, Refact asks with a form, or with text in the chat if the editor has no forms.
Reply to the text with `approve` or `reject`. Directly after the question `yes` and `no` count too. Any other message goes
to the agent as usual, and the question stays open for as long as the child agent waits.

## Editor tools

Editors can give an agent their MCP servers. In a JetBrains IDE this includes the tools of the IDE itself.

Refact connects to these servers without asking, because you set them up in the editor. They belong to this chat and go
away when the session ends.

Their tools ask before every call, unlike the tools of servers that you set up in Refact. A single IDE tool can do
anything from checking a file to running a program. Only your own decisions skip the question:

- you let the chat run everything without asking
- a slash command names the tool in its `allowed-tools`
- a rule of the chat's mode names the tool

Four IDE tools that only look run without asking: `lint_files`, `get_python_environment`, `get_notebook_state` and
`wait_cell_execution`. They still ask if they do not name their files, or if your privacy rules keep one of these files
from the chat's model.

Child agents that Refact starts do not get them.

### The `air-ide` program

JetBrains Air gives its agents a program of its own, `air-ide`. With it, an agent can open a terminal tab in the IDE, for
example when you have to sign in somewhere or type a password that it should not see. In a chat that is open in Air,
Refact's commands can use it until the session ends. Commands of child agents and of chats in other editors cannot.

Air's permission for this is a secret. Refact does not write it to its logs, and if a command prints it, the chat shows
`***`. If you have set a variable of the same name (`AIR_CLI_…`) in Refact's `variables.yaml`, Air's value counts in
these chats. Your own `PATH` from that file stays in force.

## Open files

In Zed, in Emacs with emagent, and in Pulsar, Refact's file tools read and write through the editor, and files that you
mention are read through it, too. Refact then sees your unsaved changes, and its edits appear in the open file.

- An edit in Zed or Emacs saves the whole file, and with it the changes that you have not saved yet.
- Pulsar lets nobody write into a file with unsaved changes. Refact sees them, but it can edit the file only after you have
  saved it.
- Shell commands, Refact's search and its child agents always see the files on disk, and so does a script that opens a
  file itself. Save before you ask Refact to search, build or test.

If a file differs between the editor and the disk because both changed, Refact looks at both versions before it edits. If
you type into a file that Refact is about to change, it reads the file again first.

When the editor disconnects, the chat works on disk again.

In every other editor Refact reads and writes the files on disk, so save before you ask it to change something. That is so
even if the editor offers its open files, because some editors then replace your unsaved text. Emacs with agent-shell does
not, but it would stop to ask you about every open file that a command has changed. If your editor handles this well, or if
you have trouble with your open files in Zed, emagent or Pulsar, add `--open-files` to Refact's arguments in the settings
of the editor:

```json
"args": ["acp", "--open-files", "on"]
```

| Value | Refact works with the open files of |
|---|---|
| `auto` | Zed, emagent and Pulsar. This is the default |
| `on` | every editor that offers them |
| `off` | no editor |

## Refact's files in your project

Refact keeps its chats, tasks, reminders and other records in the folder `.refact` of the project. JetBrains Air would take
them for changes of the agent, and **Undo** would take back the chat too. So when you open a session in Air, Refact writes
the file `.refact/.gitignore`. It hides the records and itself from Git, in this project only. Refact does this only for
Air.

Git still shows what you or the agent write on purpose: settings, skills, commands, knowledge and apps, but not the data
that the apps collect. It also shows records that you have committed. To commit a hidden one, use `git add --force`. If Git
ignores everything in `.refact` already, Refact writes nothing.

Git does not protect the files that it ignores:

- `git clean -fdX` deletes your chats, and so does `git clean -fdx`.
- If you switch to a branch that contains records, they replace yours without a question.

To decide yourself what Git ignores, delete the first line of `.refact/.gitignore`. Refact then leaves the file alone. If
you delete the whole file, Refact writes it again when you open the next session in Air.

## Worktrees

If you open a session in a Git worktree, the chat works there and does not touch the main checkout. It is still a chat of
the project in the main checkout, with the settings and knowledge of that project. Its skills are those in the worktree,
like all other files. This is so for Refact's own worktrees and for those that you or the editor have made, for example
with **New Local Worktree** in Air. What the chat schedules for itself, prompts and commands, runs in the worktree, too.

A fork of a session works in the folder where the editor opens it. It takes along the conversation, but no changes that are
only in the folder of the original.

Refact only works in a worktree that it did not create. It never merges, moves or deletes the worktree or its branch. To
take over the changes, use the editor or Git.

If such a folder is removed, its running commands end, but the chat stays. You can read it in Refact, and go on when the
worktree is back at the same path. Air does that by itself: it removes the worktree when you archive the session, and
restores it when you open the session again.

A worktree is a project of its own, with its own settings and chats, if you have opened it in Refact as a project. The
same is true if its main checkout is missing, is a bare repository, or is your home folder or a folder around it.

## Limits

- **WSL.** Setup does not cover WSL. Refact in WSL and Refact on Windows are separate installations with separate chats
  and paths. The plugin sets up the one on Windows. It leaves an entry with `"execution_environment": {"type": "wsl"}`
  alone, unless you choose **Replace…**.
- **Docker.** The editor and Refact must see the project under the same path. In the
  [Refact container](../packaging/docker/README.md) the project is at `/projects/workspace`, so an editor on the host
  cannot use it as an agent.
- **Archive.** Archiving a session in the editor does not hide it in Refact.
- **Editor terminals.** Refact runs commands itself and streams the output. It does not use the editor's terminals.
- **Child agents** do not get the editor's MCP servers, and cannot use `air-ide`.

## Remove Refact from an editor

- JetBrains: click **Remove** in the settings row, or run `refact acp setup --client jetbrains --remove`.
- Zed: run `refact acp setup --client zed --remove`.
- Xcode: remove the agent in **Settings → Intelligence**.
- Without a working `refact`: delete `"Refact"` under `"agent_servers"` in the configuration file.

Your chats and the Refact installation stay. Remove the entry before you uninstall Refact, or the editor keeps an agent
that it cannot start.

## Troubleshooting

**Refact is not in the list of agents.** Run `refact acp setup --client jetbrains --check`, then restart the IDE.

**The agent does not start.** Check that the `command` in the configuration exists. In a JetBrains IDE, click **Repair**
in the settings row.

**The running Refact is too old for editor sessions.** The daemon that is running does not support editors yet, even if
the program on disk does. Update with `refact self-update`, then run `refact restart --daemon`. This interrupts running chats.

**The plugin says that this version of Refact does not support JetBrains Air.** The installed `refact` has no `acp`
command. Update Refact.

**Refact asks you to open a folder.** The editor has no folder open. Refact does not make your home folder a project, so
open the folder you want to work in and start a new session.

**A provider refuses the login.** The login has expired, or the API key is not valid any more. Choose another model, or
sign in again: in Air choose **Agent sign-in → Sign In to Agent Again** below the input, in Zed use the button next to the
error. The provider settings of Refact open in the browser. Sign in there and send the message again.

**The project is stopped.** You stopped it in Refact, so the editor does not start it again. Run `refact projects open .`
in the project folder. For a session in a worktree, that is the folder of the main checkout.

**The configuration was not changed.** Setup does not touch a file that it cannot read as JSON, that is read-only or that
changes at the same moment. Correct the file and try again. If the plugin says that it got no result, look at the file
first.

**Logs.** `refact acp` writes to `~/.cache/refact/daemon/logs/acp.log`, next to `daemon.log`. If `REFACT_DAEMON_DIR` is
set, the file is `$REFACT_DAEMON_DIR/logs/acp.log`.

- To get more detail, add `"env": {"RUST_LOG": "debug"}` to the Refact entry and restart the session.
- `refact acp --log-file <path>` writes to another file.
- The log never contains prompts, file contents, tokens or MCP secrets. Warnings also go to the editor's own ACP log. In
  AI Assistant, **Get ACP Logs** in the menu of the chat window collects it. That log can contain your chats.
- The daemon and the project have their own logs: `refact logs --daemon` and `refact logs .`.

**Notes.** To know what an editor missed, `refact acp` keeps a small note for each editor and chat in
`~/.cache/refact/daemon/acp-seen`, or in `$REFACT_DAEMON_DIR/acp-seen`. It holds ids, sizes and digests, but no content,
and is deleted after 90 days without use.
