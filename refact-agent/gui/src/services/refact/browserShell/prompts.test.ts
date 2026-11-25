import { http, HttpResponse } from "msw";
import { describe, expect, it, vi } from "vitest";
import { setUpStore } from "../../../app/store";
import { server } from "../../../utils/mockServer";
import { browserShellError } from "../browserShellApi";
import { isPromptGone, sendShellRequest } from "./prompts";

const ROUTE = "*/v1/browser/project/dialog/respond";

describe("sendShellRequest", () => {
  it("posts the body as JSON to the engine and returns the parsed reply", async () => {
    const seen: {
      method: string;
      contentType: string | null;
      body: unknown;
    }[] = [];
    server.use(
      http.post(ROUTE, async ({ request }) => {
        seen.push({
          method: request.method,
          contentType: request.headers.get("content-type"),
          body: await request.json(),
        });
        return HttpResponse.json({ ok: true });
      }),
    );

    const sent = sendShellRequest(setUpStore(), "dialog/respond", {
      dialog_id: "dlg-1",
      accept: true,
    });

    await expect(sent.outcome).resolves.toEqual({
      ok: true,
      data: { ok: true },
    });
    expect(seen).toEqual([
      {
        method: "POST",
        contentType: "application/json",
        body: { dialog_id: "dlg-1", accept: true },
      },
    ]);
  });

  it("reports an engine refusal in the error shape the shared helpers read", async () => {
    server.use(
      http.post(ROUTE, () =>
        HttpResponse.json(
          { detail: "dialog already closed", code: "stale_prompt" },
          { status: 409 },
        ),
      ),
    );

    const outcome = await sendShellRequest(setUpStore(), "dialog/respond", {})
      .outcome;

    expect(outcome.ok).toBe(false);
    if (outcome.ok) return;
    expect(browserShellError(outcome.error)).toMatchObject({
      status: 409,
      code: "stale_prompt",
    });
    expect(isPromptGone(outcome.error)).toBe(true);
  });

  it("reports a transport failure as an error, never as success", async () => {
    server.use(http.post(ROUTE, () => HttpResponse.error()));

    const outcome = await sendShellRequest(setUpStore(), "dialog/respond", {})
      .outcome;

    expect(outcome.ok).toBe(false);
    if (outcome.ok) return;
    expect(outcome.error).toMatchObject({ status: "FETCH_ERROR" });
  });

  it("drops the request in flight on abort", async () => {
    let dropped = false;
    const reached = { value: false };
    server.use(
      http.post(ROUTE, ({ request }) => {
        reached.value = true;
        request.signal.addEventListener("abort", () => {
          dropped = true;
        });
        return new Promise<Response>(() => undefined);
      }),
    );
    const sent = sendShellRequest(setUpStore(), "dialog/respond", {});
    await vi.waitFor(() => expect(reached.value).toBe(true));

    sent.abort();

    const outcome = await sent.outcome;
    expect(outcome.ok).toBe(false);
    await vi.waitFor(() => expect(dropped).toBe(true));
  });

  it("dispatches nothing, on success or on failure", async () => {
    const store = setUpStore();
    const dispatch = vi.spyOn(store, "dispatch");
    server.use(http.post(ROUTE, () => HttpResponse.json({ ok: true })));
    await sendShellRequest(store, "dialog/respond", { prompt_text: "x" })
      .outcome;
    server.use(
      http.post(ROUTE, () =>
        HttpResponse.json({ detail: "no" }, { status: 500 }),
      ),
    );
    await sendShellRequest(store, "dialog/respond", { prompt_text: "x" })
      .outcome;

    expect(dispatch).not.toHaveBeenCalled();
  });
});
