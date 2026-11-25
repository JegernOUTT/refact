import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import { afterEach, describe, expect, it, onTestFinished } from "vitest";

import type { AppStore } from "../../../app/store";
import {
  startEventBus,
  stopEventBus,
} from "../../../services/refact/eventBus/store";
import statusDotStyles from "../../../components/ui/StatusDot/StatusDot.module.css";
import type { PrivacyPolicyResponse } from "../../../services/refact/privacy";
import { fireEvent, render, screen, waitFor } from "../../../utils/test-utils";
import { server } from "../../../utils/mockServer";
import { FilesPanel } from "./FilesPanel";
import { variantParams, workspaceBusFixture } from "./workspaceBusFixture";
import { parentDirectoryPath, movePathToPrivacyZone } from "./fileTreeModel";

const rootPath = "/workspace";
const secretPath = `${rootPath}/.env`;

const privacyResponse: PrivacyPolicyResponse = {
  policy: {
    blocked: [],
    zones: [
      {
        name: "secrets",
        patterns: [".env*"],
        send_to: ["trusted"],
        on_shell_read: "withhold",
      },
      {
        name: "normal",
        patterns: ["**"],
        send_to: ["*"],
        on_shell_read: "withhold",
      },
    ],
    subagents: { report_declassifies: true },
    tool_access: { providers: {} },
  },
  destinations: [
    {
      id: "trusted",
      kind: "provider",
      display_name: "Trusted provider",
    },
    {
      id: "build-mcp",
      kind: "mcp",
      display_name: "Build MCP",
    },
  ],
  match_counts: { secrets: 1, normal: 0 },
  error: null,
  source_paths: ["/home/user/.config/refact/privacy.yaml"],
  has_project_overrides: false,
};

const renderTree = (
  entries = (path: string) =>
    path === rootPath
      ? [
          {
            name: ".env",
            path: secretPath,
            kind: "file",
            size: 7,
            privacy_zone: privacyResponse.policy.zones[0],
          },
        ]
      : [],
) => {
  const paths: string[] = [];
  const bus = workspaceBusFixture(({ topic, scope }) => {
    const { kind, params } = variantParams(scope.variant);
    if (topic !== "workspace.files" || kind !== "tree") return undefined;
    const path = params.get("path") ?? "";
    paths.push(path);
    return {
      path,
      entries:
        path === ""
          ? [
              {
                name: "workspace",
                path: rootPath,
                kind: "dir",
                size: null,
                privacy_zone: privacyResponse.policy.zones[1],
              },
            ]
          : entries(path),
      truncated: false,
    };
  });
  server.use(
    ...bus.handlers,
    http.get("*/v1/privacy/policy", () => HttpResponse.json(privacyResponse)),
  );
  onTestFinished(() => bus.close());
  const view = render(<FilesPanel />, {
    preloadedState: {
      config: {
        host: "web",
        lspPort: 8123,
        lspUrl: "http://127.0.0.1:8123",
        themeProps: {},
      },
    },
  });
  busStore = view.store;
  act(() => {
    view.store.dispatch(startEventBus());
  });
  return { ...view, paths };
};

let busStore: AppStore | undefined;

describe("FileTree privacy zones", () => {
  afterEach(() => {
    act(() => {
      busStore?.dispatch(stopEventBus());
    });
    busStore = undefined;
  });

  it("renders a secrets-zone dot with its allowed destinations", async () => {
    const { user } = renderTree();
    await user.click(
      await screen.findByRole("treeitem", { name: /workspace/i }),
    );

    const secret = await screen.findByRole("treeitem", { name: /\.env/i });
    const dot = secret.querySelector('[data-zone="secrets"]');
    expect(dot).not.toBeNull();
    expect(dot).toHaveAttribute("data-zone", "secrets");
    expect(dot).toHaveClass(statusDotStyles.warning);

    await user.hover(dot as HTMLElement);
    expect(
      await screen.findByRole("tooltip", {
        name: "Zone: secrets. Allowed destinations: Trusted provider.",
      }),
    ).toBeVisible();
  });

  it("offers zone choices from the file context menu", async () => {
    let savedPolicy: PrivacyPolicyResponse["policy"] | null = null;
    server.use(
      http.post("*/v1/privacy/policy", async ({ request }) => {
        savedPolicy = (await request.json()) as PrivacyPolicyResponse["policy"];
        return HttpResponse.json({ ...privacyResponse, policy: savedPolicy });
      }),
    );
    const { user } = renderTree();
    await user.click(
      await screen.findByRole("treeitem", { name: /workspace/i }),
    );
    const secret = await screen.findByRole("treeitem", { name: /\.env/i });

    await user.pointer({ target: secret, keys: "[MouseRight]" });
    const move = await screen.findByRole("menuitem", { name: "Move to zone" });
    await user.hover(move);
    const normal = await screen.findByRole("menuitem", { name: "normal" });
    expect(normal).toBeVisible();
    fireEvent.click(normal);

    await waitFor(() => expect(savedPolicy).not.toBeNull());
    const posted = savedPolicy as PrivacyPolicyResponse["policy"] | null;
    expect(posted?.zones.at(1)?.patterns).toEqual([secretPath, "**"]);
  });

  it("moves an exact file rule between zones", () => {
    const exactPolicy = {
      ...privacyResponse.policy,
      zones: [
        { ...privacyResponse.policy.zones[0], patterns: [secretPath] },
        { ...privacyResponse.policy.zones[1], patterns: ["*.ts"] },
      ],
    };
    const moved = movePathToPrivacyZone(exactPolicy, secretPath, "normal");

    expect(moved.zones).toEqual([
      { ...privacyResponse.policy.zones[0], patterns: [] },
      {
        ...privacyResponse.policy.zones[1],
        patterns: [secretPath, "*.ts"],
      },
    ]);
  });

  it("keeps privacy requests bounded for a large directory", async () => {
    let inspectRequests = 0;
    const normal = privacyResponse.policy.zones[1];
    server.use(
      http.post("*/v1/privacy/inspect", () => {
        inspectRequests += 1;
        return HttpResponse.json({});
      }),
    );
    const { paths, user } = renderTree(() =>
      Array.from({ length: 500 }, (_, index) => ({
        name: `file-${index}.txt`,
        path: `${rootPath}/file-${index}.txt`,
        kind: "file",
        size: index,
        privacy_zone: normal,
      })),
    );
    await user.click(
      await screen.findByRole("treeitem", { name: /workspace/i }),
    );

    expect(await screen.findByText("file-499.txt")).toBeVisible();
    expect(paths).toEqual(["", rootPath]);
    expect(inspectRequests).toBe(0);
  });
});

describe("folder navigation parents", () => {
  it.each([
    ["/", null],
    ["/home/user", "/home"],
    ["/home", "/"],
    ["C:/", null],
    ["C:/folder", "C:/"],
    ["C:/folder/child/", "C:/folder"],
    ["//host/share", null],
    ["//host/share/folder", "//host/share"],
  ])("navigates %s without creating a relative parent", (path, parent) => {
    expect(parentDirectoryPath(path)).toBe(parent);
  });
});
