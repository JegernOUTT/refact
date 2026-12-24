# refact-acp

Refact as an [Agent Client Protocol](https://agentclientprotocol.com) agent, for JetBrains Air, Zed, Xcode and
other ACP editors.

```text
editor ⇄ stdio ⇄ refact acp ⇄ loopback HTTP + event bus ⇄ daemon ⇄ project engine ⇄ chat
                 └ this crate ┘ └ refact-app/src/acp ┘
```

An ACP session **is** an ordinary Refact chat. The web UI, the IDE panels and the Apple apps show the same chat
at the same time, and existing chats open in the editor.

## Rules

These hold everywhere. A change that breaks one is wrong even if all tests pass.

1. **Never send twice.** A request whose outcome is unknown is not repeated. Look at the chat's state, and if it
   does not tell, say so to the user.
2. **Never invent success.** A turn ended when the engine says so (`submission_finished`). `idle`, a lost stream,
   a gap or silence prove nothing. An unknown outcome is an error, never `end_turn`.
3. **Never widen permissions.** The engine decides what needs approval. An answer applies to the exact question
   that was shown. No answer, a closed dialog or a client error decides nothing.
4. **Never touch the user's Refact.** Attach to a running daemon whatever its version, never replace or stop it,
   and never reopen a project the user stopped.
5. **Stdout carries JSON-RPC only.** Logs go to stderr or a file. Neither contains prompts, file contents,
   tokens, MCP arguments, environment values or headers.
6. **Order.** Everything that belongs to a prompt reaches the client before the prompt's response. The only exception
   is under `session/cancel` below.
7. **Unknown is fine.** Ignore unknown fields, events and enum values from the engine; the daemon may be older or
   newer than this binary.

## Decisions

| Question | Decision |
|---|---|
| Session id | `<chat id>.<first 16 characters of the project id>` (`ids.rs`) |
| Protocol versions | v1. The v2 draft still changes, and announcing it would break sessions whenever client and agent know different drafts. Every client falls back to v1, and Air asks a custom agent for v1. `core` does not depend on the version |
| Prompt while the agent works | Goes in at the next tool boundary without stopping the turn. Both prompts end together |
| `/compact` | Refact shortens the conversation itself, and the command never reaches the chat. A command or skill of the user with that name wins. It takes no instructions. It waits for the running turn to end, because the next step of that turn would cancel it. Later prompts wait for it in turn, so they find the shorter conversation, and Stop takes them back unsent. Settings chosen later wait too, because a change would make the engine throw the summary away. Only while a turn runs they are changed at once, since the user may mean that turn: the one case in which a setting overtakes prompts that wait. It does not wait for a goal, whose turns follow each other, nor for an open question: the user reads what to do first. If the engine's answer is lost, the chat usually still shows how it went, and the prompt waits for that, also when the engine has to start again first. If the chat does not show it, the prompt ends with an error, and nobody asks a second time |
| Files that the text mentions | `@path` and `` @`path with spaces` `` become what a link to the same file does: `@file` or `@tree` with its absolute path. This is the notation of Claude Code, and Air sends no links. A path starts where the session works. It counts only if it exists with exactly this spelling, and if what it leads to is in the project, the session's folder or its worktree: pasted text can name any file, but only what the user chose as a link is attached from elsewhere. A folder needs a slash, `@src/`, because pasted code is full of words like `@test`. What the message has already is not attached again. All else stays as it was typed: `@symbol:…`, `@param`, `@types/node`, mail addresses, code, the targets of Markdown links, images and the engine's own commands. A full stop behind a name belongs to it only if the file is called that. Lines may follow: `@a.py:3-9`, `@a.py#L3-9`. Answers to printed questions are left alone |
| v1 prompt and goals | The prompt ends with its own turn. Later goal work arrives as updates outside a prompt |
| The plan of a goal | A Markdown plan of its own, apart from the task list, for clients with plan updates: replaced on every change, removed with its goal. Everybody else reads it in the call that wrote it |
| `session/cancel` | What Stop does in Refact: ends this client's prompts, withdraws the agent's open questions and pauses goal pursuit until the next message. What another client has in the queue stays. Child agents go on, so what one of them needs permission for is asked again once the prompt has ended. It also takes back a goal that still waits here. Without a prompt of its own, or while the goal goes on in a turn that no prompt began, it stops the chat's current run, and what starts work waits until the engine has confirmed that, because such a stop takes whatever it finds in the queue. The engine drops the message that was being written; ACP cannot take back what the client already shows. Once the engine has confirmed the stop, a prompt waits 10 s at most for its last updates. If the stream is interrupted for longer, they follow the response, because Stop must not hang |
| `session/close` | Cancels the prompts of this connection, and pauses a goal only when one of them is its turn. Releases what it lent to the chat, and unsubscribes. The chat stays. Child agents in the background go on, as after Stop in Refact: closing a tab must not end hours of work. ACP's page on subagents asks for the opposite |
| A session that still closes | Takes nothing more. Opening it again, a second close and the exit wait until nothing of it is left. An engine that does not answer delays them by 10 s at most, and the exit by 5 s |
| Settings and prompts | Settings are changed one after the other, in the order they arrive. A prompt waits for those chosen before it, and those chosen after it wait until it is sent. If one fails, the prompts written for it are not sent and say why: in another mode than the chosen one they might change files. A goal that is set or resumed is treated like a prompt in all of this, because work begins with it. Pausing and clearing a goal wait only for changes of the goal before them, as they are meant for the work that goes on |
| Client comes back | `session/load` replays the whole chat before the response. `session/resume` replays nothing, but after its response the client gets what happened since it last listened, as ordinary updates. For this the agent keeps a note per client and session under `Backend::state_dir`: ids, sizes and digests, no content, for 90 days. A client is known by the `name` in its `clientInfo`, because the title of a JetBrains IDE changes with every update. ACP does not tell two running copies of a client apart, so they share the note, and the one that comes back can miss what only the other was told. Air keeps its own transcript and drops a replay, so this is how it learns what was written in Refact's own UI. A call that has left the chat since then is told as `failed`, and its terminal is closed: v1 has no word for cancelled, and without a word it would run forever. A script's record names its latest 200 calls, and in the summary of an old row only three. A call that it leaves out is told as ended like the script. The engine sends the latest rows of a chat first: 256 of them, or about 254 KiB, whichever ends first. Without a note, after a fork for example, `session/resume` looks at no others, so a background command from before them is no task. And if more than that comes while the chat's stream is interrupted, the client is told that something is missing instead of the first of them, and calls that were open then are told as `failed`, except for those of a script of which the engine says that they still run. The earlier rows of a child agent are never read, so its session can begin with that notice too |
| First updates | Follow a second after the response that opens a session, or as soon as the client prompts or asks for something else. No message says when a client listens, and Air loses what comes sooner. Whoever leaves before has still missed what it missed |
| Editor disconnects | Like close, except that a chat with an active goal goes on |
| Chat nobody used | Editors open a session before the first message. A chat that this connection created and that still has no message is deleted on close, disconnect and exit. Lists leave out chats without messages |
| What an approval shows | Everything that it allows: the whole command, a patch as the changes it makes, the present text of a file that would be overwritten or deleted, the number of files in a directory that would be, and every other argument. What the call does not show by itself is the description for Air. No other client has a place for that, so it is a text in the call while the question is open. The command and the arguments of a script's call are whole up to 64 KiB each. Longer ones, and those from an older engine, are marked as cut. `agent_approval` only names the request of a child agent, so its call shows the engine's question about that request as its command: who wants to run what, and where. If the engine had to cut the question, a yes does not reach the child |
| Dismissed permission dialog | Decides nothing: the question stays open for other clients. Only an explicit reject rejects. If a prompt has ended since the dialog was opened, the client may have closed it with the prompt, as Air does. A script that waits for a minute goes to the background and still needs the answer, so the question is asked once more, outside of a prompt, unless Stop took it back. That happens a second later, because Air rejects every dialog for about 100 ms after the end of a prompt |
| Questions without form support | Printed as text, one after the other. The prompt ends with `end_turn` as soon as its turn waits: for the answer, or for child agents, whose approvals are questions too. The next text prompt answers: an option of the only question, or `yes` or `no`, chooses it, and anything else is a comment that skips every question. When the question was settled meanwhile the prompt fails and says so. It never becomes a message. Whoever loads the session again sees the open question once more. The other way round, a question is over once a later message of the user is in the chat: a prompt that cannot go as an answer, because it has a picture for example, or something written in Refact's own UI. The engine does not wait for such a question either (`question_open`), although it would still take an answer |
| Commands of child agents | The engine asks for permission with a question, and takes every answer that does not approve for a refusal, for good. So only a choice decides, in a form or in text: `approve` or `reject`, and `yes` or `no` as long as nobody said anything and nothing failed since the question. Every other prompt is a message, and the question stays open. The agent's own questions do not wait for it. When a prompt ends because its turn waits for the child, the question is printed again if something was said since |
| Stopped project | Refused, with the reason. Opening it would undo the user's stop |
| Linked worktrees | A session in one is a chat of the project in the main checkout, but works in the worktree. So one engine serves both, the project's settings apply, and the chat outlasts the folder: editors make worktrees for their sessions and remove them again. A fork works in the folder that its request names, wherever the original does, or is refused. One that Refact did not create is adopted ([Worktrees](#worktrees)): Refact works in it, and never merges, moves, removes or restores it or its branch. While the folder is gone, the chat is listed and can be read, and a prompt fails with the reason. A worktree is a project of its own only if the user has it, or a folder around it, in Refact, or if its main checkout is missing, bare, or the home directory or above it |
| Signing in | `authenticate` opens Refact's provider settings, and is answered as soon as some model can be used. With one already there it opens them all the same, because a login can have expired, which the list of models does not show. Only as the first request after `initialize` it then opens nothing: clients like CodeCompanion send it after every start, whether or not anybody wants to sign in |
| Daemon not running | What the user does on purpose starts it, unless `--no-start`: a new session, opening or forking one, a prompt, a setting, a goal, the setup of a provider. What waits for it says so after 3 s, and fails if the start takes longer than 30 s. A freshly started agent may also start it once for its first list: whoever opens the history right after starting the editor should see the chats, not an error. After that, lists, subscriptions, renewals and sessions that nobody waits for never start it again, so that `refact stop --daemon` holds while an editor sits in the background and refreshes its list |
| MCP servers from the client | Started without asking, because the user configured them in the editor. Their tools ask before every call, unlike those of servers configured in Refact, because one IDE tool can do anything from linting to running programs. Only four IDE commands that just look run without asking: `lint_files`, `get_python_environment`, `get_notebook_state`, `wait_cell_execution`. Their answer goes to the model like a file it reads, so they still ask unless every file they show is named, exists and is allowed for this model by the privacy rules. Child agents get neither the tools nor the skills |
| Approval choices | Named after what the engine does, not after what other agents do: in a project under Git it never asks before edits, not even of its own settings, and nowhere before harmless commands. A choice that asks before every edit would need a new setting in the engine |
| Slow MCP servers | `session/new`, `load` and `resume` wait for them no longer than `_meta.mcpStartupAwaitTimeoutMs`, or 10 s without it. They go on starting, and the first prompt waits for them, 30 s at most. While Refact is not there the time stands still, and an interruption does not start it again. The user is told after 3 s what it waits for, and in the end which server is missing. The same holds for the client's skills, and again after the engine restarted |
| Open buffers | The chat's file tools read and write through the editor, with v1 clients whose source shows that their file methods use the open buffers (`BUFFER_CLIENTS` in `v1/parse.rs`). Others declare the methods too, but read the disk and then replace the buffer, so with them the chat works on disk. So it does with agent-shell for Emacs, although that uses the buffers: before it answers a read of a buffer that is older than its file, it stops Emacs and asks the user whether to reload it. The engine reads a file it knows again whenever a command has rewritten it, and at least twice for an edit, which fails if nobody answers within seconds. On disk nothing of that happens: Emacs asks only when the user edits or saves a buffer that is older than its file, so no text gets lost. `--open-files on` trusts every client, `off` none |
| Client terminals | Not used. Refact runs commands itself and streams their output. A client that has no terminal to show it in gets the end of it as the content of the call, at most twice a second, and then the exit code unless the call itself says that the command succeeded. Once it has left the session, it is not told what else a script's command prints in the background. Of what was printed, a session keeps 8 MiB in all, with its child agents. Only a client that loads the session while it is open gets that again, and reads where some is missing |
| Archive | A flag on the chat. Refact's own UI keeps showing archived chats |
| Refact's records in the project | Air can undo all that changed in Git during a turn, and that would undo the chat too. So for Air alone, opening a workspace writes a `.gitignore` into `.refact` of the project. A worktree gets none, because the records of its chats are in the project, too. The file lists the records (`trajectories`, `tasks`, `buddy` and so on) and itself, so nothing outside this folder changes. Records that the user has committed stay visible, and so does what people and agents write on purpose. If Git ignores all of `.refact` anyway, nothing is written. If Git fails, all records are hidden: a lost chat is worse than a hidden file. The price is that Git treats the records as ignored files, so `git clean -fdX` deletes the chats. Whoever deletes the first line of the file keeps it as it is |

## Layout

| Module | Holds |
|---|---|
| `backend` | What this crate needs from Refact. Implemented in `refact-app` and by `testing::FakeBackend` |
| `features` | What the client can show, from its `initialize` |
| `update`, `client` | What the client is told and asked, independent of the protocol version |
| `chat` | One chat: engine frames in, read model and updates out. No I/O |
| `components` | Catalogs and settings, the session list, MCP leases, the editor link, the notes of what clients have seen |
| `core` | Sessions: opening, prompts, approvals, questions |
| `v1` | Protocol handlers and rendering. `v1/air` has JetBrains Air's extensions |

## JetBrains Air

Air declares its extensions under `_meta.jetbrains.air` of its capabilities, and nobody else gets any of them. The
contract is `docs/air-extensions.md` in the adapters `codex-acp` and `claude-agent-acp` of the ACP organization.

| Extension | Here |
|---|---|
| `sessionFailure` | A record of what went wrong. If the prompt's message is in the chat, its response carries the record, with `end_turn`. If it never got there, the record comes before an error, because then Air's offer to send it again is right. `/compact` never gets there, but its response carries the record all the same: Air then shows that one sentence and nothing else. The record itself offers to try it again, unless nobody knows whether the conversation was compacted |
| `nativeSubagentSessions` | A session for each child agent, with `subagent_spawned` and `subagent_state_update`. Its `prompt` is the task, without the words that every child gets |
| `asyncTasks` | Commands and scripts in the background, and turns that no prompt of this client waits for. A turn that only waits for words of the user is over, because Air sends nothing while one runs: it would keep back the answer. While a form is open the turn goes on. `_session/async_task/stop` stops all but scripts. Air goes on showing them when it closes the session, so what ended meanwhile is told when the same connection opens it again |
| `agentFileChangeReport` | The files that editing tools and scripts changed for certain, without Refact's own records. Never called complete, because commands change files too. Of a folder that a script moved, only its two names and the files that the script changed in it are known, so the report is `truncated` |
| `diffPatch` | A Git patch for a new file whose exact text is known: from `create_textdoc`, or written by a script itself. Everything else is told as texts, because the engine's diffs hide CRLF |
| `sessionIndex` | `_session/list/subscribe` with `_session/list/changes`, `_session/batch_get`, `rename`, `archive`, `unarchive`. With it, a chat that does not exist, or no longer, is an error for `session/delete` too. Every other client may delete one twice, as ACP asks. An Air without it sends `session/delete` for "Done" and can open the session again, so that archives the chat |
| `sessionTranscriptText` | What the user and the agent said in a session, and a revision of it, for the search of Air, through `_session/batch_get`. It comes from the saved chat. Nothing is loaded or started for it, so a project that Refact has not opened is an error. A slash command is in it as Refact saves it: as the text that it stands for |
| `_session/goal`, `_session/steering` | Set, pause, resume and clear the goal; a message for the turn that runs. The goal comes with its tokens, a token limit if it counts, and why it rests. `timeUsedSeconds` runs from its start to its pause or end, and only a process that saw it stop knows it: the engine keeps no such time |
| `_session/delivery_fence` | Answered after everything told before it. What waits until Air listens is told first |
| `fork` in `session/fork` | The copy ends with that message |

`recommendedValue`, `backgroundSubagents`, `loadReplayEnd` and `terminal_output_delta` do what the contract says.

What Air 2026.3.2 declares or the contract describes, and Refact leaves out:

| Extension | Why |
|---|---|
| `asyncTaskSessions`, `modelProviderGroups`, `parameterizedModelPicker`, `request_presentation`, `user-colocated`, `mermaid-rendering`, `media-rendering` | Air declares them, but the contract does not describe them. Models are grouped by provider in the way of ACP |
| `rawInputRendering` | Air would show the raw input alone. Refact also shows scripts, patches and questions as text, because raw JSON is hard to read |
| `planFile`, `planContentDelta` | The plan of a goal is no file, and nobody streams it. Each change sends it whole |
| `sessionRewind` | Lets the user change an earlier message. Air does not declare it yet |
| `sessionWriterGuard` | Keeps two processes from writing one chat. Only the engine writes Refact's chats, and Air does not declare it |
| Predicted follow-ups (`promptSuggestions`) | Each costs a request to a model after a turn. In Refact's own UI the user turns them on, and Air has no switch for that |
| `modelList`, `knownModels` | For agents that use models of Air. Refact has its own providers |
| `lastPromptAt`, `lastTurnEndedAt` in rows | The engine does not keep these times. Rows are ordered by `updatedAt`, as the contract allows |
| `quota` | The tokens of a turn. Refact tells the size of the context and the cost, with `usage_update` |
| `_auth/status_update`, `terminal-auth` | Refact has no account to sign in to. Providers are set up in its own UI |
| `subagent-transcript` | The old way. Child agents have sessions of their own |
| Hooks (`codexHooks`), `phase`, `commandAction`, `terminal_input` | Made for Claude Code or Codex |

What the contract does not say, seen in Air 2026.3 (263.9005.85):

- It loses updates that come right after the response to `session/new`, `load` or `resume`, for up to a tenth of a
  second after a cold start.
- It ends child sessions and tasks for good: a child's session when the child has finished, everything when the agent
  exits. What comes later under the same id is ignored. So their ids carry a tag, `<id>~<tag>`: a new one for each task
  of a child, and for each connection. Closing the parent is not known to end a child's session, so the child goes on
  in it when the parent is opened again.
- It marks unfinished calls as failed when the agent exits. Only their end or a new approval changes that.
- When a prompt ends it closes open forms by itself, as if the user had dismissed them. A form that comes while no prompt
  runs stays open.
- The last message of a turn is the answer, and everything before it is folded away. Sources are therefore part of the
  answer.
- To an error as the end of a prompt it adds "Failed" and, if the agent had not said anything yet, "Unconfirmed by
  agent" with "Retry". A record in the response shows alone.
- It shows nothing of a record of the category `access`: for a refused login it expects the error `auth_required`. That
  locks the input until `authenticate` was successful, and then sends the prompt again. Refact has many providers, and
  another model may do, so here a refused login is a `service` failure that says so. The action `login` works only with
  `access`.
- A call that starts a child agent must not carry the `subagent` mark: Air hides it, also when no child follows.
- Permission dialogs list and preselect "Allow once" first, whatever the order of the options.
- It connects again only when the user opens the chat or begins to type.
- For a session in a "New Local Worktree" it makes a folder in `~/.air/worktrees/temporary`. When the user archives the
  session, it sends `session/close` and `_session/archive`, keeps the changed and untracked files, but not the ignored
  ones, and removes the folder. To open the session again it sends `_session/unarchive` first. It restores the folder
  only if nothing is in its place, and gives up unless `session/list` for the main checkout shows the session, with the
  folder as its `cwd`, within 10 s.
- Its text search reads sessions that it has shown from its own copy, and asks the agent only for the others. It leaves
  out sessions in worktrees either way.
- Its list of changed files comes from its own checkpoint in Git, whatever the agent reports: all that changed in the
  project since the prompt, by whomever. **Undo** preselects all of it. Files that Git ignores are not in it, so
  Refact lets Git ignore its records (see [Decisions](#decisions)).
- It starts its agent with `AIR_CLI_SOCKET`, `AIR_CLI_ACCESS` (a token) and a directory in `PATH` that holds `air-ide`,
  the program with which an agent steers the IDE. The agent lends exactly these to the commands of Air's chats, together
  with the skills. It keeps them from the daemon and the browser that it starts, because those outlive it.

## Engine contract

All paths are below `/p/{project_id}/v1` on the daemon. Everything not described here exists already; the source is
`refact-chat-api` (`lib.rs`, `send.rs`) for chats and `refact-runtime-api/src/event_bus.rs` for topics.

### Handshake

`GET /acp` → `{"version":1,"features":["prompt_outcome","prompt_cancel","pause_id","goal_clear","chat_archive","chat_transcript","chat_mcp","editor_link"]}`

A 404 means that the running Refact is too old. `open_workspace` checks it, and the user is told to update or
restart Refact. A missing feature disables only what needs it, except `prompt_outcome`, which is required.

### Prompts

`POST /chats/{id}/commands` with `type: "user_message"` as today, always `priority: false`. The request id is the
prompt's identity from here on.

`chat.submission` events, which `chat.thread` carries too as `send_event`:

```json
{"kind":"submission_saved","request_id":"r1","message_id":"m1"}
{"kind":"submission_waiting","request_id":"r1","waiting":"tool_approval"}
{"kind":"submission_finished","request_id":"r1","outcome":{"kind":"completed","finish_reason":"stop","last_message_id":"m9","continuation":"goal"}}
```

- `submission_saved`: the message is in the conversation.
- `waiting`: `tool_approval`, `question`, `ide`, `timer`, `agents`, `readiness`, `planner_pause`, `browser`, or
  `null` when the turn goes on.
- `submission_finished`: exactly once per accepted prompt, after its last message.
- `outcome.kind`: `completed`, `max_tokens`, `refused`, `declined` (the user rejected a tool call), `cancelled`,
  `failed`, `not_started` (nothing reached the model), `unknown`. Optional: `code` (stable), `message` (for people),
  `finish_reason`, `last_message_id`, `continuation` (`goal`).
- After a crash of the engine, a prompt that was open is `unknown` with the code `worker_stopped`. Its id is accepted
  again only while its message is not in the chat. `not_started` is said only when the engine knows, because it closed
  the chat in good order.
- An answer to a question (`submit_question_response`) goes on with the prompt that is open, and gets no row. If none is
  open, because the engine has restarted since or a goal asked, the answer is a prompt itself under its own request id,
  with exactly one outcome. `submission_accepted` then comes before the answer appears in the conversation. An older
  engine sends nothing, so there the prompt that carries the answer ends with `end_turn` once it is in the conversation.
- Only a snapshot says which questions are open (`pending_questions`). One follows when a question was asked or answered,
  and when it was withdrawn. A prompt that is stopped takes back the chat's own questions only. That of a child agent
  stays open for as long as the child waits. `abort` leaves all questions open.
- What waits in the engine's queue is in `queued_items` of `runtime` and `queue_updated`, and is lost when the engine
  stops. An answer that was lost with it is asked for again, because the question is saved.
- Snapshot rows in `submissions[]` gain the optional `waiting`, `outcome` and `joined_to` (the later prompt that
  took over the turn), so a reconnecting client learns what it missed.

| `outcome.kind` | Answer to the prompt |
|---|---|
| `completed`, `declined` | `end_turn` |
| `max_tokens` | `max_tokens` |
| `refused` | `refusal` |
| `cancelled` | `cancelled` |
| `failed`, `not_started`, `unknown` | JSON-RPC error, `auth_required` for the codes `no_model` and `authentication_failed`. Air gets a record instead, see above |

`DELETE /chats/{id}/queue/{request_id}?scope=prompt` stops exactly this prompt, wherever it is:
`{"status":"dequeued"}`, `{"status":"stopping"}` (then wait for `submission_finished`),
`{"status":"finished","outcome":{…}}`, or 404 `{"status":"not_found"}`. Without `scope` nothing changes: a
prompt that already runs is a 404.

### Compaction

`POST /chats/{id}/trajectory/llm-compress/preview` and `…/apply` are those of Refact's own UI. For `/compact` the agent
also relies on this:

- The engine works only while the request is open, and the daemon ends the request after 300 s. An abort of the chat stops
  the work too. Either way the conversation stays as it was.
- `runtime.compression_phase` goes from `checking` and `running` to `applied`, `failed` or `skipped`, and to `null` after
  an abort. The report comes with a snapshot, before `applied`.
- A message that arrives meanwhile waits in the queue. A setting that changes meanwhile makes the engine throw the summary
  away.

### Files in a message

`@file <path>` and `@tree <path>` take one word. A path that is none, because it has white space or ends with one of
`! . , ?`, is given as its address: `@file file:///abs/my%20docs/read%20me.md:3-9`. The engine reads the file itself, so
its privacy rules apply, and like the file tools it reads through the editor of the chat. The chat keeps the message with
these commands, and only the model gets what they stand for. In the arguments of a slash command, a skill or an MCP
prompt, `@file` and `@tree` are one argument with their path.

The commands of a message run once, before the first request with it, whatever rows of its own the engine has put behind
the message by then. One that fails does not stop the turn: the file may be missing, larger than `cat_max_file_bytes`, or
kept from this model by the privacy rules. A `plain_text` row then tells the model what is missing and why. It has an
`error_info.title`, and the agent shows such a row to the user like a failure. `@tree` lists the files that the index has
of a folder. If it has none, as of `.github/`, the folder on disk is listed.

### Approvals

`pause_required` and `runtime` carry `pause_id`, an opaque string. `tool_decisions` accepts `expected_pause_id`; when
the pause changed meanwhile the engine answers 409 `{"code":"pause_changed"}` and decides nothing.

### Shell output

`exec_process_spawned.process` gains the optional `toolCallId`. Live output is the topic `exec.process`:

| Key | Value |
|---|---|
| `resource_id` | The process id |
| `chat_id` | The chat that the process belongs to: for a command of a child agent, the child's. With another one or none the engine answers `unauthorized` |
| `variant` | `transcript` |

It numbers the pieces of the output from the start of the process, the same for every subscriber, and keeps the latest.
For a client that comes back, the number tells old output from new. A shell result carries
`exec.transcript.total_bytes_appended`, because its text can be shortened for the model.

Of a command in a script, the chat keeps the first line of the output only, and no request brings the rest. So a session
that was loaded says that Refact has it: in the files of the run.

A script's record of a command often overtakes its output, which comes on another topic. The call is told as ended only
when the topic has said so too, has closed, or the turn is over.

### Goals, forks and child agents

- `goal_control` accepts `action: "clear"`, which removes the chat's own goal. Task-owned goals refuse it.
- A `set_goal`, `goal_control` or `branch_from_chat` that fails after it was accepted is reported as
  `ack {"client_request_id":…,"accepted":false,"result":{"error":…}}`.
- `goal.plan.content`, in snapshots and in `runtime_updated.goal_projection`, is the whole plan: the agent's text, then
  its notes in order. A change of it is announced at once, also while the goal is paused.
- `BackgroundAgentSummary` gains the optional `parentToolCallId`.
- The chat of a child agent begins with an `event` row of the source `agents.spawn` with a `config_name`: its task,
  between words that every child gets. One with an `agent_id` is the report about a child, in the chat of its parent.

### Archive

`POST /trajectories/{id}/archive {"archived":true}` → `{"id":…,"archived":true}`, or 404. Idempotent. Moves neither
`updated_at` nor the order. History rows carry `archived: true` when set. The change is a `history.list` delta with the
whole row but without `updated_at`, because clients move a chat to the top when a change names a time.

An open chat whose file is gone was deleted by somebody else. Archiving, deleting and resuming it are a 404. A chat that
was never saved does exist.

### Delete

`DELETE /trajectories/{id}?mode=keep_work` deletes a chat. Its worktree and the work of its goal stay.

- A chat that works, or waits for agents or a timer, is a 409 and keeps its jobs. A turn that has just ended or was just
  stopped is no reason: the request waits up to 10 s until it is wound up and saved.
- A question of the chat, or an approval that it waits for, goes with it. A question of a child agent is a 409, because
  the child goes on. So is a goal that cannot be kept. Then, too, the chat keeps its jobs, unless the goal fails only
  when it is stored.
- Jobs are what the chat runs in the background with `python` and `shell`, and they end with it. What `process_start`
  began goes on, as after a deletion in the web UI, and so do child agents.
- The chat does not hear of the end of the jobs that the request ends: that would wake it, and its goal. Should it stay
  after all, it hears of them then.

### Worktrees

`POST /worktrees/adopt {"root":"/abs"}` registers the linked worktree around `root`, which Refact did not create, and
writes nothing into it. The answer is what chats carry as `worktree`: `{"id":"adopted-…","kind":"adopted","root":…}`,
where `root` is the project's folder in the worktree, not its top if the project is a subfolder of its repository.
Idempotent, and the same folder always gets the same id. 404 when it does not exist, 409 `{"error":…}` when it is no
linked worktree of this project. Requests to merge, update or remove an adopted worktree are a 409, too.

The record stays when the folder goes, because the folder may come back. Until then no turn starts. The commands that ran
in it are ended once it has been gone for two seconds, because they could create it again.

### Unused chats

`DELETE /trajectories/{id}?mode=keep_work&if_empty=true` deletes a chat only while it has no message, no queued
prompt and no goal. The check and the closing are one step, so an accepted message is never lost. Otherwise 409
`chat_not_empty`, and nothing changes.

Attaching a worktree and choosing a mode leave notes in the chat (`cd_instruction`, `mode_switch`), which do not count
as messages here. History rows and deltas that carry `message_count` also carry `unused`, true while the chat has no
other message.

### What was said in a chat

```jsonc
// GET /trajectories/{id}?transcript=revision → {"revision":"…"}
// GET /trajectories/{id}?transcript=text
{"revision":"…","messages":[{"role":"user","text":"…"},{"role":"assistant","text":"…"}],"truncated":false}
```

Read from the file of the chat, which is not loaded. The same revision stands for the same messages. It comes from the
metadata of the file alone, because Air asks for that of every session. The messages are what the user and the agent
wrote: no files, tool calls, thinking, notices, mail of other agents or answers to question forms. They end before the
one that exceeds 4 MiB of JSON, and a file over 64 MiB has none. Then `truncated` is true.

There is a 404 for a chat that does not exist or whose file is broken, and a 409 `transcript_changed` if it changed
during the read. `GET /trajectories/all?id=…` has the row of this chat only.

### MCP servers of one chat

```jsonc
// POST /chats/{id}/mcp-leases
{"request_id":"<uuid>","client":"JetBrains Air","ttl_ms":45000,"cwd":"/abs","skill_roots":["/abs/dir"],
 "command_env":{"K":"v"},"command_path":["/abs/dir"],
 "servers":[
   {"type":"stdio","name":"idea","command":"/abs/bin","args":[],"env":[{"name":"K","value":"v"}]},
   {"type":"http","name":"docs","url":"http://127.0.0.1:1/mcp","headers":[{"name":"K","value":"v"}]}]}
// 201. The same request id and body return the same lease; another body is a 409
{"lease_id":"…","token":"…","expires_in_ms":45000,
 "servers":[{"name":"idea","status":"connected","tool_count":31},
            {"name":"docs","status":"failed","code":"connect_timeout","message":"…"}]}
// POST /chats/{id}/mcp-leases/{lease_id}/renew   {"token":"…","skill_roots":["/abs/dir"]} → 200 {"expires_in_ms":45000}
//                                                | 404 lease_unknown | 410 lease_revoked
// POST /chats/{id}/mcp-leases/{lease_id}/release {"token":"…"} → 200 {"revoked":true,"cleanup":"complete|pending"}
```

These routes ask for the login that the daemon shares with its engines. It passes it along for the paths that `proxy.rs`
lists, and only for them.

The agent renews every 15 s, and at once when the chat's stream comes back after an interruption. After an engine restart
the lease is unknown and the agent creates a new one. It resolves a bare command name on its own `PATH`, which it also
passes along, because the editor's environment differs from the daemon's.

Refusals are `{"code","message"}`: 400 `invalid_request` and `invalid_directory`, 404 `chat_not_found` and
`lease_unknown`, 409 `request_id_reused`, 410 `lease_revoked`, 429 `too_many_servers` (32 for a chat, 128 for the engine),
503 `chat_unavailable` and `shutting_down`. A server that does not work fails alone, with `invalid`, `start_failed`,
`connect_failed`, `connect_timeout`, `auth_required` or `tool_list_failed`. Each has 60 s to start. The time to live is
kept between 1 s and 10 min, and repeating a create renews the lease as well.

A server that ends or forgets its session is started again for the next call; the call that failed is never repeated.
Stop ends a running call at once, and its outcome is unknown.

A lent server is asked with `initialize` first. If it refuses, with an error or over HTTP with any 400, it is started
once more and asked with `server/discover` of MCP 2026-07-28. One that keeps silent, ends or wants a login has refused
nothing and is not asked again. Servers configured in Refact are asked the other way round. Here that would cost too
much: a server may ignore `server/discover`, which only a timeout of several seconds tells, and Air waits 3 s.

`skill_roots` are directories whose `.agents/skills`, `.claude/skills` and `.refact/skills` the chat can use while the
lease lives, also while its servers are still starting. JetBrains Air passes them as `_meta.additionalRoots`, in
`session/new` and again with every prompt, and their paths change with the enabled skills. A renewal with the key
replaces the list, one without it keeps it. `servers` may be empty.

No directory costs the chat its tools. One that is missing, relative, named twice or beyond the 16th is skipped. One that
cannot be read in time is left out for 5 s, and for longer while it stays slow, up to 5 min. Skills that the agent has
loaded from it stay loaded.

`command_env` and `command_path` are for the commands that the chat itself runs with `shell` and `process_start`, also
from scripts. The directories come first in their `PATH`. Child agents and other tools get nothing. A process that is
still running when the lease ends keeps what it has. Several leases add up, and the newest wins. What the user has set
in `variables.yaml` or `secrets.yaml` counts as well:

- For a variable of the same name, the lease wins. It comes from the editor that is connected now, for this chat only. An
  old copy in a file would lock the chat's commands out, and nothing would tell why.
- The user's `PATH` stays, behind the directories of the lease. A lease cannot replace it: `PATH` in `command_env` is
  skipped, like a relative directory and whatever no command can have.

The values can be credentials. They are in no log, approval or process record, and an approval does not depend on them, so
a new lease does not void it. In the output of these commands `***` stands for each value of at least 8 characters. That
does not stop a command that encodes a value or writes it to a file.

The IDE's own server (`jetbrains_air_ide`) has a single tool, `execute_tool`, whose `command` names the real one, for
example `lint_files --files '["a.py"]'`. Only the skills in those directories tell the agent which commands exist. An
approval must therefore show the command, and never covers a later one.

The lent skills appear in that chat only, as `ide:<name>`, so they never replace a skill of the user, the project or
Refact. Loading one also tells the agent what the lent server's tools are called in this chat. Every mode that has MCP
tools can load them, also Ask. A message that starts with `/ide:<name>` is refused with the reason when that skill cannot
be loaded, and does not reach the model as plain text.

The topic `catalog.commands` leaves them out. `POST /at-command-completion` with
`{"query":"/ide:","cursor":5,"top_n":100,"chat_id":…}` names them as `/ide:<name>`, and the agent asks each time the
client lent others.

### Files through the editor

```jsonc
// POST /chats/{id}/editor-link/subscribe → an event stream; 409 editor_link_exists when another editor serves the chat
{"client":"Zed","roots":["/abs"],"read":true,"write":true}
// events
{"type":"ready","link_id":"…","generation":"…","token":"…"}
{"type":"request","id":"1","op":"read_text","path":"/abs/a.rs"}
{"type":"request","id":"2","op":"write_text","path":"/abs/a.rs","text":"…"}
{"type":"cancel","id":"1"}
// POST /chats/{id}/editor-link/{link_id}/answer → 200, or 410 when the engine no longer waits
{"token":"…","generation":"…","id":"1","ok":{"text":"…"}}
{"token":"…","generation":"…","id":"2","error":{"code":-32603,"message":"…"}}
```

The open stream is the lease: when it drops, the chat works on disk again.

- An answer has either `ok` or `error`. `error.no_answer: true` says that the client cannot tell what the editor did.
  `error.message` has what the client says in `data`, too, because its `message` is often just "Internal error".
- Refusals are `{"code","detail"}`: 400 `invalid_roots` (one is not absolute, none exists, or more than 64) and
  `invalid_answer`, 403 `invalid_token`, 410 `not_waiting`, 413 `text_too_large` (over 4 MiB, which counts as refused).
- `cancel` comes for reads only. A write is sent once and never repeated.
- A write without a final answer may still change its file, so it blocks the file for every chat: until the answer comes,
  until editor and disk agree (60 s after it was sent at the earliest), or until 60 s after the link ended. Up to then the
  answer of an ended link is accepted with that link's id, token and generation.
- A write never replaces a version, in the editor or on disk, that the chat has not read. When the two differ, `cat`
  shows what each of them has, and an edit is possible once the model has got that in full. If a line of it was cut or
  masked, or a script did not print it, that does not count, so no script can look and edit in one go.
- Right before a write, editor and disk are read once more, and the write is refused if one of them has changed. Two races
  remain that only the editor could close: what the user types, and what another program saves, between that look and the
  moment the editor carries out the write. Zed merges such typing into the edit, other editors replace it.
- A patch over several files looks once more before each of them, also before it moves or deletes one. It is not taken
  back when one of them is refused. Its error names what was done and what was not.
- New files are created on disk and then filled through the editor. Files with a byte order mark are written on disk. A
  link that cannot read is ignored.
- What is not text is left to the disk, whatever its size. A text over 4 MiB is not exchanged, so nobody knows whether the
  editor has unsaved changes in it: `cat` says so and shows the file on disk, and edits, moves and deletions are refused.
  The refusal says how to go on: the user saves the file, and then a command changes it.

## Tests

`cargo test -p refact-acp` needs no engine and builds in about a minute. Script the engine with
`testing::FakeBackend` and use real payloads: the types in `refact-chat-api` are the source, and
`refact-app` checks that this crate reads what they serialize to. The end-to-end tests are in
`refact-app/tests/it`. See also `docs/rust-test-policy.md`.

To see something in a real editor, let it start `examples/scripted_agent`: the prompt `demo <scene>` plays an answer, a
failure, approvals, questions, a goal, child agents and more, without a daemon or a model. Kill it to see what the
editor gets from the next run.
