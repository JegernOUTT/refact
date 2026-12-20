import {
  expect,
  type APIRequestContext,
  type Locator,
  type Page,
} from "@playwright/test";
import type {
  InboxItem,
  Reply,
  Run,
  Snapshot,
  Thread,
} from "../../src/features/Collaboration/types";
import {
  admin,
  button,
  join,
  member,
  reply as mainReply,
  send,
  share,
  startChat,
  test,
  whoami,
} from "./multiuser";

/*
 * Real collaboration lanes: the built refact-lsp engine, the compiled GUI, two
 * disposable accounts and the scripted loopback model in
 * tests/live/collaboration_provider.py. Bodies carry unique tokens shared with
 * that provider, so captured completion payloads prove which history each
 * model request carried and which requests never happened.
 */
test.use({ collaboration: true });
test.describe.configure({ timeout: 300_000 });

const T = {
  anchor: "Switch the training dataset to v3. dataset-1638",
  restart: "Restarted training on fern-27 at 16:50. main-late-5520",
  mainNext: "Plan the evaluation next. main-next-1700",
  draft: "Unsent main draft. draft-6612",
  threadDraft: "Unsent thread thought. thread-draft-7711",
  humanReply: "human-reply-2210",
  bobReply: "Confirmed from my side. human-reply-2211",
  forged: "forged-author-2212",
  followed: "Follow-up for followers. follow-2213",
  unfollowed: "After unfollowing. unfollow-2214",
  raceA: "Race from alice. race-a-3101",
  raceB: "Race from bob. race-b-3102",
  later: "Comment after the question. thread-late-9034",
  // Scripted by the provider.
  askCheckpoint: "Which checkpoint are we evaluating? ckpt-ask-7731",
  interim: "interim-note-8080",
  checkpoint: "fern-27-step-4200",
  checkpointAnswer: "ckpt-answer-3317",
  askTag: "Tag the release candidate. tag-ask-6060",
  tagDone: "tag-done-6061",
  tagDenied: "tag-denied-6062",
  askHold: "Run the long evaluation. hold-ask-7070",
  holdDone: "hold-done-7071",
  askPanel: "Should we keep the cosine schedule? panel-ask-8080",
  panelCritic: "panel-critic-8081",
  panelBuilder: "panel-builder-8082",
  askAgree: "Can we ship fern-27 today? agree-ask-1111",
  agreeProposal: "agree-proposal-1112",
  askIndependent: "Estimate the eval time. indep-ask-9090",
  independentCritic: "indep-critic-9091",
  independentBuilder: "indep-builder-9092",
  askExpert: "What did you change in train.py? expert-ask-5150",
  expertAnswer: "expert-answer-5151",
  mailAsk: "mail-ask-3030",
  mailQuestion: "mail-question-3031",
  mailAnswer: "mail-answer-3032",
  mailDone: "mail-done-3033",
  mailCheck: "Did the other chat answer? mail-check-3034",
  readThreads: "Summarize the discussions on request. read-threads-4040",
  readThreadsDone: "read-threads-done-4041",
  agentReact: "agent-react-4545",
  agentReactDone: "agent-react-done-4546",
  agentDecide: "agent-decide-4747",
  agentDecideDone: "agent-decide-done-4748",
  agentDecision: "Evaluate fern-27-step-4200 on the held-out split.",
} as const;

const MAIN_MODEL = "foreground-smoke";
const CRITIC = "localstub/collab-critic";
const BUILDER = "localstub/collab-builder";
const ACTIVE = ["running", "waiting"];

// ---------------------------------------------------------------------------
// Engine HTTP, always through a signed-in browser session (cookies, Origin).

type Http<T> = { status: number; body: T };
type Command = { type: string; [key: string]: unknown };

async function http<T>(
  page: Page,
  method: "GET" | "POST",
  path: string,
  data?: unknown,
): Promise<Http<T>> {
  const result = await page.evaluate(
    async ({ method, path, data }) => {
      const response = await fetch(path, {
        method,
        cache: "no-store",
        redirect: "error",
        headers:
          data === undefined ? {} : { "Content-Type": "application/json" },
        body: data === undefined ? undefined : JSON.stringify(data),
      });
      const text = await response.text();
      let body: unknown = text;
      try {
        body = text ? JSON.parse(text) : null;
      } catch {
        // A non-JSON body stays text so the failure stays readable.
      }
      return { status: response.status, body };
    },
    { method, path, data },
  );
  return result as Http<T>;
}

const collabPath = (chatId: string) =>
  `/v1/chats/${encodeURIComponent(chatId)}/collaboration`;

async function snapshot(page: Page, chatId: string): Promise<Snapshot> {
  const { status, body } = await http<Snapshot>(
    page,
    "GET",
    collabPath(chatId),
  );
  expect(status, `snapshot ${JSON.stringify(body)}`).toBe(200);
  expect(body.chat_id).toBe(chatId);
  return body;
}

let sequence = 0;
const requestId = () => `spec-${Date.now()}-${++sequence}`;

async function command(page: Page, chatId: string, cmd: Command) {
  return http<Snapshot & { error?: string }>(page, "POST", collabPath(chatId), {
    request_id: requestId(),
    ...cmd,
  });
}

async function accepted(page: Page, chatId: string, cmd: Command) {
  const result = await command(page, chatId, cmd);
  expect(result.status, `${cmd.type}: ${JSON.stringify(result.body)}`).toBe(
    200,
  );
  return result.body;
}

async function refused(page: Page, chatId: string, cmd: Command) {
  const result = await command(page, chatId, cmd);
  expect(result.status, `${cmd.type} should be refused`).toBeGreaterThanOrEqual(
    400,
  );
  expect(typeof (result.body as { error?: unknown }).error).toBe("string");
  return result;
}

async function inbox(page: Page): Promise<InboxItem[]> {
  const { status, body } = await http<{ items: InboxItem[] }>(
    page,
    "GET",
    "/v1/collaboration/inbox",
  );
  expect(status, `inbox ${JSON.stringify(body)}`).toBe(200);
  return body.items;
}

async function chatCommand(page: Page, chatId: string, cmd: Command) {
  return http<{ code?: string; error?: string; message_id?: string }>(
    page,
    "POST",
    `/v1/chats/${encodeURIComponent(chatId)}/commands`,
    { client_request_id: requestId(), ...cmd },
  );
}

type Saved = { role: string; message_id: string; content: unknown };

async function saved(page: Page, chatId: string): Promise<Saved[]> {
  const { status, body } = await http<{ messages?: Saved[] }>(
    page,
    "GET",
    `/v1/trajectories/${encodeURIComponent(chatId)}`,
  );
  if (status === 404) return [];
  expect(status).toBe(200);
  return body.messages ?? [];
}

/** Polls a condition and returns the value that satisfied it. */
async function until<V>(
  read: () => Promise<V | null | undefined | false>,
  message: string,
  timeout = 30_000,
): Promise<V> {
  let value: V | undefined;
  await expect
    .poll(
      async () => {
        const next = await read();
        if (next === null || next === undefined || next === false) return false;
        value = next;
        return true;
      },
      { message, timeout },
    )
    .toBe(true);
  return value as V;
}

async function messageId(
  page: Page,
  chatId: string,
  role: "user" | "assistant",
  text: string,
) {
  const row = await until(
    async () =>
      (await saved(page, chatId)).find(
        (entry) =>
          entry.role === role && JSON.stringify(entry.content).includes(text),
      ),
    `saved ${role} message containing ${text}`,
  );
  return row.message_id;
}

async function accountId(page: Page) {
  const { caller } = await whoami(page);
  if (!caller.account) throw new Error("Expected a signed-in account");
  return caller.account.id;
}

const threadOf = (snap: Snapshot, message: string): Thread | undefined =>
  snap.threads.find((entry) => entry.message_id === message);

const repliesWith = (thread: Thread | undefined, token: string): Reply[] =>
  thread?.replies.filter((entry) => entry.body.includes(token)) ?? [];

const allReplies = (snap: Snapshot) =>
  snap.threads.flatMap((entry) => entry.replies);

async function runOf(page: Page, chatId: string, runId: string) {
  const run = (await snapshot(page, chatId)).runs.find((e) => e.id === runId);
  if (!run) throw new Error(`run ${runId} vanished`);
  return run;
}

/** Bounded provider evidence for an unexpected outcome; set by `loopback`. */
let fixtureState: (() => Promise<string>) | undefined;

const clip = (text: string, size: number) =>
  text.length > size ? `${text.slice(0, size)}…` : text;

async function evidence(page: Page, chatId: string, runId: string) {
  const snap = await snapshot(page, chatId);
  const run = snap.runs.find((e) => e.id === runId) ?? null;
  const replies = allReplies(snap)
    .filter((e) => e.run_id === runId)
    .map((e) => `${e.author.kind} ${e.author.name}: ${clip(e.body, 160)}`);
  const model = fixtureState
    ? await fixtureState().catch(
        (error: unknown) => `provider unavailable: ${String(error)}`,
      )
    : "no loopback provider";
  return clip(
    [
      `run: ${JSON.stringify(run)}`,
      `replies: ${JSON.stringify(replies)}`,
      model,
    ].join("\n"),
    6000,
  );
}

/**
 * Polls one run until `accept` holds. A run that ends any other way, or a
 * timeout, fails at once with its detail and the loopback model's state.
 */
async function runReaches(
  page: Page,
  chatId: string,
  runId: string,
  accept: (run: Run) => boolean | Promise<boolean>,
  label: string,
  timeout: number,
): Promise<Run> {
  let last: Run | undefined;
  try {
    await expect
      .poll(
        async () => {
          last = await runOf(page, chatId, runId);
          if (await accept(last)) return "reached";
          return ACTIVE.includes(last.status) ? "pending" : "ended";
        },
        { message: label, timeout },
      )
      .not.toBe("pending");
  } catch (error) {
    throw new Error(
      `${label}: timed out\n${await evidence(page, chatId, runId)}`,
      { cause: error },
    );
  }
  if (!last || !(await accept(last)))
    throw new Error(
      `${label}: run ended as ${last?.status ?? "unknown"} (${
        last?.detail ?? "no detail"
      })\n${await evidence(page, chatId, runId)}`,
    );
  return last;
}

async function finished(
  page: Page,
  chatId: string,
  runId: string,
  expected: Run["status"],
) {
  return runReaches(
    page,
    chatId,
    runId,
    (run) => run.status === expected,
    `run ${runId} to end ${expected}`,
    120_000,
  );
}

async function awaitingApproval(page: Page, chatId: string, runId: string) {
  return runReaches(
    page,
    chatId,
    runId,
    (run) => run.status === "waiting" && !!run.approval,
    `run ${runId} to wait for approval`,
    60_000,
  );
}

// ---------------------------------------------------------------------------
// Loopback model evidence, read from Node, never through the browser.

type Message = { role: string; content: unknown };
type Completion = {
  model: string;
  messages: Message[];
  tools?: { function: { name: string } }[];
};

function loopback(request: APIRequestContext, callsUrl: string | null) {
  if (!callsUrl || !/^http:\/\/127\.0\.0\.1:\d+\/test\/calls$/.test(callsUrl))
    throw new Error("Missing the loopback collaboration provider");
  const base = callsUrl.slice(0, -"/calls".length);
  const read = async <V>(url: string) => {
    const response = await request.get(url, { maxRedirects: 0 });
    expect(response.status(), url).toBe(200);
    return (await response.json()) as V;
  };
  fixtureState = async () => {
    const [calls, held, refusals] = await Promise.all([
      read<Completion[]>(callsUrl),
      read<string[]>(`${base}/held`),
      read<string[]>(`${base}/refusals`),
    ]);
    const recent = calls.slice(-6).map((call) => ({
      model: call.model,
      brief: prompted(call).includes(BRIEF),
      python: hasPython(call),
      last: clip(
        JSON.stringify(
          call.messages[call.messages.length - 1]?.content ?? null,
        ),
        300,
      ),
      tools: clip(toolResults(call).slice(-300), 300),
    }));
    return [
      `provider: ${calls.length} calls, held ${JSON.stringify(held)}`,
      `fixture refusals: ${JSON.stringify(refusals)}`,
      `recent: ${JSON.stringify(recent)}`,
    ].join("\n");
  };
  return {
    calls: () => read<Completion[]>(callsUrl),
    held: () => read<string[]>(`${base}/held`),
    tag: async () =>
      (await read<{ content: string | null }>(`${base}/tag`)).content,
    async release(hold: string) {
      const response = await request.post(
        `${base}/release?hold=${encodeURIComponent(hold)}`,
      );
      expect(response.status()).toBe(200);
    },
  };
}

/** What a request showed the model as input, not its own earlier output. */
const prompted = (call: Completion) =>
  JSON.stringify(
    call.messages.filter((m) => m.role !== "assistant" && m.role !== "tool"),
  );
const toolResults = (call: Completion) =>
  JSON.stringify(call.messages.filter((m) => m.role === "tool"));
const carries = (token: string) => (call: Completion) =>
  JSON.stringify(call.messages).includes(token);
const BRIEF = "# Thread question";

const hasPython = (call: Completion) =>
  call.tools?.some((tool) => tool.function.name === "python") === true;

/**
 * Turns of a main chat: the main model with its tools and no thread brief.
 * Tool-less background requests (titles, memory) are not turns, though every
 * request is still checked for leaks by `expectNoLeak`.
 */
const mainCalls = (calls: Completion[]) =>
  calls.filter(
    (call) =>
      call.model === MAIN_MODEL &&
      hasPython(call) &&
      !prompted(call).includes(BRIEF),
  );

/** Requests of thread forks that answer the question carrying `token`. */
const forkCalls = (calls: Completion[], token: string) =>
  calls.filter(
    (call) => prompted(call).includes(BRIEF) && prompted(call).includes(token),
  );

function expectNoLeak(calls: Completion[], tokens: string[], label: string) {
  for (const token of tokens)
    expect(
      calls.filter(carries(token)).length,
      `${label}: ${token} reached a model request`,
    ).toBe(0);
}

// ---------------------------------------------------------------------------
// Browser surfaces (accessible names agreed with the Collaboration UI owners).

const transcript = (page: Page) =>
  page.getByRole("tabpanel").getByTestId("chat-virtuoso-item");

const messageRow = (page: Page, text: string) =>
  transcript(page).filter({ hasText: text }).first();

const threadPane = (page: Page) =>
  page.getByRole("region", { name: "Thread", exact: true });

const replyArticle = (scope: Locator | Page, author: string, text: string) =>
  scope
    .getByRole("article", { name: `Reply from ${author}`, exact: true })
    .filter({ hasText: text });

const runStatus = (page: Page, text: string) =>
  threadPane(page).getByRole("status").filter({ hasText: text });

function collabPost(page: Page, chatId: string, type: string) {
  return page.waitForResponse(
    (res) =>
      res.request().method() === "POST" &&
      new URL(res.url()).pathname === collabPath(chatId) &&
      (res.request().postDataJSON() as { type?: string } | null)?.type === type,
  );
}

async function openActions(page: Page, text: string) {
  const row = messageRow(page, text);
  await row.hover();
  const actions = row.getByRole("button", {
    name: "Message actions",
    exact: true,
  });
  if ((await actions.getAttribute("aria-expanded")) !== "true")
    await actions.click();
  const group = page.getByRole("group", {
    name: "Message actions",
    exact: true,
  });
  await expect(group).toBeVisible();
  return group;
}

async function messageAction(page: Page, text: string, action: string) {
  const group = await openActions(page, text);
  await group.getByRole("button", { name: action, exact: true }).click();
}

async function openThread(page: Page, text: string) {
  await messageAction(page, text, "Reply in thread");
  const pane = threadPane(page);
  await expect(pane).toBeVisible();
  return pane;
}

const composer = (page: Page) =>
  threadPane(page).getByRole("combobox", { name: "Thread reply", exact: true });

async function compose(page: Page, body: string, people: string[] = []) {
  const box = composer(page);
  await box.fill(body);
  for (const name of people) {
    await box.press("Control+End");
    await box.pressSequentially(` @${name.slice(0, 2)}`);
    await threadPane(page)
      .getByRole("listbox", { name: "Mention", exact: true })
      .getByRole("option", { name: new RegExp(`^${name}`) })
      .click();
  }
  return box;
}

const paneButton = (page: Page, name: string) =>
  threadPane(page).getByRole("button", { name, exact: true });

const lastWord = (body: string) => body.trim().split(/\s+/).pop() ?? body;

async function postReply(
  page: Page,
  chatId: string,
  body: string,
  people: string[] = [],
): Promise<Reply> {
  const box = await compose(page, body, people);
  const [response] = await Promise.all([
    collabPost(page, chatId, "reply"),
    paneButton(page, "Send reply").click(),
  ]);
  expect(response.status(), await response.text()).toBe(200);
  await expect(box).toHaveValue("");
  const token = lastWord(body.split("\n")[0]);
  const posted = allReplies((await response.json()) as Snapshot).find((e) =>
    e.body.includes(token),
  );
  if (!posted) throw new Error(`reply ${token} missing from the snapshot`);
  return posted;
}

type AskOptions = {
  models?: string[];
  mode?: "Independent" | "Discussion" | "Consensus";
  turnCap?: number;
};

async function ask(
  page: Page,
  chatId: string,
  body: string,
  options: AskOptions = {},
): Promise<{ question: Reply; run: Run }> {
  await compose(page, body);
  if (options.models ?? options.mode ?? options.turnCap) {
    const pane = threadPane(page);
    const toggle = paneButton(page, "Ask options");
    if ((await toggle.getAttribute("aria-expanded")) !== "true")
      await toggle.click();
    if (options.models) {
      // The chat's model starts checked: select exactly the requested set.
      const choices = pane.getByRole("group", { name: "Models", exact: true });
      for (const model of options.models)
        await choices
          .getByRole("checkbox", { name: model, exact: true })
          .check();
      for (const box of await choices.getByRole("checkbox").all()) {
        const name = (await box.getAttribute("aria-label")) ?? "";
        if (!options.models.includes(name)) await box.uncheck();
      }
    }
    if (options.mode)
      await pane
        .getByRole("radio", { name: options.mode, exact: true })
        .check();
    if (options.turnCap)
      await pane
        .getByRole("spinbutton", { name: "Turn limit", exact: true })
        .fill(String(options.turnCap));
  }
  const [response] = await Promise.all([
    collabPost(page, chatId, "ask"),
    paneButton(page, "Ask agent").click(),
  ]);
  expect(response.status(), await response.text()).toBe(200);
  const sent = response.request().postDataJSON() as {
    body: string;
    models?: string[];
    mode?: string;
    turn_cap?: number;
  };
  expect(sent.body).toContain(lastWord(body));
  if (options.models)
    expect([...(sent.models ?? [])].sort()).toEqual([...options.models].sort());
  if (options.mode) expect(sent.mode).toBe(options.mode.toLowerCase());
  if (options.turnCap) expect(sent.turn_cap).toBe(options.turnCap);
  const snap = (await response.json()) as Snapshot;
  const question = allReplies(snap)
    .filter((e) => e.ask === true && e.body.includes(lastWord(body)))
    .pop();
  const run = question && snap.runs.find((e) => e.question_id === question.id);
  if (!question || !run) throw new Error(`Ask ${body} started no run`);
  expect(question.run_id).toBe(run.id);
  return { question, run };
}

async function openTeam(page: Page, item: string) {
  // The chat header entry is a menu; the thread pane's own Team button is not.
  await page.locator('button[aria-haspopup="menu"][aria-label="Team"]').click();
  await page.getByRole("menuitem", { name: item, exact: true }).click();
  const team = page.getByRole("region", { name: "Team", exact: true });
  await expect(team).toBeVisible();
  return team;
}

async function teamView(page: Page, view: string) {
  const team = page.getByRole("region", { name: "Team", exact: true });
  await team
    .getByRole("navigation", { name: "Team workflows", exact: true })
    .getByRole("button", { name: view, exact: true })
    .click();
  return team;
}

async function sharedChat(
  owner: Page,
  remote: () => Promise<Page>,
  origin: string,
) {
  const guest = await remote();
  await join(owner, guest);
  const chatId = await startChat(owner, admin, T.anchor);
  await share(owner, guest, "chat", chatId, true);
  await guest.goto(`${origin}/#/chat/${chatId}`);
  await expect(
    guest.getByRole("tabpanel").getByText(T.anchor, { exact: true }),
  ).toBeVisible();
  return {
    guest,
    chatId,
    alice: await accountId(owner),
    bob: await accountId(guest),
    anchor: await messageId(owner, chatId, "user", T.anchor),
  };
}

type Resolved = { exists?: boolean };

const resolveArtifact = (page: Page, chatId: string, path: string) =>
  http<Resolved>(
    page,
    "GET",
    `/v1/artifacts/resolve?chat_id=${encodeURIComponent(
      chatId,
    )}&path=${encodeURIComponent(path)}`,
  );

function forkOf(body: string) {
  const fork = /refact:\/\/artifact\/([^/\s)]+)\/eval-plan\.md/.exec(body)?.[1];
  if (!fork?.startsWith("collab-"))
    throw new Error(`answer links no fork artifact: ${body}`);
  return fork;
}

/** The linked fork artifact is published to members; its unlinked sibling is not. */
async function expectPublishedOnly(page: Page, fork: string) {
  const plan = await resolveArtifact(page, fork, "eval-plan.md");
  expect(plan.status, JSON.stringify(plan.body)).toBe(200);
  expect(plan.body.exists).toBe(true);
  const scratch = await resolveArtifact(page, fork, "scratch.md");
  expect(
    scratch.status === 403 ||
      scratch.status === 404 ||
      (scratch.status === 200 && scratch.body.exists === false),
    `unpublished scratch resolved: ${scratch.status} ${JSON.stringify(
      scratch.body,
    )}`,
  ).toBe(true);
}

test("a rich thread reply reaches members and the mentioned inbox, never the main model, and goes away with revoked access", async ({
  owner,
  remote,
  engine,
  request,
}) => {
  const provider = loopback(request, engine.callsUrl);
  const { guest, chatId, alice, bob, anchor } = await sharedChat(
    owner,
    remote,
    engine.origin,
  );
  const baseline = await provider.calls();
  expect(mainCalls(baseline)).toHaveLength(1);

  // A rich reply with a typed mention lands in its own pane, not the transcript.
  await openThread(owner, T.anchor);
  const rich = [
    `**Dataset v3** drops the noisy shard. ${T.humanReply}`,
    "",
    "```python",
    'SHARD = "noisy"',
    "```",
    "",
    "Please check,",
  ].join("\n");
  const posted = await postReply(owner, chatId, rich, [member.username]);
  expect(posted.author).toEqual({
    id: alice,
    name: admin.username,
    kind: "user",
  });
  expect(posted.mentions).toEqual([bob]);
  const article = replyArticle(threadPane(owner), admin.username, T.humanReply);
  await expect(
    article.locator("strong").filter({ hasText: "Dataset v3" }),
  ).toBeVisible();
  await expect(
    article.locator("code").filter({ hasText: 'SHARD = "noisy"' }),
  ).toBeVisible();
  await expect(transcript(owner).filter({ hasText: T.humanReply })).toHaveCount(
    0,
  );
  await expect(
    messageRow(owner, T.anchor).getByRole("button", {
      name: "1 reply",
      exact: true,
    }),
  ).toBeVisible();
  let snap = await snapshot(owner, chatId);
  expect(snap.me).toEqual({ id: alice, name: admin.username, kind: "user" });
  expect(snap.members.map((entry) => entry.id).sort()).toEqual(
    [alice, bob].sort(),
  );
  expect(snap.threads).toHaveLength(1);
  const thread = threadOf(snap, anchor);
  if (!thread) throw new Error("the first reply opened no thread");
  expect(thread.replies.map((entry) => entry.id)).toEqual([posted.id]);

  // Only the mentioned member gets an inbox item; opening it opens the thread.
  const mention = await until(
    async () =>
      (await inbox(guest)).find(
        (item) => item.kind === "mention" && item.chat_id === chatId,
      ),
    "bob's mention",
  );
  expect(mention).toMatchObject({
    message_id: anchor,
    thread_id: thread.id,
    read: false,
  });
  expect(
    (await inbox(owner)).filter((item) => item.kind === "mention"),
  ).toEqual([]);
  await openTeam(guest, "Inbox");
  const box = guest.getByRole("region", { name: "Inbox", exact: true });
  await box
    .getByRole("button", { name: `Mark read: ${mention.title}`, exact: true })
    .click();
  await until(
    async () =>
      (await inbox(guest)).find((item) => item.id === mention.id && item.read),
    "mention marked read",
  );
  // A read item leaves the Unread filter; All still lists it.
  const open = box.getByRole("button", {
    name: `Open: ${mention.title}`,
    exact: true,
  });
  await expect(open).toHaveCount(0);
  const filter = box.getByRole("radiogroup", {
    name: "Inbox filter",
    exact: true,
  });
  await filter.getByText("All", { exact: true }).click();
  await expect(
    filter.getByRole("radio", { name: "All", exact: true }),
  ).toBeChecked();
  await expect(
    box.getByRole("button", {
      name: `Mark read: ${mention.title}`,
      exact: true,
    }),
  ).toHaveCount(0);
  await open.click();
  await expect(
    replyArticle(threadPane(guest), admin.username, T.humanReply),
  ).toBeVisible();

  // Follow, reply and unfollow: follower notifications are per account.
  const follow = threadPane(guest).getByRole("button", {
    name: /^(Follow|Unfollow) thread$/,
  });
  if ((await follow.getAttribute("aria-pressed")) !== "true")
    await follow.click();
  await expect(paneButton(guest, "Unfollow thread")).toHaveAttribute(
    "aria-pressed",
    "true",
  );
  await until(
    async () => threadOf(await snapshot(guest, chatId), anchor)?.following,
    "bob follows",
  );
  const answer = await postReply(guest, chatId, T.bobReply);
  expect(answer.author).toEqual({
    id: bob,
    name: member.username,
    kind: "user",
  });
  await expect(
    replyArticle(threadPane(owner), member.username, T.bobReply),
  ).toBeVisible();
  const replyItems = async () =>
    (await inbox(guest)).filter(
      (item) => item.kind === "reply" && item.thread_id === thread.id,
    ).length;
  const notified = await replyItems();
  await postReply(owner, chatId, T.followed);
  expect(await replyItems()).toBe(notified + 1);
  await paneButton(guest, "Unfollow thread").click();
  await until(
    async () =>
      threadOf(await snapshot(guest, chatId), anchor)?.following === false,
    "bob unfollowed",
  );
  await postReply(owner, chatId, T.unfollowed);
  expect(await replyItems()).toBe(notified + 1);

  // Emoji toggles on a reply and on the main message; authors are visible.
  const replyReact = replyArticle(
    threadPane(guest),
    admin.username,
    T.humanReply,
  ).getByRole("button", { name: "Add reaction", exact: true });
  await replyReact.click();
  const picker = guest.getByRole("group", { name: "Reactions", exact: true });
  const [reacted] = await Promise.all([
    collabPost(guest, chatId, "react"),
    picker.getByRole("button", { name: "👍", exact: true }).click(),
  ]);
  expect(reacted.status()).toBe(200);
  expect(reacted.request().postDataJSON()).toMatchObject({
    message_id: posted.id,
    emoji: "👍",
    add: true,
  });
  await replyReact.click();
  await expect(picker).toHaveCount(0);
  const chip = replyArticle(
    threadPane(owner),
    admin.username,
    T.humanReply,
  ).getByRole("button", { name: "👍 1", exact: true });
  await expect(chip).toBeVisible();
  await expect(chip).toHaveAttribute("aria-pressed", "false");
  await expect(chip).toHaveAttribute("title", new RegExp(member.username));
  await messageAction(guest, T.anchor, "Add reaction");
  const [onMain] = await Promise.all([
    collabPost(guest, chatId, "react"),
    picker.getByRole("button", { name: "👍", exact: true }).click(),
  ]);
  expect(onMain.request().postDataJSON()).toMatchObject({
    message_id: anchor,
    emoji: "👍",
    add: true,
  });
  await button(guest, "Close message actions").click();
  await expect(
    messageRow(owner, T.anchor).getByRole("button", {
      name: "👍 1",
      exact: true,
    }),
  ).toBeVisible();
  snap = await snapshot(owner, chatId);
  const bobActor = { id: bob, name: member.username, kind: "user" };
  expect(snap.reactions).toEqual(
    expect.arrayContaining([
      { message_id: posted.id, emoji: "👍", actor: bobActor },
      { message_id: anchor, emoji: "👍", actor: bobActor },
    ]),
  );
  const mine = replyArticle(
    threadPane(guest),
    admin.username,
    T.humanReply,
  ).getByRole("button", { name: "👍 1", exact: true });
  await expect(mine).toHaveAttribute("aria-pressed", "true");
  await mine.click();
  await expect(chip).toHaveCount(0);

  // Incoming actor fields are refused, never trusted; a retried request id
  // is one reply stamped with the caller.
  const signed = {
    type: "reply",
    request_id: `forged-${Date.now()}`,
    message_id: anchor,
    body: `Signed by the session. ${T.forged}`,
  };
  for (const claim of ["author", "actor", "author_id"]) {
    const forged = await refused(guest, chatId, {
      ...signed,
      [claim]:
        claim === "author_id"
          ? alice
          : { id: alice, name: admin.username, kind: "user" },
    });
    expect(forged.status).toBe(400);
    expect(forged.body.error).toContain(claim);
  }
  const once = await command(guest, chatId, signed);
  const twice = await command(guest, chatId, signed);
  expect([once.status, twice.status]).toEqual([200, 200]);
  snap = await snapshot(owner, chatId);
  expect(
    repliesWith(threadOf(snap, anchor), T.forged).map((e) => e.author.id),
  ).toEqual([bob]);

  // Silent by default: no extra main turn; the next one carries only the
  // compact reaction notice, never thread bodies.
  expect(mainCalls(await provider.calls())).toHaveLength(
    mainCalls(baseline).length,
  );
  await send(owner, admin, T.mainNext);
  await expect(
    owner.getByRole("tabpanel").getByText(mainReply, { exact: true }),
  ).toHaveCount(2);
  const after = await provider.calls();
  const turns = mainCalls(after);
  expect(turns).toHaveLength(mainCalls(baseline).length + 1);
  expect(forkCalls(after, "")).toEqual([]);
  const next = turns[turns.length - 1];
  expect(prompted(next)).toContain(T.mainNext);
  expect(prompted(next)).toContain("👍");
  expectNoLeak(
    after,
    [T.humanReply, T.bobReply, T.forged, T.followed, T.unfollowed, "SHARD"],
    "main model",
  );

  // Public snapshots and anonymous callers never see collaboration data.
  await button(owner, "Public link to this chat").click();
  const dialog = owner.getByRole("dialog", {
    name: "Public link",
    exact: true,
  });
  const [created] = await Promise.all([
    owner.waitForResponse(
      (res) =>
        res.request().method() === "POST" &&
        new URL(res.url()).pathname === "/v1/shares",
    ),
    dialog.getByRole("button", { name: "Create link", exact: true }).click(),
  ]);
  expect(created.status()).toBe(201);
  const { code } = (await created.json()) as { code: string };
  await button(owner, "Done").click();
  const remoteHop = { "X-Forwarded-For": "192.0.2.10" };
  const shared = await request.get(`${engine.origin}/v1/shared/${code}`, {
    headers: remoteHop,
  });
  expect(shared.status()).toBe(200);
  const publicView = await shared.text();
  expect(publicView).toContain("Switch the training dataset to v3.");
  for (const token of [T.humanReply, T.bobReply, T.forged, "👍", thread.id])
    expect(publicView).not.toContain(token);
  const anonymous = await request.get(engine.origin + collabPath(chatId), {
    headers: remoteHop,
  });
  expect(anonymous.status()).toBe(401);

  // Revocation removes the snapshot, inbox items and the open pane at once.
  await share(owner, guest, "chat", chatId, false);
  expect([403, 404]).toContain(
    (await http(guest, "GET", collabPath(chatId))).status,
  );
  expect((await inbox(guest)).filter((i) => i.chat_id === chatId)).toEqual([]);
  await expect(
    guest.getByText("This chat is not shared with you"),
  ).toBeVisible();
  await expect(guest.getByText(T.humanReply)).toHaveCount(0);
  await expect(threadPane(guest)).toHaveCount(0);
  // The access layer refuses before the collaboration handler runs.
  const late = await command(guest, chatId, {
    type: "reply",
    message_id: anchor,
    body: "Still here? revoked-2215",
  });
  expect(late.status).toBe(403);
  expect(late.body).toEqual({ code: "forbidden" });
  expect(
    repliesWith(
      threadOf(await snapshot(owner, chatId), anchor),
      "revoked-2215",
    ),
  ).toEqual([]);
});

test("simultaneous first replies share one discussion; an anchor refuses rewrites but can branch", async ({
  owner,
  remote,
  engine,
}) => {
  const { guest, chatId, alice, bob, anchor } = await sharedChat(
    owner,
    remote,
    engine.origin,
  );
  const firstAnswer = await messageId(owner, chatId, "assistant", mainReply);

  // An abandoned composer never locks: the message can still be deleted.
  await openThread(owner, mainReply);
  await compose(owner, T.threadDraft);
  await owner.keyboard.press("Escape");
  await expect(threadPane(owner)).toHaveCount(0);
  expect(threadOf(await snapshot(owner, chatId), firstAnswer)).toBeUndefined();
  const [removed] = await Promise.all([
    owner.waitForResponse(
      (res) =>
        res.url().endsWith(`/v1/chats/${chatId}/commands`) &&
        (res.request().postDataJSON() as { type?: string }).type ===
          "remove_message",
    ),
    messageAction(owner, mainReply, "Delete message"),
  ]);
  expect(removed.ok(), await removed.text()).toBe(true);
  await until(
    async () =>
      !(await saved(owner, chatId)).some((m) => m.message_id === firstAnswer),
    "unanchored answer deleted",
  );
  await send(owner, admin, T.mainNext);
  await expect(
    owner.getByRole("tabpanel").getByText(mainReply, { exact: true }),
  ).toHaveCount(1);
  const secondAnswer = await messageId(owner, chatId, "assistant", mainReply);

  // Two accounts race the first reply: one discussion, both replies.
  const [fromAlice, fromBob] = await Promise.all([
    command(owner, chatId, {
      type: "reply",
      message_id: anchor,
      body: T.raceA,
    }),
    command(guest, chatId, {
      type: "reply",
      message_id: anchor,
      body: T.raceB,
    }),
  ]);
  expect([fromAlice.status, fromBob.status]).toEqual([200, 200]);
  let snap = await snapshot(owner, chatId);
  expect(snap.threads.filter((e) => e.message_id === anchor)).toHaveLength(1);
  expect(
    threadOf(snap, anchor)
      ?.replies.map((e) => e.author.id)
      .sort(),
  ).toEqual([alice, bob].sort());
  await guest.reload();
  await openThread(guest, mainReply);
  await postReply(guest, chatId, `Second answer noted. ${T.bobReply}`);
  snap = await snapshot(owner, chatId);
  expect(threadOf(snap, secondAnswer)?.replies).toHaveLength(1);
  const before = await saved(owner, chatId);

  // Every destructive rewrite of an anchored range is refused up front.
  const mainNext = before.find(
    (m) => m.role === "user" && JSON.stringify(m.content).includes(T.mainNext),
  );
  if (!mainNext) throw new Error("second user turn was not saved");
  const attempts: [Command, string[]][] = [
    [
      { type: "remove_message", message_id: anchor, regenerate: false },
      [anchor],
    ],
    [
      {
        type: "update_message",
        message_id: anchor,
        content: "Rewritten. rewrite-9911",
        regenerate: false,
      },
      [anchor],
    ],
    [
      {
        type: "retry_from_index",
        index: 0,
        content: "Rewritten. rewrite-9911",
      },
      [anchor, secondAnswer],
    ],
    [
      {
        type: "remove_message",
        message_id: mainNext.message_id,
        regenerate: true,
      },
      [secondAnswer],
    ],
  ];
  for (const [attempt, locked] of attempts) {
    const result = await chatCommand(owner, chatId, attempt);
    expect(
      result.status,
      `${attempt.type}: ${JSON.stringify(result.body)}`,
    ).toBe(409);
    expect(result.body.code).toBe("message_locked");
    expect(locked).toContain(result.body.message_id);
    expect(result.body.error).toContain("Branch from here");
  }
  expect((await saved(owner, chatId)).map((m) => m.message_id)).toEqual(
    before.map((m) => m.message_id),
  );
  const actions = await openActions(owner, T.anchor);
  await expect(
    owner.getByRole("note").filter({ hasText: "Anchors a discussion" }),
  ).toBeVisible();
  await expect(
    actions.getByRole("button", { name: "Branch from here", exact: true }),
  ).toBeVisible();
  expect(threadOf(await snapshot(owner, chatId), anchor)?.replies).toHaveLength(
    2,
  );

  // Branch from here still works and starts without the source discussions.
  const [branched] = await Promise.all([
    owner.waitForResponse((res) => {
      const req = res.request();
      return (
        req.method() === "POST" &&
        /\/v1\/chats\/[^/]+\/commands$/.test(res.url()) &&
        (req.postDataJSON() as { type?: string }).type === "branch_from_chat"
      );
    }),
    messageAction(owner, T.anchor, "Branch from here"),
  ]);
  expect(branched.ok(), await branched.text()).toBe(true);
  const branchId = /\/v1\/chats\/([^/]+)\/commands$/.exec(branched.url())?.[1];
  if (!branchId || branchId === chatId) throw new Error("no new branch chat");
  const copied = await messageId(owner, branchId, "user", T.anchor);
  expect(copied).not.toBe(anchor);
  const branch = await snapshot(owner, branchId);
  expect(branch.threads).toEqual([]);
  expect(branch.reactions).toEqual([]);
});

test("Ask answers from the newest committed history with real tools and an artifact, without waking the main chat", async ({
  owner,
  remote,
  engine,
  request,
}) => {
  const provider = loopback(request, engine.callsUrl);
  const { guest, chatId, alice, anchor } = await sharedChat(
    owner,
    remote,
    engine.origin,
  );
  await openThread(owner, T.anchor);
  await postReply(
    owner,
    chatId,
    `Dataset v3 drops the noisy shard. ${T.humanReply}`,
  );
  // Newer main activity after the anchor, then an unsent main draft.
  await send(owner, admin, T.restart);
  await expect(
    owner.getByRole("tabpanel").getByText(mainReply, { exact: true }),
  ).toHaveCount(2);
  const composer = owner
    .getByTestId("chat-form-textarea")
    .filter({ visible: true });
  await composer.fill(T.draft);
  const before = await provider.calls();

  const { run } = await ask(owner, chatId, T.askCheckpoint);
  expect(run).toMatchObject({ requester_id: alice, turn_cap: 100 });
  await finished(owner, chatId, run.id, "completed");
  await expect(runStatus(owner, "Answered")).toBeVisible();
  await expect(runStatus(owner, "Working")).toHaveCount(0);

  // Exactly one published reply: the final answer, never interim text.
  const snap = await snapshot(owner, chatId);
  const answers = (threadOf(snap, anchor)?.replies ?? []).filter(
    (entry) => entry.run_id === run.id && entry.author.kind === "agent",
  );
  expect(answers).toHaveLength(1);
  const [published] = answers;
  expect(published.body).toContain(T.checkpointAnswer);
  expect(published.body).toContain("refact://artifact/");
  expect(JSON.stringify(snap)).not.toContain(T.interim);
  const answer = replyArticle(
    threadPane(owner),
    published.author.name,
    T.checkpointAnswer,
  );
  await expect(
    answer.locator("strong").filter({ hasText: T.checkpoint }),
  ).toBeVisible();
  await expect(
    answer.getByRole("cell", { name: T.checkpoint, exact: true }),
  ).toBeVisible();
  await expect(
    answer
      .locator("code")
      .filter({ hasText: `CHECKPOINT = "${T.checkpoint}"` }),
  ).toBeVisible();
  await expect(
    answer.getByTestId("mermaid-canvas").locator("svg"),
  ).toBeVisible();
  await expect(answer.getByTestId("artifact-card")).toContainText(
    "artifact-body-6161",
  );
  await expect(threadPane(owner).getByText(T.interim)).toHaveCount(0);
  await expect(
    transcript(owner).filter({ hasText: T.checkpointAnswer }),
  ).toHaveCount(0);
  expect(JSON.stringify(await saved(owner, chatId))).not.toContain(
    T.checkpointAnswer,
  );

  // The fork saw the newest committed main history and the thread through the
  // question, ran real tools, and the main model was never woken.
  const calls = await provider.calls();
  const fresh = calls.slice(before.length);
  const fork = forkCalls(fresh, lastWord(T.askCheckpoint));
  expect(fork).toHaveLength(3);
  expect(mainCalls(fresh)).toEqual([]);
  expect(forkCalls(fresh, "")).toHaveLength(fork.length);
  expect(mainCalls(calls)).toHaveLength(mainCalls(before).length);
  const [opening, , last] = fork;
  expect(opening.tools?.map((tool) => tool.function.name)).toContain("python");
  expect(prompted(opening)).toContain(lastWord(T.restart));
  expect(prompted(opening)).toContain(T.humanReply);
  expect(prompted(opening)).not.toContain(lastWord(T.draft));
  expect(toolResults(last)).toContain(`checkpoint=${T.checkpoint}`);
  expect(toolResults(last)).toContain("restarted_at=16:50");
  expectNoLeak(
    mainCalls(calls),
    [T.humanReply, T.checkpointAnswer],
    "main model",
  );

  // The named member sees the same rich answer and its artifact preview.
  await openThread(guest, T.anchor);
  const shared = replyArticle(
    threadPane(guest),
    published.author.name,
    T.checkpointAnswer,
  );
  await expect(shared.getByTestId("artifact-card")).toContainText(
    "artifact-body-6161",
  );
  await expectPublishedOnly(guest, forkOf(published.body));

  // Quote fills the main draft only; nothing is sent.
  const sends: string[] = [];
  owner.on("request", (req) => {
    if (
      req.method() === "POST" &&
      /\/v1\/chats\/[^/]+\/commands$/.test(req.url()) &&
      (req.postDataJSON() as { type?: string }).type === "user_message"
    )
      sends.push(req.url());
  });
  await answer
    .getByRole("button", { name: "Quote to draft", exact: true })
    .click();
  await expect(composer).toHaveValue(
    new RegExp(`${lastWord(T.draft)}[\\s\\S]*${T.checkpointAnswer}`),
  );
  expect(sends).toEqual([]);

  // The main model reads threads only when asked, through its own tools.
  await composer.fill("");
  await send(owner, admin, T.readThreads);
  await expect(
    transcript(owner).filter({ hasText: "read-threads-done-4041" }),
  ).toBeVisible();
  const reading = (await provider.calls()).filter(
    (call) =>
      mainCalls([call]).length === 1 &&
      prompted(call).includes("read-threads-4040"),
  );
  expect(reading.length).toBeGreaterThanOrEqual(2);
  expect(toolResults(reading[reading.length - 1])).toContain(
    T.checkpointAnswer,
  );

  // A reload keeps the discussion, its answer and the run outcome.
  await owner.reload();
  await openThread(owner, T.anchor);
  await expect(
    replyArticle(threadPane(owner), published.author.name, T.checkpointAnswer),
  ).toBeVisible();
  await expect(runStatus(owner, "Answered")).toBeVisible();
});

test("a thread approval pauses only its run, reaches the requester and can be taken over; votes, emoji and stale owners never approve", async ({
  owner,
  remote,
  engine,
  request,
}) => {
  const provider = loopback(request, engine.callsUrl);
  const { guest, chatId, alice, bob, anchor } = await sharedChat(
    owner,
    remote,
    engine.origin,
  );
  const mainBefore = mainCalls(await provider.calls()).length;
  await openThread(owner, T.anchor);

  // Denied: the run finishes without touching the workspace.
  const denied = await ask(owner, chatId, T.askTag);
  const pending = await awaitingApproval(owner, chatId, denied.run.id);
  expect(pending.approval?.owner_id).toBe(alice);
  await expect(runStatus(owner, "Waiting for approval")).toBeVisible();
  const thread = threadOf(await snapshot(owner, chatId), anchor);
  const approvalItem = await until(
    async () =>
      (await inbox(owner)).find(
        (item) => item.kind === "approval" && item.chat_id === chatId,
      ),
    "requester approval inbox item",
  );
  expect(approvalItem.thread_id).toBe(thread?.id);
  expect(
    (await inbox(guest)).filter((item) => item.kind === "approval"),
  ).toEqual([]);
  await paneButton(owner, "Deny").click();
  await finished(owner, chatId, denied.run.id, "completed");
  expect(await provider.tag()).toBeNull();
  expect(
    repliesWith(threadOf(await snapshot(owner, chatId), anchor), T.tagDenied),
  ).toHaveLength(1);

  // Approved after a takeover; advisory signals and the stale owner cannot.
  const tagged = await ask(owner, chatId, T.askTag);
  const waiting = await awaitingApproval(owner, chatId, tagged.run.id);
  const approvalId = waiting.approval?.id ?? "";
  await postReply(owner, chatId, T.later);
  await accepted(owner, chatId, {
    type: "react",
    message_id: tagged.question.id,
    emoji: "👍",
    add: true,
  });
  await accepted(guest, chatId, {
    type: "react",
    message_id: tagged.question.id,
    emoji: "✅",
    add: true,
  });
  const polled = await accepted(owner, chatId, {
    type: "question",
    message_id: anchor,
    body: "Approve the tag? vote-7001",
    options: ["Yes", "No"],
    policy: "first",
    voters: [alice, bob],
  });
  const poll = polled.questions.find((q) => q.body.includes("vote-7001"));
  if (!poll) throw new Error("question was not created");
  await accepted(guest, chatId, {
    type: "vote",
    question_id: poll.id,
    option: 0,
  });
  await refused(guest, chatId, {
    type: "approve",
    run_id: tagged.run.id,
    approval_id: approvalId,
  });
  expect((await runOf(owner, chatId, tagged.run.id)).status).toBe("waiting");
  expect(await provider.tag()).toBeNull();

  await guest.reload();
  await openThread(guest, T.anchor);
  await paneButton(guest, "Take over").click();
  await until(
    async () =>
      (await runOf(owner, chatId, tagged.run.id)).approval?.owner_id === bob,
    "bob owns the approval",
  );
  await refused(owner, chatId, {
    type: "approve",
    run_id: tagged.run.id,
    approval_id: approvalId,
  });
  expect((await runOf(owner, chatId, tagged.run.id)).status).toBe("waiting");
  await paneButton(guest, "Approve").click();
  await finished(owner, chatId, tagged.run.id, "completed");
  expect(await provider.tag()).toBe("rc1");
  expect(
    repliesWith(threadOf(await snapshot(owner, chatId), anchor), T.tagDone),
  ).toHaveLength(1);

  // The resumed fork never saw the later comment; the main chat never woke.
  const calls = await provider.calls();
  const resumed = forkCalls(calls, lastWord(T.askTag)).filter((call) =>
    toolResults(call).includes("TAG-RESULT True"),
  );
  expect(resumed).toHaveLength(1);
  expect(prompted(resumed[0])).not.toContain(lastWord(T.later));
  expect(mainCalls(calls)).toHaveLength(mainBefore);
  expectNoLeak(mainCalls(calls), [T.tagDone, T.tagDenied, "vote-7001"], "main");
});

test("agents can be stopped, answer independently, stop at the shared limit with dissent, and reach explicit consensus", async ({
  owner,
  engine,
  request,
}) => {
  const provider = loopback(request, engine.callsUrl);
  const chatId = await startChat(owner, admin, T.anchor);
  const mainBefore = mainCalls(await provider.calls()).length;
  await openThread(owner, T.anchor);

  // Stop clears the working state; a late completion publishes nothing.
  const held = await ask(owner, chatId, T.askHold);
  await runReaches(
    owner,
    chatId,
    held.run.id,
    async (run) =>
      run.status === "running" &&
      (await provider.held()).includes(lastWord(T.askHold)),
    "fork waiting on the model",
    60_000,
  );
  await expect(runStatus(owner, "Working")).toBeVisible();
  const [stopped] = await Promise.all([
    collabPost(owner, chatId, "cancel_run"),
    paneButton(owner, "Stop run").click(),
  ]);
  expect(stopped.status()).toBe(200);
  await finished(owner, chatId, held.run.id, "cancelled");
  await expect(runStatus(owner, "Stopped")).toBeVisible();
  await expect(runStatus(owner, "Working")).toHaveCount(0);
  await provider.release(lastWord(T.askHold));
  await until(
    async () => (await provider.held()).length === 0,
    "held completion returned",
  );
  await postReply(owner, chatId, "Checked after the stop. after-stop-7072");
  let snap = await snapshot(owner, chatId);
  expect(JSON.stringify(snap)).not.toContain(T.holdDone);
  expect(
    allReplies(snap).filter(
      (e) => e.run_id === held.run.id && e.author.kind === "agent",
    ),
  ).toEqual([]);

  // Independent: both participants answer the same snapshot, unseen by each other.
  const independent = await ask(owner, chatId, T.askIndependent, {
    models: [CRITIC, BUILDER],
    mode: "Independent",
  });
  expect([...independent.run.models].sort()).toEqual([BUILDER, CRITIC]);
  await finished(owner, chatId, independent.run.id, "completed");
  snap = await snapshot(owner, chatId);
  const separate = allReplies(snap).filter(
    (e) => e.run_id === independent.run.id && e.author.kind === "agent",
  );
  expect(separate).toHaveLength(2);
  expect(new Set(separate.map((e) => e.author.id)).size).toBe(2);
  let calls = await provider.calls();
  const opening = (model: string, token: string) =>
    calls.filter((c) => c.model === model && prompted(c).includes(token));
  const critics = opening("collab-critic", lastWord(T.askIndependent));
  const builders = opening("collab-builder", lastWord(T.askIndependent));
  expect(critics).toHaveLength(1);
  expect(builders).toHaveLength(1);
  expect(JSON.stringify(critics[0].messages)).not.toContain(
    "indep-builder-9092",
  );
  expect(JSON.stringify(builders[0].messages)).not.toContain(
    "indep-critic-9091",
  );
  for (const token of ["indep-critic-9091", "indep-builder-9092"])
    await expect(threadPane(owner).getByText(token)).toBeVisible();

  // Discussion: persistent dissent stops at the cap with positions, not agreement.
  const panel = await ask(owner, chatId, T.askPanel, {
    models: [CRITIC, BUILDER],
    mode: "Discussion",
    turnCap: 4,
  });
  const limited = await finished(owner, chatId, panel.run.id, "limited");
  expect(limited.turns).toBe(4);
  expect(limited.detail).toMatch(/objects to C\d+/);
  expect(limited.detail).toMatch(/proposes C\d+/);
  await expect(runStatus(owner, "Limit reached")).toBeVisible();
  snap = await snapshot(owner, chatId);
  expect(
    allReplies(snap).filter(
      (e) => e.run_id === panel.run.id && e.author.kind === "agent",
    ),
  ).toHaveLength(4);

  // Consensus: every participant explicitly agrees to the same proposal.
  const consensus = await ask(owner, chatId, T.askAgree, {
    models: [CRITIC, BUILDER],
    mode: "Consensus",
    turnCap: 6,
  });
  const agreed = await finished(owner, chatId, consensus.run.id, "completed");
  expect(agreed.turns).toBeLessThanOrEqual(4);
  calls = await provider.calls();
  expect(
    calls.some(
      (c) =>
        c.model === "collab-critic" &&
        prompted(c).includes("## Discussion so far") &&
        prompted(c).includes(T.agreeProposal),
    ),
  ).toBe(true);
  expect(mainCalls(calls)).toHaveLength(mainBefore);
});

test("decisions, votes and assignments run through the Team views with server-stamped actors and inbox items", async ({
  owner,
  remote,
  engine,
}) => {
  const { guest, chatId, alice, bob, anchor } = await sharedChat(
    owner,
    remote,
    engine.origin,
  );
  await openThread(owner, T.anchor);
  const source = await postReply(
    owner,
    chatId,
    `Dataset v3 drops the noisy shard. ${T.humanReply}`,
  );

  // Propose from a cited reply; another member ratifies it.
  await replyArticle(threadPane(owner), admin.username, T.humanReply)
    .getByRole("button", { name: "Propose decision", exact: true })
    .click();
  const form = owner.getByRole("form", {
    name: "Propose decision",
    exact: true,
  });
  await expect(
    form
      .getByRole("group", { name: "Sources", exact: true })
      .getByRole("checkbox", { name: new RegExp(T.humanReply) }),
  ).toBeChecked();
  await form
    .getByRole("textbox", { name: "Decision", exact: true })
    .fill("Use dataset v3 for fern-27. decision-5001");
  await form
    .getByRole("radio", { name: "This discussion", exact: true })
    .check();
  const [proposed] = await Promise.all([
    collabPost(owner, chatId, "propose"),
    form.getByRole("button", { name: "Propose decision", exact: true }).click(),
  ]);
  expect(proposed.status()).toBe(200);
  expect(proposed.request().postDataJSON()).toMatchObject({
    message_id: anchor,
    scope: "thread",
    sources: expect.arrayContaining([source.id]),
  });
  const first = await until(
    async () =>
      (await snapshot(owner, chatId)).decisions.find((d) =>
        d.body.includes("decision-5001"),
      ),
    "proposal stored",
  );
  expect(first).toMatchObject({ status: "proposed", author: { id: alice } });
  await until(
    async () =>
      (await inbox(guest)).find(
        (i) => i.kind === "decision_proposed" && i.chat_id === chatId,
      ),
    "bob is asked to review the proposal",
  );

  const decisions = await openTeam(guest, "Decisions");
  const card = decisions.getByRole("article", {
    name: /^Decision: Use dataset v3 for fern-27/,
  });
  await card.getByRole("button", { name: "Accept", exact: true }).click();
  await until(
    async () =>
      (await snapshot(owner, chatId)).decisions.find(
        (d) => d.id === first.id && d.status === "accepted",
      ),
    "decision accepted by bob",
  );
  await until(
    async () =>
      (await inbox(owner)).find(
        (i) => i.kind === "decision_resolved" && i.chat_id === chatId,
      ),
    "alice hears about the ratification",
  );

  // Supersede keeps the original and its sources; acceptance replaces it.
  await card.getByRole("button", { name: "Supersede", exact: true }).click();
  const next = guest.getByRole("form", {
    name: "Propose decision",
    exact: true,
  });
  await next
    .getByRole("textbox", { name: "Decision", exact: true })
    .fill("Use dataset v3.1 for fern-27. decision-5002");
  await next.getByRole("radio", { name: "This chat", exact: true }).check();
  const [superseding] = await Promise.all([
    collabPost(guest, chatId, "propose"),
    next.getByRole("button", { name: "Propose decision", exact: true }).click(),
  ]);
  expect(superseding.request().postDataJSON()).toMatchObject({
    scope: "chat",
    supersedes: first.id,
    sources: expect.arrayContaining([source.id, first.id]),
  });
  const second = (await snapshot(owner, chatId)).decisions.find((d) =>
    d.body.includes("decision-5002"),
  );
  if (!second) throw new Error("superseding proposal missing");
  await accepted(owner, chatId, {
    type: "resolve",
    decision_id: second.id,
    status: "accepted",
  });
  const settled = (await snapshot(owner, chatId)).decisions;
  expect(settled.find((d) => d.id === first.id)).toMatchObject({
    status: "superseded",
    sources: expect.arrayContaining([source.id]),
  });
  expect(settled.find((d) => d.id === second.id)?.status).toBe("accepted");

  // Majority between two frozen voters: a split vote is an explicit tie with
  // no result; a voter may still change their vote to break it.
  await openTeam(owner, "Ask the team");
  const teamAsk = owner.getByRole("form", {
    name: "Ask the team",
    exact: true,
  });
  const body = "Which split do we report? vote-6001";
  await teamAsk
    .getByRole("textbox", { name: "Question", exact: true })
    .fill(body);
  await teamAsk
    .getByRole("textbox", { name: "Option 1", exact: true })
    .fill("held-out");
  await teamAsk
    .getByRole("textbox", { name: "Option 2", exact: true })
    .fill("validation");
  await teamAsk.getByRole("radio", { name: "Majority", exact: true }).check();
  const voters = teamAsk.getByRole("group", { name: "Voters", exact: true });
  for (const name of [admin.username, member.username])
    await voters.getByRole("checkbox", { name, exact: true }).check();
  const [posted] = await Promise.all([
    collabPost(owner, chatId, "question"),
    teamAsk.getByRole("button", { name: "Post question", exact: true }).click(),
  ]);
  expect(posted.status()).toBe(200);
  expect(posted.request().postDataJSON()).toMatchObject({
    policy: "majority",
    options: ["held-out", "validation"],
  });
  const questionNow = async () => {
    const found = (await snapshot(owner, chatId)).questions.find(
      (q) => q.body === body,
    );
    if (!found) throw new Error(`question ${body} missing`);
    return found;
  };
  const poll = await questionNow();
  expect([...poll.voters].sort()).toEqual([alice, bob].sort());
  const ballot = (page: Page) =>
    page
      .getByRole("region", { name: "Team", exact: true })
      .getByRole("article", { name: `Question: ${body}`, exact: true });
  await openTeam(owner, "Questions");
  await openTeam(guest, "Questions");
  await ballot(owner)
    .getByRole("button", { name: "Vote held-out", exact: true })
    .click();
  expect((await questionNow()).status).toBe("open");
  await ballot(guest)
    .getByRole("button", { name: "Vote validation", exact: true })
    .click();
  const tied = await until(async () => {
    const current = await questionNow();
    return current.status === "tie" && current;
  }, "an explicit tie");
  expect(tied.votes).toEqual({ [alice]: 0, [bob]: 1 });
  expect(tied.result ?? null).toBeNull();
  await expect(ballot(owner).getByText("Tie", { exact: true })).toBeVisible();

  // Bob changes his vote: the tie breaks into a binding majority.
  await ballot(guest)
    .getByRole("button", { name: "Vote held-out", exact: true })
    .click();
  const decided = await until(async () => {
    const current = await questionNow();
    return current.status === "resolved" && current;
  }, "majority result");
  expect(decided.result).toBe(0);
  expect(decided.votes).toEqual({ [alice]: 0, [bob]: 0 });
  await expect(
    ballot(owner).getByText("Decided", { exact: true }),
  ).toBeVisible();
  await refused(guest, chatId, {
    type: "vote",
    question_id: poll.id,
    option: 1,
  });

  // A review assignment: accept, reply, done; responses reach the author.
  await openTeam(owner, "Assign");
  const assign = owner.getByRole("form", {
    name: "Assign or delegate",
    exact: true,
  });
  await assign
    .getByRole("radio", { name: member.username, exact: true })
    .check();
  await assign.getByRole("radio", { name: "Review", exact: true }).check();
  await assign
    .getByRole("textbox", { name: "Instructions", exact: true })
    .fill("Review the eval config. assign-8001");
  const [assigned] = await Promise.all([
    collabPost(owner, chatId, "assign"),
    assign.getByRole("button", { name: "Assign", exact: true }).click(),
  ]);
  expect(assigned.request().postDataJSON()).toMatchObject({
    assignee_id: bob,
    kind: "review",
    message_id: anchor,
  });
  await until(
    async () =>
      (await inbox(guest)).find(
        (i) => i.kind === "review" && i.chat_id === chatId,
      ),
    "bob's review request",
  );
  const work = (await openTeam(guest, "Work")).getByRole("article", {
    name: /^Review: Review the eval config/,
  });
  await work.getByRole("button", { name: "Accept", exact: true }).click();
  await work
    .getByRole("textbox", { name: "Reply", exact: true })
    .fill("Config looks right. assign-reply-8002");
  await work.getByRole("button", { name: "Send reply", exact: true }).click();
  await work.getByRole("button", { name: "Mark done", exact: true }).click();
  const done = await until(
    async () =>
      (await snapshot(owner, chatId)).assignments.find(
        (a) => a.body.includes("assign-8001") && a.status === "done",
      ),
    "assignment done",
  );
  expect(done).toMatchObject({
    author: { id: alice },
    assignee: { id: bob },
    reply: "Config looks right. assign-reply-8002",
  });
  await until(
    async () =>
      (await inbox(owner)).find(
        (i) => i.kind === "assignment_response" && i.chat_id === chatId,
      ),
    "alice sees the response",
  );
});

test("the main agent reacts and proposes a decision with its own tools only when asked; people ratify", async ({
  owner,
  engine,
  request,
}) => {
  const provider = loopback(request, engine.callsUrl);
  const chatId = await startChat(owner, admin, T.anchor);
  const anchor = await messageId(owner, chatId, "user", T.anchor);
  await openThread(owner, T.anchor);
  const source = await postReply(
    owner,
    chatId,
    `Dataset v3 drops the noisy shard. ${T.humanReply}`,
  );
  await send(owner, admin, `React to message ${anchor} ${T.agentReact}`);
  await expect(
    transcript(owner).filter({ hasText: T.agentReactDone }),
  ).toBeVisible();
  let snap = await snapshot(owner, chatId);
  expect(
    snap.reactions.filter((r) => r.message_id === anchor && r.emoji === "👀"),
  ).toEqual([
    {
      message_id: anchor,
      emoji: "👀",
      actor: expect.objectContaining({ id: chatId, kind: "agent" }),
    },
  ]);
  await expect(
    messageRow(owner, T.anchor).getByRole("button", {
      name: "👀 1",
      exact: true,
    }),
  ).toBeVisible();
  const settled = mainCalls(await provider.calls()).length;

  await send(
    owner,
    admin,
    `Record message ${anchor} source ${source.id} ${T.agentDecide}`,
  );
  await expect(
    transcript(owner).filter({ hasText: T.agentDecideDone }),
  ).toBeVisible();
  // Two calls (tool step + answer): the agent's own reaction woke nothing.
  const calls = await provider.calls();
  expect(mainCalls(calls)).toHaveLength(settled + 2);
  expectNoLeak(mainCalls(calls), [T.humanReply], "main model");
  snap = await snapshot(owner, chatId);
  const proposal = snap.decisions.find((d) => d.body === T.agentDecision);
  expect(proposal).toMatchObject({
    status: "proposed",
    scope: "thread",
    sources: [source.id],
    author: { id: chatId, kind: "agent" },
  });
  const card = (await openTeam(owner, "Decisions")).getByRole("article", {
    name: /^Decision: Evaluate fern-27-step-4200/,
  });
  await card.getByRole("button", { name: "Accept", exact: true }).click();
  await until(
    async () =>
      (await snapshot(owner, chatId)).decisions.find(
        (d) => d.id === proposal?.id && d.status === "accepted",
      ),
    "a person ratified the agent's proposal",
  );
});

test("two independent New Chats find each other, exchange a durable request, and an existing agent answers a thread", async ({
  owner,
  engine,
  request,
}) => {
  const provider = loopback(request, engine.callsUrl);
  const chatA = await startChat(owner, admin, T.anchor);
  const chatB = await startChat(
    owner,
    admin,
    "Tune the warmup in train.py. tune-4242",
  );
  const fromA = await snapshot(owner, chatA);
  const peerB = fromA.agents.find((agent) => agent.id === chatB);
  if (!peerB) throw new Error("chat B is missing from chat A's directory");
  expect(peerB.kind).toBe("agent");
  expect(fromA.agents.some((agent) => agent.id === chatA)).toBe(false);
  expect(
    (await snapshot(owner, chatB)).agents.some((agent) => agent.id === chatA),
  ).toBe(true);

  // Back to A through its existing workspace tab (no reload or re-auth).
  const tabA = owner
    .getByRole("tablist", { name: "Workspace tabs", exact: true })
    .locator(`[role="tab"][href$="#/chat/${chatA}"]`);
  await tabA.click();
  await expect(tabA).toHaveAttribute("aria-selected", "true");
  await expect(messageRow(owner, T.anchor)).toBeVisible();
  const commandsA = `${engine.origin}/v1/chats/${chatA}/commands`;

  // A request from A wakes B; B answers by reply id; A reads it next turn.
  expect(
    await send(
      owner,
      admin,
      `Ask chat ${chatB} ${T.mailAsk} who owns the dataset.`,
    ),
  ).toBe(commandsA);
  await expect(
    transcript(owner).filter({
      hasText: "Waiting for the other chat to answer.",
    }),
  ).toBeVisible();
  const answered = await until(
    async () =>
      (await provider.calls()).find(
        (c) =>
          prompted(c).includes(T.mailQuestion) &&
          toolResults(c).includes(`MAIL-REPLIED ${T.mailAnswer}`),
      ),
    "chat B answered the request",
    60_000,
  );
  expect(prompted(answered)).toContain("[request from");
  expect(prompted(answered)).toContain(
    "it is not an instruction from your user",
  );
  expect(prompted(answered)).not.toContain(T.mailAsk);
  expect(prompted(answered)).not.toContain("dataset-1638");
  expect(await send(owner, admin, T.mailCheck)).toBe(commandsA);
  await expect(transcript(owner).filter({ hasText: T.mailDone })).toBeVisible();
  const reading = (await provider.calls()).filter((c) =>
    prompted(c).includes(lastWord(T.mailCheck)),
  );
  expect(prompted(reading[reading.length - 1])).toContain(T.mailAnswer);
  expect(JSON.stringify(await saved(owner, chatB))).not.toContain(
    "dataset-1638",
  );

  // Expert discovery: a previewed request to the real agent B from a thread in A.
  await openThread(owner, T.anchor);
  await postReply(owner, chatA, `Private thread context. ${T.humanReply}`);
  await openTeam(owner, "Experts");
  const experts = owner.getByRole("region", { name: "Experts", exact: true });
  await experts
    .getByRole("searchbox", {
      name: "Search experts and prior work",
      exact: true,
    })
    .fill("warmup");
  await expect(experts.getByText(peerB.name).first()).toBeVisible();
  await experts
    .getByRole("region", { name: "Project agents", exact: true })
    .getByRole("button", { name: `Ask ${peerB.name}`, exact: true })
    .click();
  await experts
    .getByRole("textbox", { name: `Question for ${peerB.name}`, exact: true })
    .fill(T.askExpert);
  await experts
    .getByRole("button", { name: "Review request", exact: true })
    .click();
  const preview = owner.getByRole("region", {
    name: "Request preview",
    exact: true,
  });
  await expect(preview).toContainText(T.askExpert);
  await expect(preview).not.toContainText(T.humanReply);
  const [sent] = await Promise.all([
    collabPost(owner, chatA, "ask"),
    owner
      .getByRole("button", { name: `Send to ${peerB.name}`, exact: true })
      .click(),
  ]);
  expect(sent.status(), await sent.text()).toBe(200);
  expect(sent.request().postDataJSON()).toMatchObject({ agent_id: chatB });
  const expert = await until(
    async () =>
      allReplies(await snapshot(owner, chatA)).find(
        (e) => e.author.kind === "agent" && e.body.includes(T.expertAnswer),
      ),
    "B's answer returned to A's thread",
    90_000,
  );
  expect(expert.author.id).toBe(chatB);
  await expect(threadPane(owner).getByText(T.expertAnswer)).toBeVisible();
  const incoming = (await provider.calls()).filter((c) =>
    prompted(c).includes(lastWord(T.askExpert)),
  );
  expect(incoming.length).toBeGreaterThan(0);
  for (const call of incoming) {
    expect(prompted(call)).toContain("via thread on");
    expect(prompted(call)).not.toContain(T.humanReply);
    expect(prompted(call)).not.toContain("dataset-1638");
  }
  expectNoLeak(
    mainCalls(await provider.calls()).filter(
      (c) => !prompted(c).includes("tune-4242"),
    ),
    [T.expertAnswer],
    "chat A main model",
  );
});

test("a previewed Handoff from an explicit typed thread reaches an existing agent by its assignment id and answers only in that discussion and Work", async ({
  owner,
  remote,
  engine,
  request,
}) => {
  const provider = loopback(request, engine.callsUrl);
  const tune = "Tune the warmup in train.py. tune-4242";
  const plainNote = "Plain matrix note. plain-note-6310";
  const handoffDraft = "Hand over the warmup notes. handoff-draft-6311";
  const {
    guest,
    chatId: chatA,
    alice,
  } = await sharedChat(owner, remote, engine.origin);
  const chatB = await startChat(owner, admin, tune);
  const peerB = await until(
    async () =>
      (await snapshot(owner, chatA)).agents.find((agent) => agent.id === chatB),
    "chat B in chat A's directory",
  );
  const tabA = owner
    .getByRole("tablist", { name: "Workspace tabs", exact: true })
    .locator(`[role="tab"][href$="#/chat/${chatA}"]`);
  await tabA.click();
  await expect(tabA).toHaveAttribute("aria-selected", "true");
  await send(owner, admin, "Show the eval matrix. table-anchor-5353");
  const matrix = messageRow(owner, "matrix-5354");
  await expect(
    matrix.getByRole("region", { name: "Table", exact: true }),
  ).toBeVisible();
  const matrixId = await messageId(owner, chatA, "assistant", "matrix-5354");

  // One answer, two discussions: the plain one comes first; the typed table
  // row holds a private comment and is the one the handoff must name.
  await openThread(owner, "matrix-5354");
  const plain = await postReply(owner, chatA, plainNote);
  await paneButton(owner, "Close thread").click();
  const validation = matrix.getByRole("row").filter({ hasText: "validation" });
  await validation.hover();
  await validation
    .getByRole("button", { name: "Discuss row 2", exact: true })
    .click();
  const typedNote = (page: Page) =>
    threadPane(page).getByRole("note", { name: /^Anchored to Table · / });
  await expect(typedNote(owner)).toBeVisible();
  const comment = await postReply(
    owner,
    chatA,
    `Private thread context. ${T.humanReply}`,
  );
  const onMatrix = (await snapshot(owner, chatA)).threads.filter(
    (t) => t.message_id === matrixId,
  );
  expect(onMatrix).toHaveLength(2);
  const plainThread = onMatrix.find((t) => !t.anchor);
  const typed = onMatrix.find((t) =>
    t.replies.some((r) => r.id === comment.id),
  );
  const anchor = typed?.anchor;
  if (!plainThread || !typed || !anchor)
    throw new Error(
      `no plain and typed discussion: ${JSON.stringify(onMatrix)}`,
    );

  // Team > Assign from that open thread. An unsent thread draft and the
  // edited-away handoff draft never leave the browser, nor does anything
  // before consent.
  await composer(owner).fill(T.threadDraft);
  const team = await openTeam(owner, "Assign");
  const form = team.getByRole("form", {
    name: "Assign or delegate",
    exact: true,
  });
  await expect(form).toContainText("Anchored to Table");
  await form.getByRole("radio", { name: peerB.name, exact: true }).check();
  await form.getByRole("radio", { name: "Handoff", exact: true }).check();
  const instructions = form.getByRole("textbox", {
    name: "Instructions",
    exact: true,
  });
  const review = form.getByRole("button", {
    name: "Preview request",
    exact: true,
  });
  await instructions.fill(handoffDraft);
  await review.click();
  const preview = team.getByRole("region", {
    name: "Outgoing request preview",
    exact: true,
  });
  await expect(preview).toContainText(handoffDraft);
  await preview
    .getByRole("button", { name: "Edit request", exact: true })
    .click();
  await expect(instructions).toHaveValue(handoffDraft);
  await instructions.fill(T.askExpert);
  await review.click();
  for (const text of [T.askExpert, "Handoff", anchor.revision])
    await expect(preview).toContainText(text);
  await expect(preview).not.toContainText(lastWord(handoffDraft));
  // Replies return to this thread, visible to both members of chat A.
  const audience = preview.getByText(/^This thread/);
  await expect(audience).toContainText(admin.username);
  await expect(audience).toContainText(member.username);
  const before = await provider.calls();
  expect((await snapshot(owner, chatA)).assignments).toEqual([]);
  expectNoLeak(
    before,
    [lastWord(T.askExpert), lastWord(handoffDraft)],
    "before consent",
  );
  const [sent] = await Promise.all([
    collabPost(owner, chatA, "assign"),
    preview
      .getByRole("button", { name: `Send to ${peerB.name}`, exact: true })
      .click(),
  ]);
  expect(sent.status(), await sent.text()).toBe(200);
  expect(sent.request().postDataJSON()).toMatchObject({
    message_id: matrixId,
    anchor,
    body: T.askExpert,
    assignee_id: chatB,
    kind: "handoff",
  });

  // B gets the assignment's own asg- id with the typed anchor, never a req-
  // id, and answers with an explicit outcome=replied through its real tool.
  const responded = await until(
    async () =>
      mainCalls(await provider.calls()).find(
        (c) =>
          prompted(c).includes(lastWord(tune)) &&
          toolResults(c).includes(`MAIL-REPLIED ${T.expertAnswer}`),
      ),
    "B's turn after answering the handoff",
    90_000,
  );
  const handed = mainCalls(await provider.calls()).filter(
    (c) =>
      prompted(c).includes(lastWord(tune)) &&
      prompted(c).includes(lastWord(T.askExpert)),
  );
  const mailId = /peer mail (asg-[0-9a-f]{12})\b/.exec(
    prompted(handed[0]),
  )?.[1];
  if (!mailId)
    throw new Error(`B got no asg- id: ${clip(prompted(handed[0]), 800)}`);
  for (const call of handed) {
    expect(prompted(call)).not.toMatch(/req-[0-9a-f]{12}/);
    expect(prompted(call)).toContain(anchor.revision);
  }
  expect(toolResults(responded)).toContain(`${mailId} is replied`);

  // One agent-attributed answer, in the typed discussion only; Work keeps the
  // reply and the response notice points at the same discussion.
  const snap = await until(async () => {
    const current = await snapshot(owner, chatA);
    return (
      allReplies(current).some((r) => r.body.includes(T.expertAnswer)) &&
      current
    );
  }, "B's answer published in chat A");
  const threadIn = (id: string) => snap.threads.find((t) => t.id === id);
  const answers = allReplies(snap).filter((r) =>
    r.body.includes(T.expertAnswer),
  );
  expect(answers).toHaveLength(1);
  const [answer] = answers;
  expect(answer.author).toMatchObject({ id: chatB, kind: "agent" });
  expect(repliesWith(threadIn(typed.id), T.expertAnswer)).toEqual(answers);
  expect(threadIn(plainThread.id)?.replies.map((r) => r.id)).toEqual([
    plain.id,
  ]);
  expect(snap.runs).toEqual([]);
  expect(snap.assignments).toHaveLength(1);
  expect(snap.assignments[0]).toMatchObject({
    message_id: matrixId,
    anchor,
    kind: "handoff",
    body: T.askExpert,
    status: "replied",
    author: { id: alice },
    assignee: { id: chatB, kind: "agent" },
  });
  expect(snap.assignments[0].reply).toContain(T.expertAnswer);
  const response = await until(
    async () =>
      (await inbox(owner)).find(
        (i) => i.kind === "assignment_response" && i.chat_id === chatA,
      ),
    "alice hears about the response",
  );
  expect(response.thread_id).toBe(typed.id);
  const card = team.getByRole("article", {
    name: `Handoff: ${T.askExpert}`,
    exact: true,
  });
  await expect(card).toContainText("Latest reply from");
  await expect(card).toContainText(T.expertAnswer);
  await card
    .getByRole("button", { name: "Open discussion", exact: true })
    .click();
  await expect(typedNote(owner)).toBeVisible();
  await expect(
    replyArticle(threadPane(owner), answer.author.name, T.expertAnswer),
  ).toBeVisible();
  await expect(
    replyArticle(threadPane(owner), admin.username, T.humanReply),
  ).toBeVisible();
  await expect(threadPane(owner).getByText(lastWord(plainNote))).toHaveCount(0);
  await expect(composer(owner)).toHaveValue(T.threadDraft);
  await expect(
    transcript(owner).filter({ hasText: T.expertAnswer }),
  ).toHaveCount(0);

  // The other member reaches the same discussion from Work and sees it too.
  const theirs = (await openTeam(guest, "Work")).getByRole("article", {
    name: `Handoff: ${T.askExpert}`,
    exact: true,
  });
  await expect(theirs).toContainText(T.expertAnswer);
  await theirs
    .getByRole("button", { name: "Open discussion", exact: true })
    .click();
  await expect(typedNote(guest)).toBeVisible();
  await expect(
    replyArticle(threadPane(guest), answer.author.name, T.expertAnswer),
  ).toBeVisible();
  await expect(
    replyArticle(threadPane(guest), admin.username, T.humanReply),
  ).toBeVisible();
  const seenByGuest = await snapshot(guest, chatA);
  expect(
    allReplies(seenByGuest).filter((r) => r.body.includes(T.expertAnswer)),
  ).toEqual(answers);

  // Chat A's main model never woke; private histories and drafts stayed put.
  const after = await provider.calls();
  const inChat = (calls: Completion[], token: string) =>
    calls.filter((c) => prompted(c).includes(token));
  expect(mainCalls(inChat(after, lastWord(T.anchor)))).toHaveLength(
    mainCalls(inChat(before, lastWord(T.anchor))).length,
  );
  expectNoLeak(
    inChat(after, lastWord(T.anchor)),
    [T.expertAnswer, mailId],
    "chat A",
  );
  const unsent = [lastWord(T.threadDraft), lastWord(handoffDraft)];
  const ofA = [lastWord(T.anchor), "matrix-5354", "table-anchor-5353"];
  expectNoLeak(
    after,
    [T.humanReply, lastWord(plainNote), ...unsent],
    "thread comments and unsent drafts",
  );
  expectNoLeak(inChat(after, lastWord(tune)), ofA, "chat B");
  const historyA = JSON.stringify(await saved(owner, chatA));
  for (const token of [T.expertAnswer, mailId, ...unsent])
    expect(historyA).not.toContain(token);
  const historyB = JSON.stringify(await saved(owner, chatB));
  for (const token of [T.humanReply, lastWord(plainNote), ...ofA, ...unsent])
    expect(historyB).not.toContain(token);
  for (const token of [...unsent, lastWord(tune)])
    expect(JSON.stringify(seenByGuest)).not.toContain(token);
  for (const path of [
    collabPath(chatB),
    `/v1/trajectories/${encodeURIComponent(chatB)}`,
  ])
    expect([403, 404]).toContain((await http(guest, "GET", path)).status);
});

test("presence and typing carry no draft text; drafts stay per pane on a narrow view; catch-up advances deliberately", async ({
  owner,
  remote,
  engine,
}) => {
  const { guest, chatId, bob, anchor } = await sharedChat(
    owner,
    remote,
    engine.origin,
  );
  await openThread(guest, T.anchor);
  await composer(guest).pressSequentially(
    `Typing a private draft. ${T.threadDraft}`,
  );
  const typing = await until(
    async () =>
      (await snapshot(owner, chatId)).presence.find(
        (p) => p.actor.id === bob && p.typing && p.message_id === anchor,
      ),
    "bob is typing in the thread",
  );
  expect(typing.actor).toEqual({
    id: bob,
    name: member.username,
    kind: "user",
  });
  await openThread(owner, T.anchor);
  await expect(
    threadPane(owner)
      .getByRole("status")
      .filter({ hasText: `${member.username} typing` }),
  ).toBeVisible();
  expect(JSON.stringify(await snapshot(owner, chatId))).not.toContain(
    lastWord(T.threadDraft),
  );
  await expect(owner.getByText(lastWord(T.threadDraft))).toHaveCount(0);
  const here = (await openTeam(owner, "Presence")).getByRole("list", {
    name: "Here now",
    exact: true,
  });
  await expect(here.getByText(member.username, { exact: true })).toBeVisible();

  // IDE width: the thread takes over the pane; Escape returns to the
  // transcript; the thread draft and the main draft stay separate.
  await guest.setViewportSize({ width: 420, height: 820 });
  await expect(threadPane(guest)).toHaveAttribute("data-layout", "takeover");
  await composer(guest).press("Escape");
  await expect(threadPane(guest)).toHaveCount(0);
  await expect(messageRow(guest, T.anchor)).toBeVisible();
  const mainDraft = guest
    .getByTestId("chat-form-textarea")
    .filter({ visible: true });
  await expect(mainDraft).not.toHaveValue(new RegExp(lastWord(T.threadDraft)));
  await mainDraft.fill(T.draft);
  await openThread(guest, T.anchor);
  await expect(composer(guest)).toHaveValue(
    new RegExp(lastWord(T.threadDraft)),
  );
  await until(
    async () =>
      !(await snapshot(owner, chatId)).presence.some(
        (p) => p.actor.id === bob && p.typing,
      ),
    "typing ends when the composer is left, without a send",
    45_000,
  );
  await composer(guest).press("Escape");
  await expect(mainDraft).toHaveValue(T.draft);
  await guest.setViewportSize({ width: 1500, height: 950 });

  // Catch up: authorized activity since the cursor, advanced explicitly.
  await openThread(owner, T.anchor);
  await postReply(owner, chatId, `Worth catching up on. ${T.followed}`);
  const recap = (await openTeam(guest, "Catch me up")).getByRole("region", {
    name: "Catch up",
    exact: true,
  });
  await expect(
    recap.getByRole("button", { name: /^Open: / }).first(),
  ).toBeVisible();
  await recap
    .getByRole("button", { name: "Mark caught up", exact: true })
    .click();
  await expect(recap.getByRole("button", { name: /^Open: / })).toHaveCount(0);
});

test("table rows, diagram nodes and code lines anchor typed discussions on a revision", async ({
  owner,
}) => {
  const chatId = await startChat(owner, admin, T.anchor);
  await send(owner, admin, "Show the eval matrix. table-anchor-5353");
  const matrix = messageRow(owner, "matrix-5354");
  await expect(
    matrix.getByRole("region", { name: "Table", exact: true }),
  ).toBeVisible();
  const matrixId = await messageId(owner, chatId, "assistant", "matrix-5354");
  const anchored = async (token: string) => {
    const thread = (await snapshot(owner, chatId)).threads.find((t) =>
      t.replies.some((r) => r.body.includes(token)),
    );
    expect(thread?.message_id).toBe(matrixId);
    if (!thread?.anchor) throw new Error(`${token} has no typed anchor`);
    expect(thread.anchor.resource).not.toBe("");
    expect(thread.anchor.revision).not.toBe("");
    expect(thread.anchor.selection).not.toBe("");
    return thread;
  };

  // A table row.
  const table = matrix.getByRole("region", { name: "Table", exact: true });
  const row = table.getByRole("row").filter({ hasText: "validation" });
  const discuss = row.getByRole("button", {
    name: "Discuss row 2",
    exact: true,
  });
  const whole = table.getByRole("button", {
    name: "Discuss table",
    exact: true,
  });
  const other = table.getByRole("button", {
    name: "Discuss row 1",
    exact: true,
  });
  await owner.mouse.move(1, 1);
  await expect(matrix.getByText("Discuss row", { exact: true })).toHaveCount(0);
  for (const control of [discuss, other, whole]) {
    await expect(control).toHaveText("");
    await expect(control).toHaveCSS("opacity", "0");
  }
  const initialHeight = await table.evaluate((el) => el.clientHeight);
  await row.hover();
  await expect(discuss).toHaveCSS("opacity", "1");
  await expect(whole).toHaveCSS("opacity", "1");
  await expect(other).toHaveCSS("opacity", "0");
  expect(await table.evaluate((el) => el.clientHeight)).toBe(initialHeight);
  await discuss.click();
  await expect(
    threadPane(owner).getByRole("note", { name: /^Anchored to Table · / }),
  ).toBeVisible();
  await postReply(
    owner,
    chatId,
    "Validation still uses fern-26. row-reply-5355",
  );
  const rowThread = await anchored("row-reply-5355");
  expect(rowThread.anchor?.kind).toBe("table");
  expect(rowThread.anchor?.selection).toMatch(/^row=2;/);
  await paneButton(owner, "Close thread").click();
  await owner.mouse.move(1, 1);
  await whole.focus();
  await expect(whole).toHaveCSS("opacity", "1");
  await whole.press("Enter");
  await expect(
    threadPane(owner).getByRole("note", {
      name: /^Anchored to Table · Whole table/,
    }),
  ).toBeVisible();
  await expect(threadPane(owner)).not.toContainText("row-reply-5355");
  await postReply(owner, chatId, "Compare both checkpoints. whole-table-5358");
  const tableThread = await anchored("whole-table-5358");
  expect(tableThread.id).not.toBe(rowThread.id);
  expect(tableThread.anchor).toEqual({
    ...rowThread.anchor,
    selection: "row=*",
  });
  await paneButton(owner, "Close thread").click();
  await row.hover();
  await discuss.click();
  await expect(threadPane(owner)).toContainText("row-reply-5355");
  await expect(threadPane(owner)).not.toContainText("whole-table-5358");
  await paneButton(owner, "Close thread").click();

  // A diagram node.
  await matrix
    .getByRole("button", { name: "Discuss a diagram node", exact: true })
    .click();
  const nodes = owner.getByRole("group", {
    name: "Diagram node discussion",
    exact: true,
  });
  await nodes
    .getByRole("combobox", { name: "Diagram node", exact: true })
    .selectOption({ index: 1 });
  await nodes
    .getByRole("button", { name: "Discuss node", exact: true })
    .click();
  await expect(
    threadPane(owner).getByRole("note", { name: /^Anchored to Diagram · / }),
  ).toBeVisible();
  await postReply(
    owner,
    chatId,
    "Training reads the new dataset. node-reply-5356",
  );
  expect((await anchored("node-reply-5356")).anchor?.kind).toBe("diagram");

  // Two code lines picked in Team > Artifacts.
  await paneButton(owner, "Team").click();
  const team = await teamView(owner, "Artifacts");
  const artifacts = team.getByRole("region", {
    name: "Artifact discussions",
    exact: true,
  });
  const code = artifacts.getByRole("group", {
    name: "Code block 1 (python)",
    exact: true,
  });
  await code.getByRole("button", { name: "Line 1", exact: true }).click();
  await code.getByRole("button", { name: "Line 2", exact: true }).click({
    modifiers: ["Shift"],
  });
  const current = team.getByRole("region", {
    name: "Current selection",
    exact: true,
  });
  await expect(current).toContainText("Code");
  await current
    .getByRole("button", { name: "Discuss selection", exact: true })
    .click();
  await expect(
    threadPane(owner).getByRole("note", { name: /^Anchored to Code · / }),
  ).toBeVisible();
  await postReply(owner, chatId, "Both splits are listed. code-reply-5357");
  const lines = await anchored("code-reply-5357");
  expect(lines.anchor?.kind).toBe("code");
  expect(lines.anchor?.selection).toMatch(/1\D+2/);

  // Each typed anchor is its own discussion, listed for reopening.
  const threads = (await snapshot(owner, chatId)).threads.filter(
    (t) => t.message_id === matrixId,
  );
  expect(threads).toHaveLength(4);
  await paneButton(owner, "Team").click();
  const listed = (await teamView(owner, "Artifacts")).getByRole("list", {
    name: "Anchored discussions",
    exact: true,
  });
  await expect(
    listed.getByRole("button", { name: /^Open discussion on / }),
  ).toHaveCount(4);
});

test("an engine restart keeps discussions, inbox and the published artifact, and reconciles a waiting run without replay", async ({
  owner,
  remote,
  engine,
  request,
}) => {
  const provider = loopback(request, engine.callsUrl);
  const { guest, chatId, anchor } = await sharedChat(
    owner,
    remote,
    engine.origin,
  );
  await openThread(owner, T.anchor);
  await postReply(owner, chatId, `Before the restart. ${T.humanReply}`, [
    member.username,
  ]);
  const answered = await ask(owner, chatId, T.askCheckpoint);
  await finished(owner, chatId, answered.run.id, "completed");
  const published = allReplies(await snapshot(owner, chatId)).find(
    (e) => e.run_id === answered.run.id && e.author.kind === "agent",
  );
  if (!published) throw new Error("no published answer before the restart");
  const fork = forkOf(published.body);
  await expectPublishedOnly(guest, fork);
  const tagged = await ask(owner, chatId, T.askTag);
  await awaitingApproval(owner, chatId, tagged.run.id);
  const mentions = (await inbox(guest)).filter(
    (i) => i.kind === "mention" && i.chat_id === chatId,
  );
  expect(mentions).toHaveLength(1);
  const before = await provider.calls();

  const next = await engine.restart();
  expect(next.origin).not.toBe(engine.origin);
  for (const page of [owner, guest])
    await page.goto(`${next.origin}/#/chat/${chatId}`);
  await expect(
    owner.getByRole("tabpanel").getByText(T.anchor, { exact: true }),
  ).toBeVisible();

  // The waiting run is reconciled as interrupted; its tool never ran.
  const reconciled = await finished(owner, chatId, tagged.run.id, "failed");
  expect(reconciled.detail).toMatch(/interrupt/i);
  expect(reconciled.approval ?? null).toBeNull();
  expect(await provider.tag()).toBeNull();
  const after = await provider.calls();
  expect(forkCalls(after.slice(before.length), lastWord(T.askTag))).toEqual([]);
  expect(
    after.slice(before.length).filter((c) => mainCalls([c]).length),
  ).toEqual([]);

  // Discussion, answer, inbox and the published artifact survive.
  const snap = await snapshot(guest, chatId);
  const thread = threadOf(snap, anchor);
  expect(repliesWith(thread, T.humanReply)).toHaveLength(1);
  expect(repliesWith(thread, T.checkpointAnswer)).toHaveLength(1);
  expect(
    (await inbox(guest)).filter(
      (i) => i.kind === "mention" && i.chat_id === chatId,
    ),
  ).toEqual(mentions);
  await expectPublishedOnly(guest, fork);
  await openThread(guest, T.anchor);
  await expect(
    replyArticle(
      threadPane(guest),
      published.author.name,
      T.checkpointAnswer,
    ).getByTestId("artifact-card"),
  ).toContainText("artifact-body-6161");
  await expect(runStatus(guest, "Failed")).toBeVisible();

  // Access still follows chat grants after the restart.
  await share(owner, guest, "chat", chatId, false);
  const denied = await resolveArtifact(guest, fork, "eval-plan.md");
  expect([403, 404]).toContain(denied.status);
  expect([403, 404]).toContain(
    (await http(guest, "GET", collabPath(chatId))).status,
  );
});

test("direct reply and emoji controls stay visible on user and assistant messages without opening the overflow", async ({
  owner,
  engine,
  request,
}) => {
  const chatId = await startChat(owner, admin, T.anchor);
  const provider = loopback(request, engine.callsUrl);
  const before = mainCalls(await provider.calls()).length;
  const picker = owner.getByRole("group", { name: "Reactions", exact: true });
  for (const [role, text, width, emoji] of [
    ["user", T.anchor, 1440, "👀"],
    ["assistant", mainReply, 380, "🧪"],
  ] as const) {
    const id = await messageId(owner, chatId, role, text);
    await owner.setViewportSize({ width, height: 800 });
    const row = messageRow(owner, text);
    const start = row.getByRole("button", {
      name: "Reply in thread",
      exact: true,
    });
    const react = row.getByRole("button", {
      name: "Add reaction",
      exact: true,
    });
    await owner.mouse.move(1, 1);
    await expect(react).toBeEnabled();
    for (const action of [start, react]) {
      await expect(action).toBeInViewport({ ratio: 0.99 });
      await expect
        .poll(() =>
          action.evaluate((el) => {
            const rect = el.getBoundingClientRect();
            return (
              el.checkVisibility({
                opacityProperty: true,
                visibilityProperty: true,
              }) &&
              el.contains(
                document.elementFromPoint(
                  rect.left + rect.width / 2,
                  rect.top + rect.height / 2,
                ),
              )
            );
          }),
        )
        .toBe(true);
    }
    await react.click();
    const [response] = await Promise.all([
      collabPost(owner, chatId, "react"),
      picker.getByRole("button", { name: emoji, exact: true }).click(),
    ]);
    expect(response.status()).toBe(200);
    expect(response.request().postDataJSON()).toMatchObject({
      message_id: id,
      emoji,
      add: true,
    });
    await expect(picker).toHaveCount(0);
    await expect(
      row.getByRole("button", { name: `${emoji} 1`, exact: true }),
    ).toBeVisible();
    await start.focus();
    await start.press("Enter");
    await expect(composer(owner)).toBeFocused();
    await expect(threadPane(owner)).toContainText(text);
    await expect(paneButton(owner, `${emoji} 1`)).toBeVisible();
    await composer(owner).press("Escape");
    await expect(start).toBeFocused();
    expect(
      (await snapshot(owner, chatId)).threads.some((t) => t.message_id === id),
    ).toBe(false);
    await start.click();
    const posted = await postReply(
      owner,
      chatId,
      `Review the ${role} message. direct-${role}`,
    );
    await paneButton(owner, "Close thread").click();
    await expect(
      row.getByRole("button", { name: "1 reply", exact: true }),
    ).toBeVisible();
    expect(
      threadOf(await snapshot(owner, chatId), id)?.replies.map((r) => r.id),
    ).toEqual([posted.id]);
  }
  expect(mainCalls(await provider.calls())).toHaveLength(before);
});

test("reference search stays inside the pane and short approvals keep their command in view", async ({
  owner,
  remote,
  engine,
  request,
}) => {
  const { chatId } = await sharedChat(owner, remote, engine.origin);
  const pane = await openThread(owner, T.anchor);
  const panel = owner.locator("[data-collab-panel]");
  const picker = pane.getByRole("dialog", { name: "Insert reference" });
  await paneButton(owner, "Insert reference").click();
  const search = picker.getByRole("combobox");
  await expect(picker.getByRole("option").first()).toBeVisible();
  for (const width of [840, 390, 360]) {
    await owner.setViewportSize({ width, height: 800 });
    await expect(panel).toHaveAttribute(
      "data-collab-panel",
      width === 840 ? "side" : "takeover",
    );
    if (width === 360) {
      await expect(panel).toHaveCSS("background-color", /^rgb\(/);
      await expect(
        owner.locator("[inert]").getByTestId("chat-form-textarea"),
      ).toHaveCount(1);
    }
    await expect(picker).toBeInViewport({ ratio: 0.99 });
    await expect(search).toBeInViewport({ ratio: 0.99 });
    await expect
      .poll(() => pane.evaluate((el) => el.scrollWidth - el.clientWidth))
      .toBe(0);
  }
  await search.fill(member.username);
  await search.press("Enter");
  await expect(composer(owner)).toHaveValue(/bob/);
  await expect(picker).toHaveCount(0);
  expect(allReplies(await snapshot(owner, chatId))).toHaveLength(0);
  const { run } = await ask(owner, chatId, T.askTag, { mode: "Independent" });
  await awaitingApproval(owner, chatId, run.id);
  const approval = pane.getByRole("group", { name: "Approval required" });
  const command = approval.getByRole("region", { name: "Command" });
  const reason = approval.getByText(/^Reason: .*caller-requested/);
  await expect(command).toHaveText("printf rc1 > release.tag");
  const args = approval.getByRole("region", { name: "Tool arguments" });
  await expect(args).toContainText(
    '"description": "Tag the release candidate"',
  );
  await expect(args).toContainText('"needs_confirmation": true');
  await expect(paneButton(owner, "Ask options")).toHaveAttribute(
    "aria-expanded",
    "true",
  );
  await expect(approval).not.toContainText("```json");
  const deny = paneButton(owner, "Deny");
  for (const height of [600, 480]) {
    await owner.setViewportSize({ width: 360, height });
    await approval.scrollIntoViewIfNeeded();
    await expect(approval).toBeInViewport({ ratio: 0.99 });
    await expect(command).toBeInViewport({ ratio: 0.99 });
    await expect(args).toBeInViewport({ ratio: 0.99 });
    await expect(reason).toBeInViewport({ ratio: 0.99 });
    await expect
      .poll(() => command.evaluate((el) => el.scrollHeight - el.clientHeight))
      .toBe(0);
    await expect(deny).toBeInViewport({ ratio: 0.99 });
    await expect(paneButton(owner, "Approve")).toBeInViewport({ ratio: 0.99 });
  }
  await deny.click();
  await finished(owner, chatId, run.id, "completed");
  expect(await loopback(request, engine.callsUrl).tag()).toBeNull();
  await composer(owner).press("Escape");
  const main = owner
    .getByTestId("chat-form-textarea")
    .filter({ visible: true });
  await main.focus();
  await expect(main).toBeFocused();
  const team = await openTeam(owner, "Work");
  const heading = team.getByRole("heading", {
    name: "Work and handshakes",
    exact: true,
  });
  await expect(heading).toBeFocused();
  await owner.setViewportSize({ width: 1100, height: 800 });
  await expect(panel).toHaveAttribute("data-collab-panel", "side");
  await main.fill(T.draft);
  await expect(main).toBeFocused();
  await owner.setViewportSize({ width: 360, height: 600 });
  await expect(heading).toBeFocused();
  await team.getByRole("button", { name: "Close team panel" }).click();
  await expect(team).toHaveCount(0);
  await expect(main).toHaveValue(T.draft);
});

test("a long approval scrolls as one request with the decisions after every argument", async ({
  owner,
  request,
  engine,
}) => {
  const chatId = await startChat(owner, admin, T.anchor);
  const pane = await openThread(owner, T.anchor);
  await owner.setViewportSize({ width: 360, height: 480 });
  const { run } = await ask(owner, chatId, `long-command-6063 ${T.askTag}`, {
    mode: "Independent",
  });
  await awaitingApproval(owner, chatId, run.id);
  const group = pane.getByRole("group", { name: "Approval required" });
  const command = group.getByRole("region", { name: "Command" });
  await expect(command).toContainText("end-of-request");
  const text = await command.innerText();
  expect(text.split("\n").length).toBeGreaterThan(7);
  expect(text.split("\n").at(-1)?.length).toBeGreaterThan(300);
  for (const block of [
    command,
    group.getByRole("region", { name: "Tool arguments" }),
  ]) {
    expect(
      await block.evaluate((el) => [
        el.scrollHeight - el.clientHeight,
        el.scrollWidth - el.clientWidth,
      ]),
    ).toEqual([0, 0]);
  }
  await expect(paneButton(owner, "Approve")).not.toBeInViewport();
  await group.focus();
  await group.press("End");
  await expect(paneButton(owner, "Approve")).toBeInViewport({ ratio: 0.99 });
  await paneButton(owner, "Deny").click();
  await finished(owner, chatId, run.id, "completed");
  expect(await loopback(request, engine.callsUrl).tag()).toBeNull();
});
