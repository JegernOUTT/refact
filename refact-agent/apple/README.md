# Refact for Apple platforms

`Refact.xcodeproj` contains three SwiftUI applications. They use a shared Swift client and a running Refact server. They do not embed the Rust worker or wrap the React workspace. The project does not include any developer account, server address, chat ID or secret.

| Scheme | Minimum OS | Main surfaces |
| --- | --- | --- |
| RefactMac | macOS 15 | Sidebar, chat splits and tabs, composer, file editor, terminal, Apps, project browser |
| RefactPhone | iOS 18 | Single chat, Explore menu, composer, file editor, terminal sheet, Apps, project browser |
| RefactWatch | watchOS 11 | Independent sign-in, chat list, rich reader, replies, question forms and alerts |

## Build

Use Xcode 27.3 or a compatible recent Swift toolchain. From this directory:

```sh
(cd ../gui && npm ci --prefer-offline)
open Refact.xcodeproj
```

The GUI install is required to build Mac and iPhone, not to run them. Xcode bundles the locked Mermaid, KaTeX (including fonts), xterm.js and its search and Unicode add-ons. Run `node Scripts/renderers.cjs --check` to check the embedded App capture script and renderer notices, or omit `--check` to regenerate after changing the source. There is no CDN dependency. Watch uses native SwiftUI drawing. Open the Xcode project, choose a scheme and destination, then Run. For devices, select your own team for both targets. Set `REFACT_PHONE_BUNDLE_ID` for both configurations to an ID you control. The phone embeds the independent-capable Watch app; its identifier adds `.watchkitapp` to that same ID and `WKCompanionAppBundleIdentifier` must match the phone. Keep the QA suffix consistent on both targets. The Watch can also run and sign in without the phone.

To test without signing, use `swift test` for the shared module and the following for the apps:

```sh
xcodebuild -project Refact.xcodeproj -scheme RefactMac -destination 'platform=macOS' -configuration Debug CODE_SIGNING_ALLOWED=NO build
xcodebuild -project Refact.xcodeproj -scheme RefactPhone -destination 'generic/platform=iOS Simulator' -configuration Debug CODE_SIGNING_ALLOWED=NO build
xcodebuild -project Refact.xcodeproj -scheme RefactWatch -destination 'generic/platform=watchOS Simulator' -configuration Debug CODE_SIGNING_ALLOWED=NO build
```

The tests run on Mac. They use the repository's actual engine and GUI event-bus fixtures, an isolated WebKit view, Python 3 and a temporary loopback-only service. `Tests/Support/fixture.py` is not compiled into any application. For a manual run without a real server:

```sh
python3 Tests/Support/fixture.py --check
python3 Tests/Support/fixture.py --port 0
```

Paste the printed **project** URL followed by `#/chat/` and the printed chat ID, or use the two arguments on the LAUNCH line in a Debug scheme. Debug launch arguments only accept `127.0.0.1`. The sample server does not run tools, use a model, access projects, start a browser or provide live Apps. Stop it with Ctrl-C.

### Interactive simulator tests

Use fresh, separate `python3 -Bu Tests/Support/fixture.py --interactive --port PORT` processes. The iPhone chat, editor and workspace tests use `57431`; Watch uses `57432`; Mac uses `57433`; iPhone Apps and Browser use `57434`. Keep the fixture running during its suite. It has in-memory state, so restart it before repeating a mutation suite. No actual commands run, including in the terminal. `--interactive --check` exercises the additional fixture protocol. The standalone account test also needs `python3 -Bu Tests/Support/fixture.py --interactive --port 57435 --login engine`. Run all three iPhone fixtures for the full `RefactPhoneUI` scheme.

```sh
xcodebuild -project Refact.xcodeproj -scheme RefactPhoneUI -destination 'id=SIMULATOR_ID' -parallel-testing-enabled NO -configuration Debug REFACT_QA_SUFFIX=.uiqa CODE_SIGNING_ALLOWED=YES CODE_SIGN_IDENTITY=- DEVELOPMENT_TEAM= test
```

Use a disposable simulator and the test suffix, not your daily app identity. For Watch use `RefactWatchUI` and a watchOS simulator ID. Mac UI automation requires separate system authorization. Mac tests cover code, diagrams, settings, panes and tool expansion, not the entire workspace. Phone and Watch tests exercise specific flows and capture screenshots; no test suite certifies all visual states or animations.

## Connect

- Paste a daemon root to choose a project, or a complete `/p/<project>/` or `#/chat/<chat>` URL. A standalone engine opens directly at its root, for example `https://dev.example:6362/`. No daemon or project prefix is required. Members on a daemon can enter a project ID or paste a project URL directly. Mac and iPhone can optionally browse Bonjour (`_refact-lsp._tcp`); choosing an advertisement fills the address but never sends credentials automatically.
- For a plain HTTP engine or daemon, type the scheme explicitly, e.g. `http://mac-studio.local:8488/` or `http://192.168.1.5:8488/p/demo/`. Non-loopback HTTP requires confirmation for each connection, including recent servers. Unqualified off-device addresses and Bonjour suggestions default to HTTPS. No HTTPS failure falls back to HTTP. On a physical device, localhost refers to that device. The server must already be reachable; this app does not change how it listens.
- Prefer HTTPS. HTTP exposes tokens, passwords, chat content and commands to observation or modification. Use it only on trusted networks. Dynamic hostnames require `NSAllowsArbitraryLoads` in the app transport policy, an app-wide exception that may require justification for App Store review. Certificate verification, a TLS 1.2 minimum for HTTPS clients, blocked server redirects, separate remote-image handling and offline web preview restrictions remain in place.
- Enter a daemon bearer token only in the secure field, not in the URL. Account sign-in uses the mounted browser form and checks `v1/auth/whoami` before mounting the workspace. On a multi-user server enter the Refact username and password. Choose **Sign in as server owner** only for separate HTTP Basic credentials; the standalone owner username is `refact`. Switching methods clears both fields and never resends a password. The client uses a per-connection ephemeral URLSession with redirects disabled. It remembers recent server labels and URLs, not credentials. Disconnect clears session state and drafts; it is not a server-wide session revocation.
- This is a **live client**. Send, queue, Stop, settings changes, file saves, tool decisions, App operations and browser input affect the selected project. Use the isolated fixture if you only want to explore. Mac: Return or Command–Return sends from the editor. Shift–Return or Option–Return inserts a newline. On a phone, use the toolbar menu to change surfaces.

## Alerts and iPhone → Watch sharing

Open **Alerts** from the Mac rail, iPhone Explore menu or Watch chat list. Choose questions, turn endings, reports, failures or interruptions, and pauses for review. The inbox keeps up to 64 recent events for the connected workspace. Opening an item marks it read and selects the chat, not an approval. Sensitive actions still require the appropriate client and permissions.

Questions and task reports come from `notifications`. Other alerts come from observed `history.list` state changes, not a push service. A first snapshot establishes a baseline without replaying old activity. A short turn that never appears as running in the observed history, activity outside that history, or activity during disconnection or suspension can be missed. The inbox is not an audit log. **System notifications** asks the OS for permission separately on each device. Banners contain the event type, not message contents or project names. A tap resolves only against the current session. Disconnect clears its inbox.

On iPhone the two sharing switches are independent, off by default:

- **Share recent addresses** in the connection picker sends up to eight eligible recent server or project base URLs, including project IDs. It excludes loopback, credentials, chat links and saved labels. **From iPhone** on Watch fills the address, clears the token and waits for Connect. Check the address and sign in on the Watch. Use a reachable host with a trusted certificate, not the phone’s localhost.
- **Share alert choices with Watch** under Alerts mirrors the selected categories, including an empty selection. It does not grant system notification permission. Turning it off restores Watch-local choices when the next context arrives.

WatchConnectivity sends the latest replacement context when the companion is available. Sharing is not a delivery receipt. Turning off address sharing clears suggestions on the next successful transfer, not the Watch’s own connection history. Neither switch transfers active sessions, drafts or messages. To verify a pair, use matching signed apps, compare the suggestion with the original URL, then disable each switch and check that local recents and notification permissions remain unchanged.

## Workspace

- Mac: split right with Command–backslash or down with Option–Command–backslash. Drag a tab to a pane edge to split, to the strip to reorder, or to the center to move. Focus with Option–Command–arrows or cycle with Option–Command–[ and ]. When any chat pane would be smaller than 340 × 300 points, Switch pane shows one at a time without discarding the split; widen the window to restore it. Shift–Command–Return zooms. Up to six panes can each show a chat. Focus a pane before using its controls. Workspaces can load or explicitly save chat layouts on servers that permit it. A conversation restores its own pinned Apps from the chat stream. Wide layouts display resizable splits; narrow layouts fold into named tabs. Resizing, folding and closing an App are local to the open chat tab and do not unpin it on the server. The icon rail stays visible. Control–Command–S toggles the chat list; Panes lists open chats by pane. Pin an existing browser tab, a published App or a project file to Pins until disconnect. App rail pins are independent of chat bindings. Browser pins never relaunch a URL. Project panels open next to the left rail. Drag their divider to resize or double-click it to reset.
- Mac composer: expand the multiline editor from its top right. Model, supported reasoning options, image files, permissions, latest reported context and provider usage are accessible in the composer when available. The goal row shows progress and controls. For authorized accounts, Control–backtick toggles the terminal drawer. Opening the drawer does not create a shell. Switching tabs keeps the draft and its image files; closing a tab normally releases its attachments, except while an import or unresolved operation still needs the composer.
- Mac and iPhone render user Markdown for reading, not running embedded content. Expanded pastes over 32 KiB fall back to literal text. Copy uses the original source. On Mac, hover or focus a message to reveal its menu beside the text. In narrow panes, Chat options keeps Find, Current work, agents and goal controls available beside Voice.
- iPhone: tap the conversation title for Chat options; Thread info shows the full title. Find or jump searches the loaded pages. Drag away from a streaming reply to keep reading, then use Latest to return. The composer can stack its controls at narrow widths and large text sizes. Explore switches sections. Chat settings groups model, reasoning, permissions, attachments, checkout, provider usage and compression when available. Switching checkout and applying a compression preview require confirmation. Chat options opens the terminal in a sheet. Hiding a terminal does not stop its process. Only **New terminal** asks to spawn one. The terminal uses xterm.js with an accessible line view. Browse and edit files with the native text view, find, undo, redo and version-checked Save.
- Mac and iPhone message actions: reply in a thread, follow it, mark it read or toggle emoji. Chat settings → Choose Files imports images for compatible models.
- Voice on Mac and iPhone: press the waveform and **Start call**. Requires a supported host owner, a configured Codex voice service and microphone permission. Remote Voice uses HTTPS. Spoken task proposals require explicit review before sending. The client does not automatically relay chat results to Voice. Ending the call does not cancel work already submitted.
- Mac and iPhone: use Find or jump to search loaded rows, load older pages or go to a request. Select a model by provider, name or capability. Inspect usage, create or update a goal and its plan, pause/resume/stop a goal, or expand queued messages to change priority, edit or remove them. A send while busy queues a follow-up. Edit is offered only for a short, plain message this client can match exactly. Confirmed removal returns its text to the draft. If removal is uncertain, check the queue and chat before using **Add to draft** to avoid a duplicate. Controls depend on account, chat state and server capabilities.
- Watch: select a chat, use the Digital Crown to read, **Reply** to compose, and **Answer** for supported questions. Tool calls, reasoning, approval controls, collaboration actions, Stop and workspace panels are not shown. Open a table to read beyond its three preview rows. Tap a supported image to enlarge it. Basic SVG shapes, text, straight paths, raster thumbnails, simple Mermaid sequences and linear flowcharts render locally. Tap **Interactive HTML** to open a local preview. Watch does not execute arbitrary JavaScript, fetch external images, or support the full Mermaid or SVG grammar. Unsupported graphics direct you to a larger client. Code is highlighted and expandable.

### HTML on Apple Watch

Open an assistant’s completed HTML block or a same-chat HTML artifact. Watch renders a local subset: headings, text, progress, checkboxes, ranges, disclosures and simple SVG. Scroll by touch when the Digital Crown is adjusting a slider. Local controls reset on close. They do not submit a form or run page scripts. The reader is limited to 64 KiB of HTML, 1,024 tags and 96 rows. Artifact content must be available through the ordinary authorized file read. User Markdown and unfinished fences stay code.

For inline JavaScript, keep Refact open on the paired iPhone and choose **Live preview → Send and run** on Watch. This sends the HTML itself (including any private text it contains) once, independently of the settings-sharing switches. Only confirm for content you want on that phone. A new isolated iPhone WebKit page renders it, without the workspace session or a native command bridge. External resources are blocked. The Watch receives periodic images and sends taps or page steps; this is not a full browser, keyboard, continuous video or drag input. The live page starts fresh, not from local control values. Up to 48 KiB of HTML and 48 KiB per image; large frames can fail. Closing, leaving the foreground or 12 seconds without further requests ends the phone session. It does not resume automatically.

## Recovery and large chats

- A transient foreground identity check holds requests. Retry preserves the workspace, local drafts and staged context. Disconnect, changed identity and access loss are not offline modes. Drafts are in memory, not a backup across launches.
- **Check status** requests a fresh snapshot for an uncertain submission. The same-ID retry requires unchanged content, attachments and staged context. Unlocking a draft is not proof that the earlier send failed. A pending structured answer remains blocked while its receipt is unresolved.
- A partial file listing does not prove deletion. Guarded saves require edit permission, a digest and a modification time. If a file changes, copy your draft before explicitly reloading or discarding it.
- History prepares earlier pages off the main actor and holds insertion during a gesture. The circular system loading indicator overlays the transcript. Newly inserted content fades in once, unless Reduce Motion is enabled. Returning to Latest or starting another scroll cancels reading-position correction.
- Find on Mac and iPhone searches loaded history off the main actor and shows matches in batches of 60. Load older pages to search more. Large Markdown blocks may appear as text while their rendered form is prepared. Copy uses the original message.

## Data flow and web references

The native code ports the web client's behavior rather than sharing its JavaScript runtime. Keep these contracts together when updating the server or GUI:

| Native | Reference in `../gui/src` | Contract |
| --- | --- | --- |
| `Bus` | `services/refact/eventBus/{client,protocol,store,account,variant}.ts` | One connection per workspace, keyed subscriptions, chunk validation, cursor resume, key-specific reset, credit acks, bounded slow-consumer queues and account restrictions |
| `Core/History` | `hooks/useSidebarSubscription.ts`, `hooks/useLoadMoreHistory.ts` | Separate history and activity streams; a visible list edge subscribes to the next cursor, rejecting stale pages |
| `Chat`, `Core/ConversationView` | `services/refact/chatSubscription.ts`, `features/Chat/Thread`, `components/ChatContent/LoadChatHistory.tsx` | Snapshots plus ordered deltas, streamed replies, active Python calls, lazy details and revision-checked history. Small threads load whole up to 256 rows / 1 MiB; larger ones initially fetch at least 32 recent rows when available. Detail cache: 64 entries / 8 MiB. |
| `Transcript`, `Rich` | `components/ChatContent/{ChatContentDisplayItems,toolRunGroups,transcriptProjection}.ts`, `components/Markdown` | Fold related work with status exceptions; visible history placeholders load automatically. Tool details load when opened. Native Markdown, code, tables and bounded previews. Separate offline WebKit documents for dynamic blocks, no Refact SDK in transcript HTML. |
| `Composer` | `services/refact/chatCommands.ts`, `features/Chat/Thread/versionedSettings.ts` | Confirmed sends, busy queue, stop and versioned setting updates. No silent approval. |
| `Files` | `features/Workspace/FilesPanel`, `services/refact/files.ts` | Lazy tree/search selectors, explicit path operations, text and media reads, guarded saves and conflict handling. HTML opens as source first. |
| `Apps`, `Browser` | `features/Apps`, `features/Browser`, `services/refact/browserShell` | Isolated App SDK and catalog, staged contexts, chat bindings and view leases. Browser frames come from the project runtime, not local page navigation. |

## Limits

- Web parity is incomplete. Saved layouts do not reproduce arbitrary web-only surfaces. Git, Python and agent panels show a subset of web functionality. Each mounted chat subscribes to its thread. Inactive tabs are not background transcript caches. Returning to Latest releases complete older pages beyond the 384-row / 24 MiB return window, keeping at least 36 projected rows and the recent snapshot. Scrolling back reloads them. Unlike the web virtual list, native clients keep a contiguous history while reading and do not restore measured placeholder heights between chats. Large snapshots can still cost main-thread work. Older daemons may return HTTP 401 for history/detail reads; use a daemon built with the corresponding forwarding change. The client never bypasses that check.
- Unsupported question forms still require the web UI. The native browser handles page dialogs, find, file selection and downloads with platform limits. The Apps renderer uses the shared redaction-aware capture logic, not raw window capture. On iPhone only one App is visible at once. Mac restores chat-bound Apps separately from standalone rail shortcuts. Workbook previews are bounded and do not execute formulas. Apps, HTML and full math typesetting require Mac or iPhone. Git staging and commit are available on Mac and iPhone, not the entire web Git workflow.
- Watch does not provide terminal, editable files, remote browser input or pane management. Handoff needs compatible signed apps on paired devices. Buddy, daemon management, remote push notifications, App Store distribution, device enrollment and background delivery are outside this build.
