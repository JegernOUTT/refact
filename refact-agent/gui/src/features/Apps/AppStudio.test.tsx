import { http, HttpResponse } from "msw";
import { afterEach, expect, it, vi } from "vitest";
import { act } from "react-dom/test-utils";
import { setUpStore } from "../../app/store";
import { server } from "../../utils/mockServer";
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "../../utils/test-utils";
import {
  appsApi,
  isAppRecord,
  type CatalogApp,
} from "../../services/refact/apps";
import { AppsCatalog } from "./AppsCatalog";
import { APP_STUDIO_SMOKE_DEADLINE_MS } from "./appStudioDiagnostics";
import {
  availableSlug,
  describeCapabilityCounts,
  marketplaceEntries,
  renamePackage,
  reviewExportedPackage,
  summarizeCapabilities,
} from "./appMarketplace";
import type { AppPackage } from "./appStudioCommands";

type HappyWindow = Window & {
  happyDOM?: { settings: { disableJavaScriptEvaluation: boolean } };
};
const happy = (window as HappyWindow).happyDOM;
if (happy) happy.settings.disableJavaScriptEvaluation = true;

vi.mock("./appDocument", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./appDocument")>();
  return {
    ...actual,
    buildAppDocument: (
      options: Parameters<typeof actual.buildAppDocument>[0],
    ) =>
      actual
        .buildAppDocument(options)
        .replace(/<script>/g, '<script type="application/x-test">'),
  };
});

const stores: ReturnType<typeof setUpStore>[] = [];
afterEach(async () => {
  cleanup();
  for (const store of stores.splice(0)) {
    await Promise.all(store.dispatch(appsApi.util.getRunningMutationsThunk()));
    store.dispatch(appsApi.util.resetApiState());
  }
  vi.useRealTimers();
  vi.restoreAllMocks();
});

const manifest = (appId = "app-1", name = "Board") => ({
  schema_version: 1 as const,
  app_id: appId,
  name,
  description: "",
  icon: null,
  entrypoint: "ui/index.html",
  sources: [],
  actions: [],
  permissions: [],
});
const catalogApp = (
  revision = "draft-1",
  active: string | null = "pub-0",
): CatalogApp => ({
  slug: "board",
  manifest: manifest(),
  revision,
  active_revision: active,
});
const record = (
  revision: string,
  appId = "app-1",
  name = "Board",
  active: string | null = null,
) => ({
  slug: appId === "app-1" ? "board" : "test-board",
  manifest: manifest(appId, name),
  revision,
  active_revision: active,
  files: ["app.json", "ui/index.html"],
});
const pkg = {
  format: "refact.app-bundle",
  version: 1,
  source_revision: "draft-1",
  files: {
    "app.json": { text: "{}" },
    "ui/index.html": { text: "<p>Board</p>" },
  },
};
const diffResult = (revision = "draft-1") => ({
  slug: "board",
  app_id: "app-1",
  draft_revision: revision,
  published_revision: "pub-0",
  files: [
    { path: "ui/index.html", status: "modified", old_size: 10, new_size: 20 },
  ],
  manifest_fields: ["sources"],
  declarations: [{ kind: "sources", id: "feed", status: "added" }],
  permissions: {
    added: [
      {
        scope: "sources/feed",
        permission: { type: "network", origin: "https://api.example.com" },
      },
    ],
    removed: [{ scope: "app", permission: { type: "chat_write" } }],
  },
  requires_review: true,
});

type Reply = { body: unknown; status?: number };
type Handler = (command: Record<string, unknown>, count: number) => Reply;
const ok =
  (body: unknown): Handler =>
  () => ({ body });

function engine(handlers: Record<string, Handler>) {
  const commands: Record<string, unknown>[] = [];
  const urls: URL[] = [];
  const counts = new Map<string, number>();
  server.use(
    http.post("*/v1/apps/commands", async ({ request }) => {
      const command = (await request.json()) as Record<string, unknown>;
      commands.push(command);
      urls.push(new URL(request.url));
      const action = String(command.action);
      const count = (counts.get(action) ?? 0) + 1;
      counts.set(action, count);
      const handler = handlers[action] as Handler | undefined;
      if (!handler)
        return HttpResponse.json(
          { error: `unexpected ${action}` },
          { status: 400 },
        );
      const reply = handler(command, count);
      return HttpResponse.json(reply.body as Record<string, unknown>, {
        status: reply.status ?? 200,
      });
    }),
  );
  return {
    commands,
    urls,
    actions: () => commands.map((command) => command.action),
    of: (action: string) =>
      commands.filter((command) => command.action === action),
  };
}

const previewHandler: Handler = (command) => ({
  body: { html: "<main>Board</main>", revision: command.expected_revision },
});

function renderCatalog(apps: CatalogApp[], chatId?: string) {
  const store = setUpStore({
    config: {
      host: "web",
      lspPort: 9494,
      lspUrl: "http://127.0.0.1:9494",
      themeProps: {},
    },
  });
  stores.push(store);
  const props = {
    apps,
    chatId,
    loading: false,
    unavailable: false,
    error: false,
    onRetry: vi.fn(),
    onOpen: vi.fn(),
    onNavigate: vi.fn(),
  };
  const view = render(<AppsCatalog {...props} />, { store });
  return {
    ...view,
    setApps: (next: CatalogApp[]) =>
      view.rerender(<AppsCatalog {...props} apps={next} />),
  };
}

async function openStudio(view: ReturnType<typeof renderCatalog>) {
  await view.user.click(
    screen.getByRole("button", { name: "Studio for Board" }),
  );
  expect(
    screen.getByRole("heading", { name: "Studio — Board" }),
  ).toBeInTheDocument();
  return screen.findByTitle<HTMLIFrameElement>("Board preview");
}

function frameChannel(frame: HTMLIFrameElement) {
  const match = /"channel":"([a-z0-9]+)"/.exec(
    frame.getAttribute("srcdoc") ?? "",
  );
  if (!match) throw new Error("channel missing from generated document");
  return match[1];
}

async function request(
  frame: HTMLIFrameElement,
  id: string,
  method: string,
  params: unknown,
) {
  const target = frame.contentWindow;
  if (!target) throw new Error("iframe window missing");
  const post = vi.spyOn(target, "postMessage");
  fromFrame(frame, { type: "refact-app", kind: "request", id, method, params });
  await waitFor(() =>
    expect(
      post.mock.calls.some(
        ([data]) =>
          isAppRecord(data) && data.kind === "response" && data.id === id,
      ),
    ).toBe(true),
  );
  const response = post.mock.calls
    .map(([data]) => data as unknown)
    .find((data) => isAppRecord(data) && data.id === id);
  return isAppRecord(response) ? response : {};
}

function fromFrame(frame: HTMLIFrameElement, data: Record<string, unknown>) {
  const source = frame.contentWindow;
  if (!source) throw new Error("iframe window missing");
  act(() => {
    window.dispatchEvent(
      new MessageEvent("message", {
        source,
        origin: "null",
        data: { v: 1, channel: frameChannel(frame), generation: 1, ...data },
      }),
    );
  });
}

it("creates a template draft without publishing and previews it in the credential-free sandbox", async () => {
  const api = engine({
    templates: ok({
      templates: [
        {
          id: "test-explorer",
          name: "Test Explorer",
          description: "Import test results.",
        },
        { id: "notebook", name: "Session Notebook", description: "Notes." },
      ],
    }),
    create: (command) => ({
      body: record("rev-1", "app-new", String(command.name)),
    }),
    scaffold: () => ({ body: record("rev-2", "app-new", "Test Board") }),
    preview: previewHandler,
  });
  const view = renderCatalog([], "owner");
  expect(screen.getByText(/No apps yet/)).toHaveTextContent("New app");
  await view.user.click(screen.getByRole("button", { name: "New app" }));
  expect(screen.getByRole("heading", { name: "New app" })).toBeInTheDocument();
  expect(
    await screen.findByRole("radio", { name: /Test Explorer/ }),
  ).toBeChecked();
  await view.user.click(screen.getByRole("button", { name: "Create draft" }));
  expect(screen.getByText("Enter a name.")).toBeInTheDocument();
  await view.user.type(screen.getByLabelText("Name"), "Test Board");
  expect(screen.getByLabelText("Folder slug")).toHaveValue("test-board");
  await view.user.clear(screen.getByLabelText("Folder slug"));
  await view.user.type(screen.getByLabelText("Folder slug"), "-bad");
  await view.user.click(screen.getByRole("button", { name: "Create draft" }));
  expect(screen.getByText(/lowercase letters/)).toBeInTheDocument();
  expect(api.of("create")).toHaveLength(0);
  await view.user.clear(screen.getByLabelText("Folder slug"));
  await view.user.type(screen.getByLabelText("Folder slug"), "test-board");
  await view.user.click(
    screen.getByRole("radio", { name: /Session Notebook/ }),
  );
  await view.user.click(screen.getByRole("button", { name: "Create draft" }));
  expect(
    await screen.findByRole("heading", { name: "Studio — Test Board" }),
  ).toBeInTheDocument();
  const frame =
    await screen.findByTitle<HTMLIFrameElement>("Test Board preview");
  expect(api.commands).toEqual([
    { action: "templates" },
    { action: "create", slug: "test-board", name: "Test Board" },
    {
      action: "scaffold",
      app_id: "app-new",
      expected_revision: "rev-1",
      template: "notebook",
    },
    { action: "preview", app_id: "app-new", expected_revision: "rev-2" },
  ]);
  expect(
    api.urls.every((url) => url.searchParams.get("chat_id") === "owner"),
  ).toBe(true);
  expect(frame).toHaveAttribute("sandbox", "allow-scripts");
  expect(frame).toHaveAttribute("referrerpolicy", "no-referrer");
  expect(frame).toHaveAttribute("allow", "");
  const srcdoc = frame.getAttribute("srcdoc") ?? "";
  expect(srcdoc).toContain("connect-src 'none'");
  expect(srcdoc).toContain("refact-app-diagnostic");
  expect(srcdoc).toContain("<main>Board</main>");
  expect(screen.getByText("Not published")).toBeInTheDocument();
});

it("keeps a created draft honest when the template fails and retries only the template", async () => {
  const api = engine({
    templates: ok({
      templates: [{ id: "notebook", name: "Notebook", description: "" }],
    }),
    create: () => ({ body: record("rev-1", "app-new", "Test Board") }),
    scaffold: (_command, count) =>
      count === 1
        ? { body: { error: "unknown App template" }, status: 400 }
        : { body: record("rev-2", "app-new", "Test Board") },
    preview: previewHandler,
  });
  const view = renderCatalog([]);
  await view.user.click(screen.getByRole("button", { name: "New app" }));
  await screen.findByRole("radio", { name: /Notebook/ });
  await view.user.type(screen.getByLabelText("Name"), "Test Board");
  await view.user.click(screen.getByRole("button", { name: "Create draft" }));
  expect(
    await screen.findByText(
      "Draft “Test Board” was created, but the template could not be applied: unknown App template",
    ),
  ).toBeInTheDocument();
  expect(screen.getByLabelText("Name")).toBeDisabled();
  expect(
    screen.getByRole("button", { name: "Open draft in studio" }),
  ).toBeInTheDocument();
  await view.user.click(screen.getByRole("button", { name: "Retry template" }));
  expect(
    await screen.findByRole("heading", { name: "Studio — Test Board" }),
  ).toBeInTheDocument();
  expect(api.of("create")).toHaveLength(1);
  expect(api.of("scaffold")).toEqual([
    {
      action: "scaffold",
      app_id: "app-new",
      expected_revision: "rev-1",
      template: "notebook",
    },
    {
      action: "scaffold",
      app_id: "app-new",
      expected_revision: "rev-1",
      template: "notebook",
    },
  ]);
});

it("publishes only the validated, reviewed and confirmed pinned revision", async () => {
  const api = engine({
    preview: previewHandler,
    validate: () => ({
      body: {
        slug: "board",
        app_id: "app-1",
        revision: "draft-1",
        valid: true,
        problems: [],
      },
    }),
    diff: () => ({ body: diffResult() }),
    publish: () => ({
      body: { app_id: "app-1", revision: "draft-1", manifest: manifest() },
    }),
  });
  const view = renderCatalog([catalogApp()]);
  await openStudio(view);
  await view.user.click(screen.getByRole("tab", { name: "Publish" }));
  const publish = screen.getByRole("button", {
    name: "Publish revision draft-1",
  });
  expect(publish).toBeDisabled();
  expect(publish).toHaveAccessibleDescription("Validate this revision first.");
  await view.user.click(screen.getByRole("button", { name: "Validate" }));
  await waitFor(() =>
    expect(publish).toHaveAccessibleDescription(
      "Review the changes for this revision first.",
    ),
  );
  await view.user.click(screen.getByRole("button", { name: "Review changes" }));
  const permissions = await screen.findByRole("region", {
    name: "Permission changes",
  });
  expect(permissions).toHaveTextContent(
    "AddedNetwork access to https://api.example.comSource feed",
  );
  expect(permissions).toHaveTextContent("RemovedWrite to chatsApp");
  expect(
    screen.getByRole("region", { name: "Declaration changes" }),
  ).toHaveTextContent("Sources");
  expect(screen.getByRole("note")).toHaveTextContent(
    "Declared permissions never grant access",
  );
  expect(
    screen.getByRole("region", { name: "File changes" }),
  ).toHaveTextContent("1 modified");
  expect(publish).toBeDisabled();
  expect(api.of("publish")).toHaveLength(0);
  await view.user.click(screen.getByRole("checkbox", { name: /I reviewed/ }));
  expect(publish).toBeEnabled();
  await view.user.click(publish);
  expect(
    await screen.findByText(
      "Published revision draft-1. Open it from the catalog.",
    ),
  ).toBeInTheDocument();
  expect(api.of("publish")).toEqual([
    { action: "publish", app_id: "app-1", expected_revision: "draft-1" },
  ]);
  expect(publish).toBeDisabled();
  expect(publish).toHaveAccessibleDescription(
    "This revision is already published.",
  );
  expect(screen.getByText("Published")).toBeInTheDocument();
});

it("blocks publishing on validation problems", async () => {
  engine({
    preview: previewHandler,
    validate: () => ({
      body: {
        slug: "board",
        app_id: "app-1",
        revision: "draft-1",
        valid: false,
        problems: [{ path: "app.json", message: "duplicate action_id" }],
      },
    }),
    diff: () => ({ body: diffResult() }),
  });
  const view = renderCatalog([catalogApp()]);
  await openStudio(view);
  await view.user.click(screen.getByRole("tab", { name: "Checks" }));
  await view.user.click(screen.getByRole("button", { name: "Validate draft" }));
  const problems = await screen.findByRole("list", {
    name: "Validation problems",
  });
  expect(problems).toHaveTextContent("app.jsonduplicate action_id");
  expect(screen.getByText("Draft has problems")).toBeInTheDocument();
  await view.user.click(screen.getByRole("tab", { name: "Publish" }));
  await view.user.click(screen.getByRole("button", { name: "Review changes" }));
  await screen.findByRole("region", { name: "Permission changes" });
  await view.user.click(screen.getByRole("checkbox", { name: /I reviewed/ }));
  const publish = screen.getByRole("button", {
    name: "Publish revision draft-1",
  });
  expect(publish).toBeDisabled();
  expect(publish).toHaveAccessibleDescription(
    "Fix the validation problems before publishing.",
  );
});

it("surfaces revision conflicts and re-pins only when the user loads the latest draft", async () => {
  const api = engine({
    preview: previewHandler,
    validate: (command) =>
      command.expected_revision === "draft-1"
        ? {
            body: { error: "draft validation revision conflict" },
            status: 409,
          }
        : {
            body: {
              slug: "board",
              app_id: "app-1",
              revision: "draft-2",
              valid: true,
              problems: [],
            },
          },
  });
  const view = renderCatalog([catalogApp()]);
  await openStudio(view);
  await view.user.click(screen.getByRole("tab", { name: "Checks" }));
  await view.user.click(screen.getByRole("button", { name: "Validate draft" }));
  expect(
    await screen.findByText(/draft validation revision conflict/),
  ).toHaveTextContent("catalog has not reported a newer draft");
  view.setApps([catalogApp("draft-2")]);
  expect(
    await screen.findByText(/The draft changed outside the studio/),
  ).toHaveTextContent("now draft-2");
  expect(screen.getByText("Draft draft-1")).toBeInTheDocument();
  await view.user.click(
    screen.getByRole("button", { name: "Load latest draft" }),
  );
  expect(screen.getByText("Draft draft-2")).toBeInTheDocument();
  await view.user.click(screen.getByRole("button", { name: "Validate draft" }));
  expect(await screen.findByText("Draft is valid")).toBeInTheDocument();
  expect(api.of("validate").map((item) => item.expected_revision)).toEqual([
    "draft-1",
    "draft-2",
  ]);
});

it("exports portable packages without state and imports into the pinned draft", async () => {
  const api = engine({
    preview: previewHandler,
    export_package: (_command, count) => ({
      body: count === 1 ? pkg : { ...pkg, state: { secret: "DO-NOT-SAVE" } },
    }),
    import_package: () => ({ body: record("draft-2") }),
    validate: () => ({
      body: { app_id: "app-1", revision: "draft-2", valid: true, problems: [] },
    }),
  });
  const blobs: Blob[] = [];
  vi.spyOn(URL, "createObjectURL").mockImplementation((blob) => {
    if (blob instanceof Blob) blobs.push(blob);
    return "blob:package";
  });
  vi.spyOn(URL, "revokeObjectURL").mockImplementation(() => undefined);
  const view = renderCatalog([catalogApp()]);
  await openStudio(view);
  await view.user.click(screen.getByRole("tab", { name: "Package" }));
  await view.user.click(screen.getByRole("button", { name: "Export package" }));
  const exported = await screen.findByRole("region", {
    name: "Export package",
  });
  expect(await within(exported).findByText("Package ready.")).toBeVisible();
  expect(exported).toHaveTextContent("2 files");
  expect(exported).toHaveTextContent("app state excluded");
  await view.user.click(screen.getByRole("button", { name: "Download JSON" }));
  expect(blobs).toHaveLength(1);
  expect(JSON.parse(await blobs[0].text())).toEqual(pkg);
  await view.user.click(screen.getByRole("button", { name: "Export again" }));
  expect(
    await screen.findByText(
      "Export refused: The package contains app state. Packages must exclude state.",
    ),
  ).toBeInTheDocument();
  expect(within(exported).queryByText("Package ready.")).toBeNull();
  expect(screen.queryByText(/DO-NOT-SAVE/)).toBeNull();

  const importer = screen.getByRole("region", { name: "Import package" });
  const paste = within(importer).getByLabelText("Or paste package JSON");
  const importButton = within(importer).getByRole("button", {
    name: "Import into draft",
  });
  await view.user.click(paste);
  await view.user.paste(JSON.stringify({ ...pkg, state: { x: 1 } }));
  expect(
    within(importer).getByText(/The package contains app state/),
  ).toBeInTheDocument();
  expect(importButton).toBeDisabled();
  await view.user.clear(paste);
  await view.user.paste(JSON.stringify(pkg));
  expect(within(importer).getByText("Package is valid.")).toBeInTheDocument();
  await view.user.click(importButton);
  expect(
    await screen.findByText(
      /Imported the package\. The draft is now revision draft-2/,
    ),
  ).toBeInTheDocument();
  expect(api.of("import_package")).toEqual([
    {
      action: "import_package",
      app_id: "app-1",
      expected_revision: "draft-1",
      package: pkg,
    },
  ]);
  expect(screen.getByText("Draft draft-2")).toBeInTheDocument();
  await view.user.click(screen.getByRole("tab", { name: "Checks" }));
  await view.user.click(screen.getByRole("button", { name: "Validate draft" }));
  await screen.findByText("Draft is valid");
  expect(api.of("validate")[0]).toMatchObject({ expected_revision: "draft-2" });
});

it("runs the smoke check in a fresh sandbox, refuses host requests and reports errors", async () => {
  const api = engine({ preview: previewHandler });
  const view = renderCatalog([catalogApp()]);
  const preview = await openStudio(view);
  expect(
    await request(preview, "c1", "ready", { sdkVersion: "1.0.0" }),
  ).toMatchObject({
    ok: true,
    result: { app_id: "app-1", state: null, revision: 0 },
  });
  expect(
    await request(preview, "c2", "state.set", { state: { draft: 1 } }),
  ).toMatchObject({ ok: true, result: { state: { draft: 1 }, revision: 1 } });
  expect(
    await request(preview, "c3", "context.stage", {
      text: "private selection",
      label: "Selection",
    }),
  ).toMatchObject({ ok: false, error: { code: "preview_blocked" } });
  expect(
    await request(preview, "c4", "capability", {
      op: "resource",
      params: { resource: "agents" },
    }),
  ).toMatchObject({ ok: false, error: { code: "preview_blocked" } });
  const activity = screen.getByRole("region", { name: "Preview activity" });
  expect(activity).toHaveTextContent("Blocked capability “resource”");
  expect(activity).toHaveTextContent(
    "State saved in the preview only (revision 1).",
  );
  expect(activity).toHaveTextContent(
    "Blocked context staging “Selection”: the preview has no host access.",
  );
  expect(activity).not.toHaveTextContent("private selection");

  await view.user.click(screen.getByRole("tab", { name: "Checks" }));
  await view.user.click(
    screen.getByRole("button", { name: "Run smoke check" }),
  );
  const smoke =
    await screen.findByTitle<HTMLIFrameElement>("Board smoke check");
  expect(smoke).toHaveAttribute("sandbox", "allow-scripts");
  expect(smoke.getAttribute("srcdoc")).toContain('"smoke":true');
  expect(frameChannel(smoke)).not.toBe(frameChannel(preview));
  await request(smoke, "c1", "ready", { sdkVersion: "1.0.0" });
  expect(
    await request(smoke, "c2", "action.request", {
      name: "save",
      payload: { secret: 1 },
    }),
  ).toMatchObject({ ok: false, error: { code: "preview_blocked" } });
  fromFrame(smoke, {
    type: "refact-app-diagnostic",
    kind: "error",
    source: "error",
    message: "TypeError: rows is undefined",
    line: 4,
  });
  fromFrame(smoke, {
    type: "refact-app-diagnostic",
    kind: "report",
    controls: 3,
    clicked: 3,
    elements: 12,
    text: 40,
  });
  const result = await screen.findByTestId("apps-studio-smoke-result");
  expect(result).toHaveTextContent("Smoke check failed.");
  expect(
    within(result).getByRole("list", { name: "Smoke check errors" }),
  ).toHaveTextContent("Error: TypeError: rows is undefined (line 4)");
  expect(
    within(result).getByRole("list", { name: "Blocked host requests" }),
  ).toHaveTextContent("Blocked action request “save”");
  expect(result).toHaveTextContent("Clicked 3 of 3 controls.");
  expect(screen.queryByTitle("Board smoke check")).toBeNull();
  expect(api.actions()).toEqual(["preview"]);

  await view.user.click(screen.getByRole("button", { name: "Run again" }));
  const second =
    await screen.findByTitle<HTMLIFrameElement>("Board smoke check");
  await request(second, "c1", "ready", { sdkVersion: "1.0.0" });
  fromFrame(second, {
    type: "refact-app-diagnostic",
    kind: "report",
    controls: 0,
    clicked: 0,
    elements: 3,
    text: 5,
  });
  await waitFor(() =>
    expect(screen.getByTestId("apps-studio-smoke-result")).toHaveTextContent(
      "Smoke check passed.",
    ),
  );
  expect(screen.getByTestId("apps-studio-smoke-result")).toHaveTextContent(
    "No buttons, toggles or tabs found to exercise.",
  );
  await view.user.click(screen.getByRole("tab", { name: "Publish" }));
  expect(
    screen.getByRole("list", { name: "Publish checklist" }),
  ).toHaveTextContent("Smoke check (advisory)Passed");
});

it.each([
  { hidden: true, width: 0, height: 0 },
  { hidden: true, width: 262, height: 190 },
  { hidden: false, width: 0, height: 240 },
  { hidden: false, width: 360, height: 0 },
])(
  "never reports a layout pass for an unmeasurable smoke frame ($width × $height, hidden: $hidden)",
  async ({ hidden, width, height }) => {
    engine({ preview: previewHandler });
    const view = renderCatalog([catalogApp()]);
    await openStudio(view);
    await view.user.click(screen.getByRole("tab", { name: "Checks" }));
    await view.user.click(
      screen.getByRole("button", { name: "Run smoke check" }),
    );
    const smoke =
      await screen.findByTitle<HTMLIFrameElement>("Board smoke check");
    await request(smoke, "c1", "ready", { sdkVersion: "1.0.0" });
    if (hidden)
      await view.user.click(screen.getByRole("tab", { name: "Publish" }));
    fromFrame(smoke, {
      type: "refact-app-diagnostic",
      kind: "audit",
      width,
      height,
      scrollWidth: width,
      headings: 1,
      landmarks: 1,
      issues: [],
    });
    fromFrame(smoke, {
      type: "refact-app-diagnostic",
      kind: "report",
      controls: 1,
      clicked: 1,
      elements: 5,
      text: 12,
    });
    if (!hidden)
      await view.user.click(screen.getByRole("tab", { name: "Publish" }));
    expect(
      screen.getByRole("list", { name: "Publish checklist" }),
    ).toHaveTextContent("Smoke check (advisory)Incomplete; see Checks");
    await view.user.click(screen.getByRole("tab", { name: "Checks" }));
    const result = await screen.findByTestId("apps-studio-smoke-result");
    expect(result).not.toHaveTextContent(
      `Fits the ${width} × ${height} px viewport.`,
    );
    expect(result).toHaveTextContent("Layout could not be measured");
    expect(result).not.toHaveTextContent("Smoke check passed.");
  },
);

it("fails a smoke check that never reports within the deadline", async () => {
  engine({ preview: previewHandler });
  const view = renderCatalog([catalogApp()]);
  await openStudio(view);
  await view.user.click(screen.getByRole("tab", { name: "Checks" }));
  vi.useFakeTimers({ shouldAdvanceTime: true });
  fireEvent.click(screen.getByRole("button", { name: "Run smoke check" }));
  expect(screen.getByTitle("Board smoke check")).toBeInTheDocument();
  act(() => {
    vi.advanceTimersByTime(APP_STUDIO_SMOKE_DEADLINE_MS + 1);
  });
  const result = screen.getByTestId("apps-studio-smoke-result");
  expect(result).toHaveTextContent(
    "Smoke check failed: it did not finish within 8 s.",
  );
  expect(result).toHaveTextContent(
    "The app never completed the SDK handshake.",
  );
});

it("runs a user interaction script at chosen viewport and theme with app-reported evidence", async () => {
  const api = engine({ preview: previewHandler });
  const view = renderCatalog([catalogApp()]);
  const preview = await openStudio(view);
  expect(preview).toHaveAttribute("data-preview-width", "fit");

  const previewPanel = () =>
    within(screen.getByRole("tabpanel", { name: "Preview" }));
  const checksPanel = () =>
    within(screen.getByRole("tabpanel", { name: "Checks" }));
  await view.user.click(
    previewPanel().getByRole("radio", { name: "Wide 1024 px" }),
  );
  const wide = screen.getByTitle<HTMLIFrameElement>("Board preview");
  expect(wide).toBe(preview);
  expect(wide).toHaveAttribute("data-preview-width", "1024");
  expect(wide).toHaveAttribute("width", "1024");
  await view.user.click(
    previewPanel().getByRole("radio", { name: "Dark theme" }),
  );
  const dark = await waitFor(() => {
    const frame = screen.getByTitle<HTMLIFrameElement>("Board preview");
    expect(frame).not.toBe(preview);
    return frame;
  });
  expect(dark).toHaveAttribute("data-preview-appearance", "dark");
  expect(dark.getAttribute("srcdoc")).toContain(
    'data-refact-appearance="dark"',
  );
  expect(dark).toHaveAttribute("sandbox", "allow-scripts");

  await view.user.click(screen.getByRole("tab", { name: "Checks" }));
  expect(
    checksPanel().getByRole("radio", { name: "Dark theme" }),
  ).toBeChecked();
  await view.user.click(
    checksPanel().getByRole("radio", { name: "Narrow 360 px" }),
  );
  const scriptBox = screen.getByLabelText("Interaction script (optional)");
  fireEvent.change(scriptBox, { target: { value: "click #add\nhover #x" } });
  expect(screen.getByText(/^Line 2: unknown step\./)).toBeInTheDocument();
  expect(scriptBox).toHaveAttribute("aria-invalid", "true");
  expect(
    screen.getByRole("button", { name: "Run smoke check" }),
  ).toBeDisabled();
  fireEvent.change(scriptBox, {
    target: { value: "click #add\nexpect count li.row 2 within 2s" },
  });
  expect(screen.getByText(/2 steps ready\./)).toBeInTheDocument();
  await view.user.click(
    screen.getByRole("button", { name: "Run smoke check" }),
  );
  const smoke =
    await screen.findByTitle<HTMLIFrameElement>("Board smoke check");
  expect(smoke).toHaveAttribute("sandbox", "allow-scripts");
  expect(smoke).toHaveAttribute("data-preview-width", "360");
  expect(smoke).toHaveAttribute("data-preview-appearance", "dark");
  const srcdoc = smoke.getAttribute("srcdoc") ?? "";
  expect(srcdoc).toContain("Content-Security-Policy");
  expect(srcdoc).toContain('"audit":true');
  expect(srcdoc).toContain(
    '"script":[{"action":"click","selector":"#add","timeoutMs":1000}',
  );
  expect(scriptBox).toBeDisabled();
  await request(smoke, "c1", "ready", { sdkVersion: "1.0.0" });
  const diag = (fields: Record<string, unknown>) =>
    fromFrame(smoke, { type: "refact-app-diagnostic", ...fields });
  diag({
    kind: "audit",
    width: 360,
    height: 240,
    scrollWidth: 512,
    headings: 0,
    landmarks: 1,
    issues: [{ rule: "img_alt", count: 1, examples: ["img.logo"] }],
  });
  diag({ kind: "step", index: 0, ok: true, ms: 12 });
  diag({ kind: "step", index: 7, ok: true, ms: 1 });
  diag({
    kind: "step",
    index: 1,
    ok: false,
    ms: 2003,
    detail: 'Expected 2 matches for "li.row", found 1 after 2000 ms.',
  });
  diag({ kind: "report", controls: 1, clicked: 1, elements: 9, text: 20 });

  const result = await screen.findByTestId("apps-studio-smoke-result");
  expect(result).toHaveTextContent(
    "Smoke check failed. Interaction step 2 failed.",
  );
  expect(screen.getByTestId("apps-studio-smoke-evidence")).toHaveTextContent(
    "App-reported at narrow 360 px viewport, dark theme.",
  );
  expect(screen.getByTestId("apps-studio-smoke-evidence")).toHaveTextContent(
    "not independent verification",
  );
  const steps = within(result).getByRole("list", { name: "Interaction steps" });
  expect(within(steps).getAllByRole("listitem")).toHaveLength(2);
  expect(steps).toHaveTextContent("click #add — passed in 12 ms");
  expect(steps).toHaveTextContent(
    'expect count li.row 2 — failed after 2003 ms: Expected 2 matches for "li.row", found 1 after 2000 ms. Counts include hidden matches',
  );
  expect(result).toHaveTextContent("Step 2 of 2 failed.");
  expect(
    within(result).getByRole("list", { name: "Accessibility issues" }),
  ).toHaveTextContent(
    '1 image without alt text (img.logo). Add alt text, or alt="" for decorative images.',
  );
  expect(result).toHaveTextContent(
    "Content is 512 px wide in a 360 px viewport, so it scrolls sideways.",
  );
  expect(screen.queryByTitle("Board smoke check")).toBeNull();
  expect(api.actions()).toEqual(["preview"]);
  await view.user.click(screen.getByRole("tab", { name: "Publish" }));
  expect(
    screen.getByRole("list", { name: "Publish checklist" }),
  ).toHaveTextContent("Smoke check (advisory)Reported problems; see Checks");
});

it("fails a scripted check whose steps never report and extends its deadline", async () => {
  engine({ preview: previewHandler });
  const view = renderCatalog([catalogApp()]);
  await openStudio(view);
  await view.user.click(screen.getByRole("tab", { name: "Checks" }));
  fireEvent.change(screen.getByLabelText("Interaction script (optional)"), {
    target: { value: 'expect text "Saved" within 3s' },
  });
  vi.useFakeTimers({ shouldAdvanceTime: true });
  fireEvent.click(screen.getByRole("button", { name: "Run smoke check" }));
  const smoke = screen.getByTitle<HTMLIFrameElement>("Board smoke check");
  act(() => {
    vi.advanceTimersByTime(APP_STUDIO_SMOKE_DEADLINE_MS + 1);
  });
  expect(screen.getByTitle("Board smoke check")).toBe(smoke);
  fromFrame(smoke, {
    type: "refact-app-diagnostic",
    kind: "audit",
    width: 800,
    height: 240,
    scrollWidth: 800,
    headings: 2,
    landmarks: 1,
    issues: [],
  });
  act(() => {
    vi.advanceTimersByTime(3_200);
  });
  const result = screen.getByTestId("apps-studio-smoke-result");
  expect(result).toHaveTextContent(
    "Smoke check failed: it did not finish within 11.2 s.",
  );
  expect(result).toHaveTextContent(
    "Only 0 of 1 steps reported before the check ended.",
  );
  expect(result).toHaveTextContent('expect text "Saved" — no result reported');
  expect(result).toHaveTextContent("No issues · 2 headings · 1 landmarks");
  expect(result).toHaveTextContent("Fits the 800 × 240 px viewport.");
});

it("shows declared tools and datasets in details without payloads", async () => {
  engine({
    details: () => ({
      body: {
        app: {
          ...record("draft-1", "app-1", "Board", "pub-0"),
          manifest: {
            ...manifest(),
            tools: [
              {
                tool_id: "run_tests",
                description: "Run the selected tests",
                operation: { type: "action_request", secret: "DO-NOT-RENDER" },
              },
            ],
            datasets: [
              { dataset_id: "results", description: "Latest results" },
            ],
          },
        },
        connectors: [],
        chats: [],
        coverage: { complete: true },
      },
    }),
  });
  const view = renderCatalog([catalogApp()]);
  await view.user.click(
    screen.getByRole("button", { name: "Details for Board" }),
  );
  const tools = await screen.findByRole("region", { name: "Tools" });
  expect(tools).toHaveTextContent(
    "run_tests · Action request — Run the selected tests",
  );
  expect(screen.getByRole("region", { name: "Datasets" })).toHaveTextContent(
    "results — Latest results",
  );
  expect(screen.queryByText(/DO-NOT-RENDER/)).toBeNull();
  expect(isAppRecord(tools)).toBe(true);
});

const feedManifest = {
  ...manifest("app-feed", "Feed Reader"),
  description: "Reads the team feed.",
  permissions: [{ type: "chat_read" }],
  sources: [
    {
      source_id: "feed",
      channel: "items",
      driver: {
        type: "http_poll",
        url: "https://api.example.com/feed?token=DO-NOT-RENDER",
      },
      permissions: [{ type: "network", origin: "https://api.example.com" }],
    },
  ],
  tools: [
    {
      tool_id: "triage",
      description: "Propose a triage run",
      operation: { type: "recipe", recipe_id: "triage.run" },
    },
  ],
  datasets: [{ dataset_id: "items", description: "Feed items" }],
};
const feedApp: CatalogApp = {
  slug: "feed",
  manifest: feedManifest,
  revision: "rev-9",
  active_revision: "rev-9",
};
const feedPackage = (appJson: unknown = feedManifest, revision = "rev-9") => ({
  format: "refact.app-bundle",
  version: 1,
  source_revision: revision,
  files: {
    "app.json": { text: JSON.stringify(appJson) },
    "ui/index.html": { text: "<p>Feed</p>" },
  },
});
const draftOnly = (appId: string, name: string, slug: string): CatalogApp => ({
  slug,
  manifest: manifest(appId, name),
  revision: `draft-${appId}`,
  active_revision: null,
});
const templateList = (...ids: string[]) =>
  ok({
    templates: ids.map((id) => ({
      id,
      name: id === "notebook" ? "Session Notebook" : "Test Explorer",
      description: id === "notebook" ? "Notes per binding." : "Tests.",
    })),
  });

it("browses local packages and clones a reviewed package into a new draft only after capability review", async () => {
  const api = engine({
    templates: templateList("notebook"),
    export_package: ok(feedPackage()),
    create: (command) => ({
      body: record("rev-1", "app-new", String(command.name)),
    }),
    import_package: () => ({
      body: record("rev-2", "app-new", "Feed Reader copy"),
    }),
    preview: previewHandler,
  });
  const view = renderCatalog(
    [
      catalogApp("draft-1", "pub-0"),
      feedApp,
      draftOnly("app-s", "Scratch", "scratch"),
      draftOnly("app-c", "Occupant", "feed-reader-copy"),
    ],
    "owner",
  );
  await view.user.click(
    screen.getByRole("button", { name: "Browse packages" }),
  );
  expect(
    screen.getByRole("heading", { name: "Browse packages" }),
  ).toBeInTheDocument();
  const list = await screen.findByRole("list", { name: "Packages" });
  await within(list).findByRole("listitem", { name: "Session Notebook" });
  expect(
    within(list)
      .getAllByRole("listitem")
      .map((item) => item.getAttribute("aria-label")),
  ).toEqual(["Board", "Feed Reader", "Session Notebook"]);
  expect(screen.getByTestId("apps-marketplace")).toHaveTextContent(
    "Studio runs the draft UI in a sandbox",
  );
  const feedItem = within(list).getByRole("listitem", { name: "Feed Reader" });
  expect(feedItem).toHaveTextContent(
    "2 permissions · 1 source · 1 tool · 1 dataset · 1 recipe",
  );
  const boardItem = within(list).getByRole("listitem", { name: "Board" });
  expect(boardItem).toHaveTextContent(
    "Draft draft-1 has changes beyond published pub-0",
  );
  expect(within(boardItem).queryByRole("button")).toBeNull();

  const search = screen.getByLabelText("Search packages");
  await view.user.type(search, "triage");
  expect(
    within(screen.getByRole("list", { name: "Packages" }))
      .getAllByRole("listitem")
      .map((item) => item.getAttribute("aria-label")),
  ).toEqual(["Feed Reader"]);
  await view.user.clear(search);
  await view.user.type(search, "no such thing");
  expect(screen.getByText("No packages match this search.")).toBeVisible();
  await view.user.clear(search);
  await view.user.click(
    screen.getByRole("radio", { name: "Built-in templates" }),
  );
  expect(
    within(screen.getByRole("list", { name: "Packages" }))
      .getAllByRole("listitem")
      .map((item) => item.getAttribute("aria-label")),
  ).toEqual(["Session Notebook"]);
  await view.user.click(screen.getByRole("radio", { name: "All" }));
  expect(api.actions()).toEqual(["templates"]);

  await view.user.click(
    screen.getByRole("button", { name: "Review and clone Feed Reader" }),
  );
  const permissions = await screen.findByRole("region", {
    name: "Permissions requested",
  });
  expect(permissions).toHaveTextContent("Read chats — App");
  expect(permissions).toHaveTextContent(
    "Network access to https://api.example.com — Source feed",
  );
  expect(screen.getByRole("region", { name: "Sources" })).toHaveTextContent(
    "feed — Http poll · channel items",
  );
  expect(screen.getByRole("region", { name: "Tools" })).toHaveTextContent(
    "triage — Recipe · Propose a triage run",
  );
  expect(screen.getByRole("region", { name: "Datasets" })).toHaveTextContent(
    "items — Feed items",
  );
  expect(screen.getByRole("region", { name: "Recipes" })).toHaveTextContent(
    "triage.run — proposed by tool triage",
  );
  expect(screen.getByRole("region", { name: "Actions" })).toHaveTextContent(
    "No actions declared.",
  );
  expect(screen.queryByText(/DO-NOT-RENDER/)).toBeNull();
  expect(screen.getByTestId("apps-studio-pinned-package")).toHaveTextContent(
    "published revision rev-9 of “Feed Reader”",
  );
  expect(screen.getByRole("form", { name: "Clone package" })).toHaveTextContent(
    "Studio runs the draft UI in a sandbox",
  );
  expect(screen.getByLabelText("Name")).toHaveValue("Feed Reader copy");
  expect(screen.getByLabelText("Folder slug")).toHaveValue(
    "feed-reader-copy-2",
  );
  await view.user.click(
    screen.getByRole("button", { name: "Clone as new draft" }),
  );
  expect(
    screen.getByText("Confirm that you reviewed the declared capabilities."),
  ).toBeInTheDocument();
  expect(api.of("create")).toHaveLength(0);
  await view.user.click(screen.getByTestId("apps-studio-clone-confirm"));
  await view.user.click(
    screen.getByRole("button", { name: "Clone as new draft" }),
  );
  expect(
    await screen.findByRole("heading", { name: "Studio — Feed Reader copy" }),
  ).toBeInTheDocument();
  await screen.findByTitle("Feed Reader copy preview");
  const renamed = `${JSON.stringify(
    { ...feedManifest, name: "Feed Reader copy" },
    null,
    2,
  )}\n`;
  expect(api.commands).toEqual([
    { action: "templates" },
    {
      action: "export_package",
      app_id: "app-feed",
      expected_revision: "rev-9",
    },
    { action: "create", slug: "feed-reader-copy-2", name: "Feed Reader copy" },
    {
      action: "import_package",
      app_id: "app-new",
      expected_revision: "rev-1",
      package: {
        ...feedPackage(),
        files: { ...feedPackage().files, "app.json": { text: renamed } },
      },
    },
    { action: "preview", app_id: "app-new", expected_revision: "rev-2" },
  ]);
  expect(
    api.urls.every((url) => url.searchParams.get("chat_id") === "owner"),
  ).toBe(true);
  expect(screen.getByText("Not published")).toBeInTheDocument();
});

it("refuses mismatched exports and never imports into an existing app identity", async () => {
  const api = engine({
    templates: templateList(),
    export_package: (_command, count) => ({
      body:
        count === 1
          ? feedPackage(feedManifest, "rev-8")
          : count === 2
            ? feedPackage({ ...feedManifest, app_id: "app-other" })
            : feedPackage(),
    }),
    create: () => ({ body: record("rev-1", "app-feed", "Feed Reader copy") }),
  });
  const view = renderCatalog([feedApp]);
  await view.user.click(
    screen.getByRole("button", { name: "Browse packages" }),
  );
  await view.user.click(
    await screen.findByRole("button", { name: "Review and clone Feed Reader" }),
  );
  expect(
    await screen.findByText(
      "The engine exported revision rev-8, but this review is pinned to rev-9. Refresh the catalog and review again.",
    ),
  ).toBeInTheDocument();
  expect(
    screen.queryByRole("button", { name: "Clone as new draft" }),
  ).toBeNull();
  await view.user.click(screen.getByRole("button", { name: "Retry export" }));
  expect(
    await screen.findByText(
      "The package app.json names a different app than the one reviewed; it was not used.",
    ),
  ).toBeInTheDocument();
  expect(screen.queryByTestId("apps-capabilities")).toBeNull();
  await view.user.click(screen.getByRole("button", { name: "Retry export" }));
  await view.user.click(await screen.findByTestId("apps-studio-clone-confirm"));
  await view.user.click(
    screen.getByRole("button", { name: "Clone as new draft" }),
  );
  expect(
    await screen.findByText(
      /answered with the identity of an existing app, so nothing was imported/,
    ),
  ).toBeInTheDocument();
  expect(
    api.of("export_package").map((command) => command.expected_revision),
  ).toEqual(["rev-9", "rev-9", "rev-9"]);
  expect(api.of("import_package")).toHaveLength(0);
  expect(api.actions()).not.toContain("publish");
  await view.user.click(
    screen.getByRole("button", { name: "Back to packages" }),
  );
  expect(
    screen.getByRole("button", { name: "Review and clone Feed Reader" }),
  ).toHaveFocus();
});

it("starts a built-in template from the marketplace without substituting a missing one", async () => {
  const api = engine({
    templates: (_command, count) =>
      templateList(
        ...(count === 4 ? ["test-explorer"] : ["test-explorer", "notebook"]),
      )(_command, count),
  });
  const view = renderCatalog([]);
  const browse = async () => {
    await view.user.click(
      screen.getByRole("button", { name: "Browse packages" }),
    );
    await view.user.click(
      await screen.findByRole("button", {
        name: "Use template Session Notebook",
      }),
    );
    expect(screen.getByRole("heading", { name: "New app" })).toBeVisible();
  };
  await browse();
  expect(
    await screen.findByRole("radio", { name: /Session Notebook/ }),
  ).toBeChecked();
  await view.user.click(screen.getByRole("button", { name: "Back to apps" }));
  await browse();
  expect(
    await screen.findByText(
      "Template “notebook” is no longer offered. Choose a template.",
    ),
  ).toBeInTheDocument();
  expect(
    screen.getByRole("radio", { name: /Test Explorer/ }),
  ).not.toBeChecked();
  await view.user.type(screen.getByLabelText("Name"), "Notes");
  await view.user.click(screen.getByRole("button", { name: "Create draft" }));
  expect(api.of("create")).toHaveLength(0);
});

it("summarizes malformed declarations without hiding them and lists only published apps", () => {
  const summary = summarizeCapabilities({
    permissions: ["bad", { type: "process" }],
    actions: [{ action_id: "refresh", permissions: [{ type: "chat_write" }] }],
    tools: [{ operation: { type: "recipe" } }],
  });
  expect(summary.permissions.total).toBe(3);
  expect(summary.permissions.entries.map((entry) => entry.label)).toEqual([
    "Unknown",
    "Run local processes",
    "Write to chats",
  ]);
  expect(summary.permissions.entries[2].detail).toBe("Action refresh");
  expect(summary.recipes.entries[0].label).toBe("Unnamed recipe");
  expect(describeCapabilityCounts(summarizeCapabilities({}))).toBe(
    "No declared capabilities",
  );
  expect(
    marketplaceEntries([draftOnly("a", "A", "a"), feedApp]).map(
      (entry) => entry.name,
    ),
  ).toEqual(["Feed Reader"]);
  expect(availableSlug("feed", new Set(["feed", "feed-2"]))).toBe("feed-3");
  const binary: AppPackage = {
    format: "refact.app-bundle",
    version: 1,
    source_revision: "rev-9",
    files: {
      "app.json": { base64: btoa(JSON.stringify(feedManifest)) },
      "assets/logo.png": { base64: "AAAA" },
    },
  };
  const renamed = renamePackage(binary, "Copy");
  expect(renamed?.files["assets/logo.png"]).toEqual({ base64: "AAAA" });
  expect(renamed?.source_revision).toBe("rev-9");
  expect(
    JSON.parse((renamed?.files["app.json"] as { text: string }).text),
  ).toEqual({ ...feedManifest, name: "Copy" });
  expect(
    reviewExportedPackage(
      { ...feedApp, revision: "rev-10" },
      feedPackage(feedManifest, "rev-10"),
    ),
  ).toEqual({
    ok: false,
    error:
      "Only a draft identical to the published revision can be cloned; this draft has unpublished changes.",
  });
});
