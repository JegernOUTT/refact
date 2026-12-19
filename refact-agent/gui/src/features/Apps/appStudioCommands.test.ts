import { describe, expect, it } from "vitest";
import {
  appNameProblem,
  appSlugProblem,
  catalogAppFromRecord,
  describePermission,
  describeScope,
  parseAppPackage,
  parseDiff,
  parsePackageText,
  parsePreview,
  parsePublish,
  parseStudioRecord,
  parseTemplates,
  parseValidation,
  serializeAppPackage,
  slugFromName,
  studioFailure,
} from "./appStudioCommands";

const manifest = {
  schema_version: 1 as const,
  app_id: "app-1",
  name: "Board",
  description: "",
  entrypoint: "ui/index.html",
  sources: [],
  actions: [],
  permissions: [],
};
const record = {
  slug: "board",
  manifest,
  revision: "rev-1",
  active_revision: null,
  files: ["app.json", "ui/index.html"],
};
const pkg = {
  format: "refact.app-bundle",
  version: 1,
  source_revision: "rev-1",
  files: {
    "app.json": { text: "{}" },
    "ui/logo.png": { base64: "AAEC" },
  },
};

describe("templates", () => {
  it("accepts the engine catalog and rejects malformed or duplicate entries", () => {
    expect(
      parseTemplates({
        templates: [
          { id: "notebook", name: "Session Notebook", description: "Notes" },
          { id: "test-explorer", name: "Test Explorer", description: "" },
        ],
      }),
    ).toEqual([
      { id: "notebook", name: "Session Notebook", description: "Notes" },
      { id: "test-explorer", name: "Test Explorer", description: "" },
    ]);
    expect(parseTemplates({ templates: [] })).toEqual([]);
    for (const bad of [
      null,
      { templates: "x" },
      { templates: [{ id: "a b", name: "A", description: "" }] },
      { templates: [{ id: "a", name: " ", description: "" }] },
      { templates: [{ id: "a", name: "A" }] },
      {
        templates: [
          { id: "a", name: "A", description: "" },
          { id: "a", name: "B", description: "" },
        ],
      },
    ])
      expect(parseTemplates(bad)).toBeNull();
  });
});

describe("records and revision results", () => {
  it("parses app records and pins the expected identity", () => {
    expect(parseStudioRecord(record)).toEqual(record);
    expect(parseStudioRecord(record, "app-1")).toEqual(record);
    expect(parseStudioRecord(record, "other")).toBeNull();
    expect(parseStudioRecord({ ...record, revision: "" })).toBeNull();
    expect(parseStudioRecord({ ...record, files: [1] })).toBeNull();
    expect(catalogAppFromRecord(record)).toEqual({
      slug: "board",
      manifest,
      revision: "rev-1",
      active_revision: null,
    });
  });

  it("parses validation problems and rejects foreign apps", () => {
    expect(
      parseValidation(
        {
          slug: "board",
          app_id: "app-1",
          revision: "rev-1",
          valid: false,
          problems: [{ path: "app.json", message: "duplicate action_id" }],
        },
        "app-1",
      ),
    ).toEqual({
      valid: false,
      revision: "rev-1",
      problems: [{ path: "app.json", message: "duplicate action_id" }],
    });
    expect(parseValidation({ valid: true, problems: [] }, "app-1")).toEqual({
      valid: true,
      problems: [],
    });
    expect(
      parseValidation(
        {
          app_id: null,
          revision: null,
          valid: false,
          problems: [{ path: null, message: "app.json missing" }],
        },
        "app-1",
      ),
    ).toEqual({ valid: false, problems: [{ message: "app.json missing" }] });
    expect(
      parseValidation({ app_id: "x", valid: true, problems: [] }, "app-1"),
    ).toBeNull();
    expect(parseValidation({ valid: "yes", problems: [] }, "app-1")).toBeNull();
    expect(
      parseValidation({ valid: false, problems: [{ path: 1 }] }, "app-1"),
    ).toBeNull();
  });

  it("parses capability diffs strictly", () => {
    const diff = {
      slug: "board",
      app_id: "app-1",
      draft_revision: "rev-2",
      published_revision: "rev-1",
      files: [
        { path: "ui/index.html", status: "modified", old_size: 3, new_size: 9 },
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
        removed: [],
      },
      requires_review: true,
    };
    expect(parseDiff(diff, "app-1")).toEqual({
      app_id: "app-1",
      draft_revision: "rev-2",
      published_revision: "rev-1",
      files: [
        { path: "ui/index.html", status: "modified", old_size: 3, new_size: 9 },
      ],
      manifest_fields: ["sources"],
      declarations: [{ kind: "sources", id: "feed", status: "added" }],
      permissions: diff.permissions,
      requires_review: true,
    });
    expect(
      parseDiff({ ...diff, published_revision: undefined }, "app-1")
        ?.published_revision,
    ).toBeNull();
    expect(parseDiff(diff, "other")).toBeNull();
    expect(
      parseDiff(
        { ...diff, files: [{ path: "x", status: "renamed" }] },
        "app-1",
      ),
    ).toBeNull();
    expect(
      parseDiff(
        { ...diff, permissions: { added: [{ scope: "app" }], removed: [] } },
        "app-1",
      ),
    ).toBeNull();
    expect(
      parseDiff({ ...diff, requires_review: undefined }, "app-1"),
    ).toBeNull();
  });

  it("parses preview and publish results", () => {
    expect(parsePreview({ html: "<p>x</p>", revision: "rev-1" })).toEqual({
      html: "<p>x</p>",
      revision: "rev-1",
    });
    expect(parsePreview({ html: "<p>x</p>" })).toBeNull();
    expect(
      parsePublish({ app_id: "app-1", revision: "rev-1", manifest }, "app-1"),
    ).toEqual({ revision: "rev-1" });
    expect(
      parsePublish({ app_id: "x", revision: "rev-1" }, "app-1"),
    ).toBeNull();
  });
});

describe("portable packages", () => {
  it("accepts text and base64 files and summarizes them", () => {
    const parsed = parseAppPackage(pkg);
    expect(parsed).toEqual({
      ok: true,
      package: pkg,
      summary: { files: 2, bytes: 5, sourceRevision: "rev-1" },
    });
    if (!parsed.ok) throw new Error("expected a valid package");
    expect(JSON.parse(serializeAppPackage(parsed.package))).toEqual(pkg);
  });

  it("refuses state, unknown fields, unsafe paths and malformed files", () => {
    const refusals: [unknown, RegExp][] = [
      [{ ...pkg, state: { secret: 1 } }, /exclude state/],
      [{ ...pkg, app_state: null }, /exclude state/],
      [{ ...pkg, grants: [] }, /Unsupported package field/],
      [{ ...pkg, format: "zip" }, /refact.app-bundle version 1/],
      [{ ...pkg, version: 2 }, /version 1/],
      [{ ...pkg, files: {} }, /no files/],
      [{ ...pkg, files: { "../x": { text: "" } } }, /Unsafe file path/],
      [{ ...pkg, files: { "/etc/x": { text: "" } } }, /Unsafe file path/],
      [{ ...pkg, files: { "a//b": { text: "" } } }, /Unsafe file path/],
      [{ ...pkg, files: { "ui/.local/x": { text: "" } } }, /Unsafe file path/],
      [{ ...pkg, files: { "ui/a:b": { text: "" } } }, /Unsafe file path/],
      [
        { ...pkg, files: { "assets/a": { base64: "!!!!" } } },
        /Invalid file entry/,
      ],
      [
        { ...pkg, files: { "assets/a": { text: "x", base64: "AA==" } } },
        /Invalid/,
      ],
      [{ ...pkg, source_revision: 3 }, /source revision/],
      [[], /JSON object/],
    ];
    for (const [value, error] of refusals) {
      const parsed = parseAppPackage(value);
      expect(parsed.ok).toBe(false);
      if (!parsed.ok) expect(parsed.error).toMatch(error);
    }
    expect(parsePackageText("{")).toEqual({
      ok: false,
      error: "The package is not valid JSON.",
    });
  });
});

describe("names, slugs and engine errors", () => {
  it("derives engine-compatible slugs", () => {
    expect(slugFromName("Test Board")).toBe("test-board");
    expect(slugFromName("  Café — Ünïcode!! ")).toBe("cafe-unicode");
    expect(slugFromName("--Hello__World--")).toBe("hello__world");
    expect(slugFromName("日本")).toBe("");
    expect(slugFromName("x".repeat(100))).toHaveLength(80);
    expect(appSlugProblem("test-board")).toBeUndefined();
    expect(appSlugProblem("-bad")).toMatch(/lowercase/);
    expect(appSlugProblem("Bad")).toMatch(/lowercase/);
    expect(appSlugProblem("")).toBe("Enter a slug.");
    expect(appNameProblem("  ")).toBe("Enter a name.");
    expect(appNameProblem("é".repeat(101))).toMatch(/200 bytes/);
    expect(appNameProblem("Board")).toBeUndefined();
  });

  it("extracts engine messages and flags revision conflicts", () => {
    expect(
      studioFailure(
        { status: 409, data: { error: "draft diff revision conflict" } },
        "fallback",
      ),
    ).toEqual({ message: "draft diff revision conflict", conflict: true });
    expect(
      studioFailure(
        { status: 400, data: { error: "unknown App template" } },
        "f",
      ),
    ).toEqual({ message: "unknown App template", conflict: false });
    expect(
      studioFailure({ status: "FETCH_ERROR", error: "offline" }, "f"),
    ).toEqual({ message: "offline", conflict: false });
    expect(studioFailure(undefined, "Publishing failed.")).toEqual({
      message: "Publishing failed.",
      conflict: false,
    });
  });

  it("describes permissions and scopes for review", () => {
    expect(
      describePermission({ type: "network", origin: "https://a.example" }),
    ).toBe("Network access to https://a.example");
    expect(describePermission({ type: "process" })).toBe("Run local processes");
    expect(
      describePermission({ type: "internal", topic: "refact.agents" }),
    ).toBe("Internal topic refact.agents");
    expect(describePermission({ type: "chat_write" })).toBe("Write to chats");
    expect(describeScope("app")).toBe("App");
    expect(describeScope("sources/feed")).toBe("Source feed");
    expect(describeScope("actions/run")).toBe("Action run");
  });
});
