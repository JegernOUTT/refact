import { renderHook } from "@testing-library/react";
import { act } from "react-dom/test-utils";
import { afterEach, describe, expect, test, vi } from "vitest";

import {
  DIGEST_CURSOR_STORAGE_PREFIX,
  MAX_DIGEST_CURSORS,
  digestScope,
  hashIdentity,
  readDigestCursor,
  subscribeDigestCursors,
  useDigestCursor,
  writeDigestCursor,
} from "./agentDigestCursor";

const scopeInput = {
  account: { role: "user", id: "alice@example.com" },
  endpoint: "http://127.0.0.1:8001",
  projectId: "project-secret-name",
  projectRoot: "/home/alice/private-repo",
};

function storedEntries() {
  const entries: [string, string][] = [];
  for (let index = 0; index < localStorage.length; index += 1) {
    const key = localStorage.key(index);
    if (key?.startsWith(DIGEST_CURSOR_STORAGE_PREFIX))
      entries.push([key, localStorage.getItem(key) ?? ""]);
  }
  return entries;
}

describe("agent digest cursor storage", () => {
  afterEach(() => {
    localStorage.clear();
  });

  test("scopes need a project and differ by account, endpoint and project", () => {
    expect(
      digestScope({ ...scopeInput, projectId: null, projectRoot: " " }),
    ).toBeNull();
    const base = digestScope(scopeInput);
    expect(base).toMatch(/^[0-9a-z]+$/u);
    expect(digestScope({ ...scopeInput })).toBe(base);
    expect(
      digestScope({ ...scopeInput, account: { role: "user", id: "bob" } }),
    ).not.toBe(base);
    expect(digestScope({ ...scopeInput, account: null })).not.toBe(base);
    expect(
      digestScope({ ...scopeInput, endpoint: "http://127.0.0.1:9000" }),
    ).not.toBe(base);
    expect(digestScope({ ...scopeInput, projectId: "other" })).not.toBe(base);
  });

  test("stores only a hashed cursor and never ids, accounts or paths", () => {
    const scope = digestScope(scopeInput);
    if (!scope) throw new Error("scope expected");
    expect(
      writeDigestCursor(scope, "chat-1234-secret", 1_700_000_000_000),
    ).toBe(1_700_000_000_000);
    const serialized = JSON.stringify(storedEntries());
    for (const secret of [
      "chat-1234-secret",
      "alice",
      "example.com",
      "project-secret-name",
      "private-repo",
      "127.0.0.1",
    ])
      expect(serialized).not.toContain(secret);
    const [[, value]] = storedEntries();
    expect(JSON.parse(value)).toEqual({
      v: 1,
      chats: [[`c${hashIdentity("chat-1234-secret")}`, 1_700_000_000_000]],
    });
    expect(readDigestCursor(scope, "chat-1234-secret")).toBe(1_700_000_000_000);
  });

  test("isolates chats and scopes and never moves a cursor backwards", () => {
    const first = digestScope(scopeInput) ?? "";
    const second =
      digestScope({ ...scopeInput, account: { role: "user", id: "bob" } }) ??
      "";
    writeDigestCursor(first, "chat", 200);
    expect(readDigestCursor(first, "other-chat")).toBeNull();
    expect(readDigestCursor(second, "chat")).toBeNull();
    expect(writeDigestCursor(first, "chat", 100)).toBe(200);
    expect(writeDigestCursor(first, "chat", 300)).toBe(300);
    expect(readDigestCursor(first, "chat")).toBe(300);
    expect(writeDigestCursor(first, "chat", Number.NaN)).toBeNull();
    expect(writeDigestCursor(first, "chat", -1)).toBeNull();
  });

  test("keeps the most recently marked chats within the cap", () => {
    const scope = digestScope(scopeInput) ?? "";
    for (let index = 0; index <= MAX_DIGEST_CURSORS; index += 1)
      writeDigestCursor(scope, `chat-${index}`, index + 1);
    expect(readDigestCursor(scope, "chat-0")).toBeNull();
    expect(readDigestCursor(scope, "chat-1")).toBe(2);
    expect(readDigestCursor(scope, `chat-${MAX_DIGEST_CURSORS}`)).toBe(
      MAX_DIGEST_CURSORS + 1,
    );
    const [[, value]] = storedEntries();
    expect((JSON.parse(value) as { chats: unknown[] }).chats).toHaveLength(
      MAX_DIGEST_CURSORS,
    );
  });

  test("tolerates corrupted storage", () => {
    const scope = digestScope(scopeInput) ?? "";
    localStorage.setItem(DIGEST_CURSOR_STORAGE_PREFIX + scope, "{not json");
    expect(readDigestCursor(scope, "chat")).toBeNull();
    localStorage.setItem(
      DIGEST_CURSOR_STORAGE_PREFIX + scope,
      JSON.stringify({
        v: 1,
        chats: [["x", "nope"], 5, [`c${hashIdentity("chat")}`, 9]],
      }),
    );
    expect(readDigestCursor(scope, "chat")).toBe(9);
    expect(writeDigestCursor(scope, "chat", 10)).toBe(10);
  });

  test("notifies subscribers on writes and on cross-tab storage events", () => {
    const listener = vi.fn();
    const unsubscribe = subscribeDigestCursors(listener);
    writeDigestCursor(digestScope(scopeInput) ?? "", "chat", 5);
    expect(listener).toHaveBeenCalledTimes(1);
    window.dispatchEvent(
      new StorageEvent("storage", { key: `${DIGEST_CURSOR_STORAGE_PREFIX}x` }),
    );
    window.dispatchEvent(new StorageEvent("storage", { key: "unrelated" }));
    expect(listener).toHaveBeenCalledTimes(2);
    unsubscribe();
    writeDigestCursor(digestScope(scopeInput) ?? "", "chat", 6);
    expect(listener).toHaveBeenCalledTimes(2);
  });

  test("does not reuse an in-memory cursor when chat or project scope changes", () => {
    const hook = renderHook(
      ({ scope, chat }: { scope: string | null; chat: string }) =>
        useDigestCursor(scope, chat),
      { initialProps: { scope: null as string | null, chat: "A" } },
    );
    act(() => hook.result.current.markRead(90));
    hook.rerender({ scope: null, chat: "B" });
    expect(hook.result.current.cursor).toBeNull();
    hook.rerender({ scope: "another", chat: "A" });
    expect(hook.result.current.cursor).toBeNull();
  });

  test("the hook persists marks for a known scope and keeps unknown scopes in memory", () => {
    const scope = digestScope(scopeInput);
    const persisted = renderHook(() => useDigestCursor(scope, "chat"));
    expect(persisted.result.current).toMatchObject({
      cursor: null,
      persistent: true,
    });
    act(() => persisted.result.current.markRead(42));
    expect(persisted.result.current.cursor).toBe(42);
    expect(readDigestCursor(scope ?? "", "chat")).toBe(42);

    const before = storedEntries();
    const memory = renderHook(() => useDigestCursor(null, "chat"));
    expect(memory.result.current.persistent).toBe(false);
    act(() => memory.result.current.markRead(7));
    expect(memory.result.current.cursor).toBe(7);
    act(() => memory.result.current.markRead(3));
    expect(memory.result.current.cursor).toBe(7);
    expect(storedEntries()).toEqual(before);
  });
});
