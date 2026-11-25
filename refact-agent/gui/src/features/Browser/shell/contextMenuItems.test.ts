import { describe, expect, it } from "vitest";
import {
  contextMenuItems,
  registerContextMenuProvider,
  validatedContextUrl,
} from "./contextMenuItems";

const page = {
  frame_url: "https://example.test/",
  can_go_back: false,
  can_go_forward: true,
};
const url = "https://example.test/resource";
const options = {
  canInsertDraft: true,
  canOpenWindow: true,
  canEdit: true,
  searchUrl: (text: string) =>
    `https://search.test/?q=${encodeURIComponent(text)}`,
};
const labels = (
  hit: Parameters<typeof contextMenuItems>[0],
  config = options,
) => contextMenuItems(hit, config).map(({ label }) => label);

describe("contextMenuItems", () => {
  it("rejects HTTP(S) URLs with user info", () => {
    const address = new URL(url);
    address.username = "fixture";
    expect(validatedContextUrl(address.href)).toBeUndefined();
  });

  it.each([
    "https://example.test/white space",
    "https://example.test/white\tspace",
    "https://example.test\\other.test/resource",
  ])("does not re-interpret an unsafe URL: %s", (raw) => {
    expect(validatedContextUrl(raw)).toBeUndefined();
  });

  it("normalizes a valid HTTP(S) destination without losing its path, query, or fragment", () => {
    expect(validatedContextUrl("HTTPS://EXAMPLE.TEST:443/path?q=1#hash")).toBe(
      "https://example.test/path?q=1#hash",
    );
  });
  it("maps link and image targets, independently for linked images", () => {
    expect(
      labels({
        ...page,
        link: { url, text: "link" },
        image: { src: url, alt: "image" },
      }),
    ).toEqual([
      "Open link in new tab",
      "Open link in new window",
      "Copy link address",
      "Save link as",
      "Add link to chat",
      "Open image in new tab",
      "Save image as",
      "Copy image address",
      "Add image to chat",
      "Back",
      "Forward",
      "Reload",
      "View source",
    ]);
  });
  it("maps selection, configured search, editable actions, and media-only page fallback", () => {
    expect(
      labels({ ...page, selection: { text: "some text" } }).slice(0, 3),
    ).toEqual(["Copy", "Search selection", "Add selection to chat"]);
    expect(
      contextMenuItems(
        { ...page, selection: { text: "some text" } },
        { canInsertDraft: true },
      ).map(({ label }) => label),
    ).not.toContain("Search selection");
    expect(
      labels({
        ...page,
        editable: { kind: "contenteditable", is_password: false },
        selection: { text: "some text" },
      }).filter((label) => label === "Copy"),
    ).toEqual(["Copy"]);
    expect(
      labels({
        ...page,
        editable: { kind: "textarea", is_password: false },
      }).slice(0, 7),
    ).toEqual([
      "Undo",
      "Redo",
      "Cut",
      "Copy",
      "Paste",
      "Paste as plain text",
      "Select all",
    ]);
    expect(labels({ ...page, media: { kind: "video", src: url } })).toEqual([
      "Back",
      "Forward",
      "Reload",
      "View source",
    ]);
  });
  it("disables unavailable page navigation, refuses unsafe destinations, and protects passwords", () => {
    const items = contextMenuItems(
      {
        ...page,
        frame_url: "file:///etc/passwd",
        link: { url: "javascript:alert(1)", text: "bad" },
        editable: { kind: "input", is_password: true },
        selection: { text: "secret" },
      },
      options,
    );
    expect(items.find(({ label }) => label === "Back")?.disabled).toBe(true);
    expect(items.find(({ label }) => label === "Forward")?.disabled).not.toBe(
      true,
    );
    expect(items.find(({ label }) => label === "View source")?.disabled).toBe(
      true,
    );
    expect(
      items.find(({ label }) => label === "Open link in new tab")?.disabled,
    ).toBe(true);
    expect(items.find(({ label }) => label === "Copy")?.disabled).toBe(true);
    expect(items.map(({ label }) => label)).not.toContain(
      "Add selection to chat",
    );
  });
  it("adds and unregisters provider contributions", () => {
    const dispose = registerContextMenuProvider(() => [
      { id: "test", label: "Inspect fixture", select: () => undefined },
    ]);
    try {
      expect(labels(page)).toContain("Inspect fixture");
    } finally {
      dispose();
    }
    expect(labels(page)).not.toContain("Inspect fixture");
  });
});
