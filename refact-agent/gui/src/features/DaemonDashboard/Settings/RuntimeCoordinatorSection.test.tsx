import { http, HttpResponse } from "msw";
import { describe, expect, it } from "vitest";

import {
  daemonEventBus,
  daemonKey,
} from "../../../__fixtures__/daemonEventBus";
import { setUpStore } from "../../../app/store";
import {
  parseRuntimeSource,
  runtimeCoordinatorApi,
} from "../../../services/refact/runtimeCoordinator";
import type {
  RuntimeObservedStatus,
  RuntimeSelection,
  RuntimeStageResponse,
  RuntimeStatus,
  RuntimeStatusResponse,
  RuntimeUpdatePlan,
} from "../../../services/refact/runtimeCoordinator";
import { server } from "../../../utils/mockServer";
import { render, screen, waitFor } from "../../../utils/test-utils";
import { RuntimeCoordinatorSection } from "./RuntimeCoordinatorSection";

const CONFIG_STATE = {
  config: {
    apiKey: "",
    host: "web" as const,
    lspPort: 8488,
    lspUrl: "http://127.0.0.1:8488",
    surface: "dashboard" as const,
    themeProps: {},
  },
};

const runtimeKey = daemonKey("daemon.runtime");
const REPOSITORY = { owner: "JegernOUTT", name: "refact", id: 1254216370 };
const DIGEST = "a".repeat(64);
const SHA = "b".repeat(40);
const TARGET = "x86_64-unknown-linux-gnu";
const VERSIONS = {
  runtime: "1.2.3",
  gui: "1.2.3",
  vscode: "1.2.3",
  jetbrains: "1.2.3",
};
const IDENTITY = {
  manifest_digest: DIGEST,
  target: TARGET,
  component_versions: VERSIONS,
};
const UNKNOWN = { state: "unknown" } as const;
const RUNNING_BUILD = {
  version: "8.7.0-main-174-424af378",
  executable: "/workspace/target/debug/refact",
  managed: true,
  dev_build: false,
};
const AVAILABLE = { available: true as const, reason: null };
const ACTIONS = { select: AVAILABLE, resolve: AVAILABLE, stage: AVAILABLE };
const CHANGE_BUTTONS = [
  "Select source",
  "Resolve update plan",
  "Stage runtime",
];

function observedStatus(
  status: Partial<RuntimeStatus> = {},
  overrides: Partial<Omit<RuntimeObservedStatus, "status">> = {},
): RuntimeObservedStatus {
  return {
    running_build: RUNNING_BUILD,
    status: {
      selection_revision: 0,
      selected: UNKNOWN,
      installed: UNKNOWN,
      staged: UNKNOWN,
      running: UNKNOWN,
      ...status,
    },
    target: TARGET,
    diagnostics: ["runtime selection absent"],
    activation_supported: false,
    restart_dispatched: false,
    ...overrides,
  };
}

const stableSelection: RuntimeSelection = {
  kind: "channel",
  repository: REPOSITORY,
  channel: "stable",
};
const selectedStable = {
  selection_revision: 3,
  selected: { state: "known", value: stableSelection },
  running: {
    state: "known",
    value: { pid: 4242, reported_versions: UNKNOWN },
  },
} satisfies Partial<RuntimeStatus>;

function renderSection(initial?: RuntimeObservedStatus | null) {
  const bus = daemonEventBus();
  if (initial !== undefined) bus.snapshot(runtimeKey, initial);
  const view = render(<RuntimeCoordinatorSection />, {
    preloadedState: CONFIG_STATE,
  });
  bus.start(view.store);
  return { ...view, bus };
}

function recordUnexpectedRequests() {
  const requests: string[] = [];
  const record = ({ request }: { request: Request }) => {
    requests.push(`${request.method} ${new URL(request.url).pathname}`);
    return new HttpResponse(null, { status: 410 });
  };
  server.use(
    http.get("*/daemon/v1/runtime/status", record),
    http.get("*/daemon/v1/runtime/staged-receipt", record),
    http.post("*/daemon/v1/runtime/select", record),
    http.post("*/daemon/v1/runtime/resolve", record),
    http.post("*/daemon/v1/runtime/stage", record),
    http.post("*/daemon/v1/update/install", record),
    http.post("*/daemon/v1/restart", record),
    http.post("*/daemon/v1/settings", record),
  );
  return requests;
}

function findGuidance() {
  return screen.findByRole("note", { name: "Runtime action guidance" });
}

function expectChangesDisabled() {
  for (const name of CHANGE_BUTTONS) {
    expect(screen.getByRole("button", { name })).toBeDisabled();
  }
}

const plan: RuntimeUpdatePlan = {
  selection_revision: 3,
  identity: IDENTITY,
  source: {
    repository: REPOSITORY,
    workflow: { path: ".github/workflows/agent_engine_release.yml", id: 7 },
    run: { id: 9001, attempt: 2 },
    source_sha: SHA,
    status: "completed",
    conclusion: "success",
  },
  manifest_tests: "not_run",
  qualification: "untested",
  public_qualification_verified: false,
  together: ["runtime_cli", "daemon", "workers", "embedded_gui"],
  ide_owned_not_updated: ["vscode", "jetbrains"],
  activation_supported: false,
  restart_dispatched: false,
};
const stageResult: RuntimeStageResponse = {
  plan,
  staged: {
    selection_revision: 3,
    manifest_digest: DIGEST,
    target: TARGET,
    runtime_sha256: "c".repeat(64),
    runtime_size: 1024,
  },
};

describe("RuntimeCoordinatorSection", () => {
  it("renders bare observations and replaces them from the daemon runtime topic without REST reads", async () => {
    const requests = recordUnexpectedRequests();
    const { bus } = renderSection();
    expect(screen.getByText("Loading runtime status")).toBeVisible();
    expectChangesDisabled();
    await waitFor(() => expect(bus.has(runtimeKey)).toBe(true));

    bus.snapshot(runtimeKey, observedStatus(selectedStable));
    expect(
      await screen.findByText("JegernOUTT/refact · stable channel"),
    ).toBeVisible();
    expect(
      screen.getByText(`PID 4242 · runtime ${RUNNING_BUILD.version}`),
    ).toBeVisible();
    expect(screen.getAllByText("Unknown")).toHaveLength(2);
    expect(
      screen.queryByText("Loading runtime status"),
    ).not.toBeInTheDocument();

    bus.snapshot(
      runtimeKey,
      observedStatus({
        ...selectedStable,
        selection_revision: 4,
        selected: {
          state: "known",
          value: {
            kind: "pinned",
            repository: REPOSITORY,
            source: { kind: "run", id: 9001, attempt: 2 },
          },
        },
        running: UNKNOWN,
        staged: { state: "known", value: IDENTITY },
      }),
    );
    expect(
      await screen.findByText("JegernOUTT/refact · Actions run 9001 attempt 2"),
    ).toBeVisible();
    expect(screen.getByText(/\(cached stage\)$/)).toBeVisible();
    expect(
      screen.queryByText(/stable channel|PID 4242/),
    ).not.toBeInTheDocument();
    expect(await findGuidance()).toHaveTextContent(
      "refact runtime stage --revision 4",
    );
    expectChangesDisabled();
    expect(requests).toEqual([]);
  });

  it("treats delivered null as unavailable, clears prior facts and recovers on a later snapshot", async () => {
    const requests = recordUnexpectedRequests();
    const { bus } = renderSection(null);
    expect(
      await screen.findByText(/Runtime status is unavailable/i),
    ).toBeVisible();
    expect(
      screen.queryByText("Loading runtime status"),
    ).not.toBeInTheDocument();
    expect(screen.getAllByText("Unknown")).toHaveLength(4);
    expectChangesDisabled();

    bus.snapshot(runtimeKey, observedStatus(selectedStable));
    expect(await findGuidance()).toHaveTextContent(
      "refact runtime resolve --revision 3",
    );
    expect(
      screen.queryByText(/Runtime status is unavailable/i),
    ).not.toBeInTheDocument();

    bus.snapshot(runtimeKey, null);
    expect(
      await screen.findByText(/Runtime status is unavailable/i),
    ).toBeVisible();
    expect(screen.getAllByText("Unknown")).toHaveLength(4);
    expect(
      screen.queryByText(/stable channel|PID 4242|--revision 3/),
    ).not.toBeInTheDocument();
    expectChangesDisabled();
    expect(requests).toEqual([]);
  });

  it("never grants runtime actions from shared snapshots, even if legacy flags claim availability", async () => {
    const requests = recordUnexpectedRequests();
    const { user, bus } = renderSection(observedStatus(selectedStable));
    const guidance = await findGuidance();
    expect(guidance).toHaveTextContent(
      /cannot verify daemon-user authorization/i,
    );
    expect(guidance).not.toHaveTextContent("saving there restarts the daemon");
    expect(guidance).toHaveTextContent(
      /authenticated Refact CLI on the machine running the daemon/i,
    );
    expectChangesDisabled();

    bus.snapshot(runtimeKey, {
      ...observedStatus({ ...selectedStable, selection_revision: 6 }),
      actions: ACTIONS,
    });
    await waitFor(() =>
      expect(guidance).toHaveTextContent("refact runtime resolve --revision 6"),
    );
    for (const name of CHANGE_BUTTONS) {
      const button = screen.getByRole("button", { name });
      expect(button).toBeDisabled();
      await user.click(button);
    }
    expect(requests).toEqual([]);
  });

  it("builds current-selection and reselection CLI guidance with the requested channel", async () => {
    const { user } = renderSection(observedStatus(selectedStable));
    const guidance = await findGuidance();
    const input = screen.getByRole("textbox", { name: "Runtime source URL" });
    await user.clear(input);
    await user.type(input, "https://github.com/JegernOUTT/refact/releases");
    screen.getByRole("combobox", { name: "Runtime channel" }).focus();
    await user.keyboard("{ArrowDown}");
    await user.keyboard("{End}{Enter}");

    expect(guidance).toHaveTextContent(
      "refact runtime select --revision 3 --source https://github.com/JegernOUTT/refact/releases --channel nightly",
    );
    expect(guidance).toHaveTextContent("refact runtime resolve --revision 3");
    expect(guidance).toHaveTextContent("refact runtime stage --revision 3");
    expect(guidance).not.toHaveTextContent("<revision printed by select>");
    const text = guidance.textContent ?? "";
    const currentSelection = text.indexOf(
      "For the current selection (revision 3):",
    );
    const reselect = text.indexOf("To choose a different source instead");
    expect(currentSelection).toBeGreaterThanOrEqual(0);
    expect(currentSelection).toBeLessThan(
      text.indexOf("refact runtime resolve --revision 3"),
    );
    expect(text.indexOf("refact runtime stage --revision 3")).toBeLessThan(
      reselect,
    );
    expect(reselect).toBeLessThan(text.indexOf("refact runtime select"));
    expect(guidance).toHaveTextContent(
      "prints the new revision to use with resolve and stage",
    );
  });

  it("uses the select revision placeholder until a managed source is selected and validates CLI sources", async () => {
    const requests = recordUnexpectedRequests();
    const { user } = renderSection(observedStatus());
    const guidance = await findGuidance();
    expect(guidance).toHaveTextContent(
      "refact runtime resolve --revision <revision printed by select>",
    );
    expect(guidance).toHaveTextContent(
      "refact runtime stage --revision <revision printed by select>",
    );
    expect(guidance).not.toHaveTextContent(/(?:resolve|stage) --revision 0/);
    const initial = guidance.textContent ?? "";
    expect(initial.indexOf("refact runtime select --revision 0")).toBeLessThan(
      initial.indexOf("refact runtime resolve"),
    );
    expect(guidance).not.toHaveTextContent("For the current selection");
    const input = screen.getByRole("textbox", { name: "Runtime source URL" });
    for (const source of [
      "https://github.com/JegernOUTT/refact/releases/tag/engine/v1.2.3",
      "https://github.com/JegernOUTT/refact/actions/runs/55",
    ]) {
      await user.clear(input);
      await user.type(input, source);
      expect(guidance).toHaveTextContent(
        `refact runtime select --revision 0 --source ${source} --channel stable`,
      );
    }
    for (const invalid of [
      "https://github.com/other/refact",
      "invalid; echo unsafe",
    ]) {
      await user.clear(input);
      await user.type(input, invalid);
      expect(guidance).toHaveTextContent(
        "Enter a valid runtime source URL to see the select command.",
      );
      expect(guidance).not.toHaveTextContent("refact runtime select");
      expect(guidance).not.toHaveTextContent(invalid);
    }
    expect(requests).toEqual([]);
  });

  it("treats a local selection as unmanaged when building CLI commands", async () => {
    renderSection(
      observedStatus({
        selection_revision: 5,
        selected: {
          state: "known",
          value: { kind: "local", absolute_path: "/opt/refact/bin/refact" },
        },
      }),
    );
    const guidance = await findGuidance();
    expect(
      screen.getByText(/Local runtime \/opt\/refact\/bin\/refact/),
    ).toBeVisible();
    expect(guidance).toHaveTextContent(
      "refact runtime select --revision 5 --source https://github.com/JegernOUTT/refact --channel stable",
    );
    expect(guidance).toHaveTextContent(
      "refact runtime resolve --revision <revision printed by select>",
    );
    expect(guidance).not.toHaveTextContent("resolve --revision 5");
    expect(guidance).not.toHaveTextContent("For the current selection");
  });

  it.each([true, false])(
    "renders unmanaged builds with dev_build=%s and daemon-known staged status",
    async (devBuild) => {
      renderSection(
        observedStatus(
          { ...selectedStable, staged: { state: "known", value: IDENTITY } },
          {
            running_build: {
              ...RUNNING_BUILD,
              managed: false,
              dev_build: devBuild,
            },
          },
        ),
      );
      expect(await screen.findByText("Unmanaged")).toBeVisible();
      expect(screen.queryByText("Dev build") !== null).toBe(devBuild);
      expect(
        screen.getByText(
          `${RUNNING_BUILD.executable} is not installed by the runtime coordinator.`,
        ),
      ).toBeVisible();
      expect(screen.getByText(/\(cached stage\)$/)).toBeVisible();
      expect(screen.queryByText("Unknown")).not.toBeInTheDocument();
    },
  );

  it("uses generic unmanaged copy when the executable is unavailable", async () => {
    renderSection(
      observedStatus(selectedStable, {
        running_build: { ...RUNNING_BUILD, managed: false, executable: null },
      }),
    );
    expect(
      await screen.findByText(
        "The running runtime is not installed by the runtime coordinator.",
      ),
    ).toBeVisible();
  });

  it("keeps known installed and running component identities", async () => {
    renderSection(
      observedStatus(
        {
          ...selectedStable,
          installed: {
            state: "known",
            value: { identity: IDENTITY, absolute_path: "/managed/refact" },
          },
          running: {
            state: "known",
            value: {
              pid: 4242,
              reported_versions: { state: "known", value: VERSIONS },
            },
          },
        },
        {
          running_build: { ...RUNNING_BUILD, managed: false, dev_build: true },
        },
      ),
    );
    expect(
      await screen.findByText(/manifest .* · \/managed\/refact/),
    ).toBeVisible();
    expect(
      screen.getByText(
        "PID 4242 · runtime 1.2.3 · GUI 1.2.3 · VS Code 1.2.3 · JetBrains 1.2.3",
      ),
    ).toBeVisible();
    expect(screen.queryByText("Unmanaged")).not.toBeInTheDocument();
  });

  it("renders four unknown observations plus diagnostics without reads or writes", async () => {
    const requests = recordUnexpectedRequests();
    renderSection(observedStatus());
    const list = await screen.findByRole("list", {
      name: "Runtime diagnostics",
    });
    expect(list).toHaveTextContent("runtime selection absent");
    expect(screen.getAllByText("Unknown")).toHaveLength(4);
    expectChangesDisabled();
    expect(screen.getByText(/Activation is unavailable/)).toBeVisible();
    expect(requests).toEqual([]);
  });
});

describe("runtimeCoordinatorApi commands", () => {
  const {
    getRuntimeStagedReceipt,
    selectRuntime,
    resolveRuntime,
    stageRuntime,
  } = runtimeCoordinatorApi.endpoints;

  it("sends revision-fenced commands without requerying an explicit staged-receipt lookup", async () => {
    const unexpected = recordUnexpectedRequests();
    const receipts: string[] = [];
    const posts: { path: string; body: unknown }[] = [];
    const stageKey = { manifest_digest: DIGEST, selection_revision: 3 };
    const receipt: RuntimeStatusResponse = {
      ...observedStatus({
        ...selectedStable,
        staged: { state: "known", value: IDENTITY },
      }),
      actions: ACTIONS,
    };
    const selectionSnapshot = {
      schema_version: 1,
      revision: 4,
      selection: stableSelection,
    };
    const conflict = { error: "selection revision conflict" };
    let stageCalls = 0;
    server.use(
      http.get("*/daemon/v1/runtime/staged-receipt", ({ request }) => {
        receipts.push(request.url);
        return HttpResponse.json(receipt);
      }),
      http.post("*/daemon/v1/runtime/select", async ({ request }) => {
        posts.push({ path: "select", body: await request.json() });
        return HttpResponse.json(selectionSnapshot);
      }),
      http.post("*/daemon/v1/runtime/resolve", async ({ request }) => {
        posts.push({ path: "resolve", body: await request.json() });
        return HttpResponse.json(plan);
      }),
      http.post("*/daemon/v1/runtime/stage", async ({ request }) => {
        posts.push({ path: "stage", body: await request.json() });
        return ++stageCalls === 1
          ? HttpResponse.json(stageResult)
          : HttpResponse.json(conflict, { status: 409 });
      }),
    );
    const { dispatch } = setUpStore(CONFIG_STATE);
    const lookup = dispatch(getRuntimeStagedReceipt.initiate(stageKey));
    try {
      await expect(lookup.unwrap()).resolves.toEqual(receipt);
      const revision = { expected_revision: 3 };
      await expect(
        dispatch(resolveRuntime.initiate(revision)).unwrap(),
      ).resolves.toEqual(plan);
      await expect(
        dispatch(stageRuntime.initiate(revision)).unwrap(),
      ).resolves.toEqual(stageResult);
      const selectionRequest = { ...revision, selection: stableSelection };
      await expect(
        dispatch(selectRuntime.initiate(selectionRequest)).unwrap(),
      ).resolves.toEqual(selectionSnapshot);
      await expect(
        dispatch(stageRuntime.initiate(revision)).unwrap(),
      ).rejects.toMatchObject({ status: 409, data: conflict });
      await Promise.all(
        dispatch(runtimeCoordinatorApi.util.getRunningQueriesThunk()),
      );

      expect(posts).toEqual([
        { path: "resolve", body: { expected_revision: 3 } },
        { path: "stage", body: { expected_revision: 3 } },
        {
          path: "select",
          body: { expected_revision: 3, selection: stableSelection },
        },
        { path: "stage", body: { expected_revision: 3 } },
      ]);
      expect(receipts).toHaveLength(1);
      expect(Object.fromEntries(new URL(receipts[0]).searchParams)).toEqual({
        manifest_digest: DIGEST,
        selection_revision: "3",
      });
      expect(unexpected).toEqual([]);
    } finally {
      lookup.unsubscribe();
      dispatch(runtimeCoordinatorApi.util.resetApiState());
    }
  });

  it("preserves command auth denials without retry, status lookup, or auth writes", async () => {
    const unexpected = recordUnexpectedRequests();
    let calls = 0;
    server.use(
      http.post("*/daemon/v1/runtime/resolve", () => {
        calls++;
        return new HttpResponse(null, { status: 401 });
      }),
    );
    const { dispatch } = setUpStore(CONFIG_STATE);
    try {
      await expect(
        dispatch(resolveRuntime.initiate({ expected_revision: 3 })).unwrap(),
      ).rejects.toMatchObject({ status: 401 });
      expect(calls).toBe(1);
      expect(unexpected).toEqual([]);
    } finally {
      dispatch(runtimeCoordinatorApi.util.resetApiState());
    }
  });
});

describe("parseRuntimeSource", () => {
  it("maps fixed-repository URLs to exact selections", () => {
    expect(
      parseRuntimeSource("https://github.com/JegernOUTT/refact", "nightly"),
    ).toEqual({ kind: "channel", repository: REPOSITORY, channel: "nightly" });
    expect(
      parseRuntimeSource(
        "https://github.com/JegernOUTT/refact/releases/tag/engine/v1.2.3",
        "stable",
      ),
    ).toEqual({
      kind: "pinned",
      repository: REPOSITORY,
      source: { kind: "release", tag: "engine/v1.2.3" },
    });
    expect(
      parseRuntimeSource(
        "https://github.com/JegernOUTT/refact/actions/runs/55/attempts/2",
        "stable",
      ),
    ).toEqual({
      kind: "pinned",
      repository: REPOSITORY,
      source: { kind: "run", id: 55, attempt: 2 },
    });
  });

  it("rejects unsafe or foreign sources", () => {
    for (const input of [
      "http://github.com/JegernOUTT/refact",
      "https://github.com:443/JegernOUTT/refact",
      "https://github.com:/JegernOUTT/refact",
      "https://user@github.com/JegernOUTT/refact",
      "https://%75ser:pw@github.com/JegernOUTT/refact",
      "https://GITHUB.com/JegernOUTT/refact",
      "https://github.com./JegernOUTT/refact",
      "https://github.com//JegernOUTT/refact",
      "https://github.com/JegernOUTT/refact/",
      "https://github.com/%4AegernOUTT/refact/releases/tag/%3A",
      "https://github.com/JegernOUTT/refact?x=1",
      "https://github.com/JegernOUTT/refact#frag",
      "https://github.com/JegernOUTT/refact/releases/tag/..",
      "https://github.com/JegernOUTT/refact/releases/tag/%2E%2E",
      "https://github.com/JegernOUTT/refact/releases/tag/a%2Fb",
      "https://github.com/JegernOUTT/refact/releases/tag/%ZZ",
      "https://github.com/JegernOUTT/refact/actions/runs/0",
      "https://github.com/JegernOUTT/refact/actions/runs/1e3",
      "https://github.com/JegernOUTT/refact/actions/runs/5/attempts",
      "https://github.com/JegernOUTT/refact/actions/runs/99999999999999999999",
      "https://github.com/JegernOUTT/refact/actions/runs/9007199254740993",
      "https://github.com/JegernOUTT/refact/actions/runs/5/attempts/9007199254740993",
      "https://github.com/JegernOUTT/other",
      "/usr/local/bin/refact",
      " https://github.com/JegernOUTT/refact",
    ]) {
      expect(parseRuntimeSource(input, "stable")).toBeNull();
    }
  });
});
