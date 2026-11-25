import { afterEach, describe, expect, test, vi } from "vitest";

import type { EngineApiConnection } from "./chatCommands";
import { killExec, resizeExec, spawnExec, writeProcessStdin } from "./exec";

const CONNECTION: EngineApiConnection = {
  host: "ide",
  lspPort: 8123,
};

type FetchLike = (
  input: RequestInfo | URL,
  init?: RequestInit,
) => Promise<Response>;

function capturedRequest(
  fetchMock: ReturnType<typeof vi.fn<FetchLike>>,
  index: number,
): Request {
  const [input, init] = fetchMock.mock.calls[index];
  return input instanceof Request ? input : new Request(input, init);
}

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("exec service chat ownership", () => {
  test("sends chat_id on every process operation without changing auth", async () => {
    const fetchMock = vi.fn<FetchLike>().mockImplementation(() =>
      Promise.resolve(
        new Response("{}", {
          status: 200,
          headers: { "Content-Type": "application/json" },
        }),
      ),
    );
    vi.stubGlobal("fetch", fetchMock);

    await spawnExec({ chat_id: "chat-a", pty: true }, CONNECTION, "secret");
    await killExec("process/one", CONNECTION, "chat-a", "secret");
    await resizeExec("process/one", 40, 120, CONNECTION, "chat-a", "secret");
    await writeProcessStdin(
      "process/one",
      "hello",
      CONNECTION,
      "chat-a",
      "secret",
    );

    const spawn = capturedRequest(fetchMock, 0);
    expect(spawn.url).toBe("http://127.0.0.1:8123/v1/exec/spawn");
    await expect(spawn.json()).resolves.toEqual({
      chat_id: "chat-a",
      pty: true,
    });
    for (let index = 0; index < fetchMock.mock.calls.length; index++) {
      const request = capturedRequest(fetchMock, index);
      expect(request.method).toBe("POST");
      expect(request.headers.get("Authorization")).toBe("Bearer secret");
    }

    const kill = capturedRequest(fetchMock, 1);
    expect(kill.url).toBe(
      "http://127.0.0.1:8123/v1/exec/process%2Fone/kill?chat_id=chat-a",
    );
    expect(kill.method).toBe("POST");
    await expect(kill.clone().json()).resolves.toEqual({});

    const resize = capturedRequest(fetchMock, 2);
    await expect(resize.clone().json()).resolves.toEqual({
      rows: 40,
      cols: 120,
      chat_id: "chat-a",
    });

    const stdin = capturedRequest(fetchMock, 3);
    await expect(stdin.clone().json()).resolves.toEqual({
      chars: "hello",
      chat_id: "chat-a",
    });
  });
});
