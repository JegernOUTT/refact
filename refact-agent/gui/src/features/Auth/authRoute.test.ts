import { describe, expect, it, vi } from "vitest";
import { parseAuthRoute, type AuthLinkKind, type AuthRoute } from "./authRoute";

const ORIGIN = "http://refact.example:8001";
const PAGES = [`${ORIGIN}/`, `${ORIGIN}/p/project/`];
const BASE64URL = "_gY1XqjdCuKJ1mkwFZ_KyRUygJ3TDEW4WG3-YCrmMW8";
const HEX = "9a345a33fdd3fade1910705e273d64c060cd92334dc9532f0e4bbbf77f45ea93";
const UUID = "3f2b8c1e-9a4d-4e6b-8f0a-2c7d5e1b9a63";
const LONG = "x".repeat(257);
const DOTTED = "v1.abc~def";

const VALID: [string, AuthRoute][] = [
  ["#/sign-in", { type: "sign-in" }],
  ["#/sign-in?error=invalid", { type: "sign-in", failed: true }],
  [`#/invite/${BASE64URL}`, { type: "invite", code: BASE64URL }],
  [`#/invite/${UUID}`, { type: "invite", code: UUID }],
  [`#/invite/${LONG}`, { type: "invite", code: LONG }],
  [`#/reset/${HEX}`, { type: "reset", code: HEX }],
  [`#/reset/${BASE64URL}`, { type: "reset", code: BASE64URL }],
  [`#/invite/${DOTTED}`, { type: "invite", code: DOTTED }],
  [`#/reset/${DOTTED}`, { type: "reset", code: DOTTED }],
  ["#/invite/a.", { type: "invite", code: "a." }],
  [`#/invite/${BASE64URL}.`, { type: "invite", code: `${BASE64URL}.` }],
  [`#/reset/${HEX}~`, { type: "reset", code: `${HEX}~` }],
  ["#/invite/...", { type: "invite", code: "..." }],
  ["#/reset/..a", { type: "reset", code: "..a" }],
];

const INVALID: [string, AuthLinkKind][] = [
  ["#/sign-in/", "sign-in"],
  [`#/sign-in/${BASE64URL}`, "sign-in"],
  ["#/sign-in?next=%2F", "sign-in"],
  ["#/sign-in?error=invalid&next=/", "sign-in"],
  ["#/sign-in?error=unknown", "sign-in"],
  ["#/sign-in/..", "sign-in"],
  ["#/invite", "invite"],
  ["#/invite/", "invite"],
  [`#/invite/${BASE64URL}/`, "invite"],
  [`#/invite/${BASE64URL}/extra`, "invite"],
  [`#/invite//${BASE64URL}`, "invite"],
  [`#/invite/${BASE64URL}?ref=mail`, "invite"],
  [`#/invite/${BASE64URL}#again`, "invite"],
  [`#/invite/${BASE64URL}%2Fextra`, "invite"],
  [`#/invite%2F${BASE64URL}`, "invite"],
  [`#/invite/${BASE64URL}%252F`, "invite"],
  [`#/invite/${BASE64URL}%5Cextra`, "invite"],
  [`#/invite/%5F${BASE64URL.slice(1)}`, "invite"],
  ["#/invite/v1.abc%7Edef", "invite"],
  ["#/invite/%zz", "invite"],
  ["#/invite/%E0%A4%A", "invite"],
  [`#/invite/${BASE64URL.slice(0, 20)} ${BASE64URL.slice(20)}`, "invite"],
  ["#/invite/.", "invite"],
  ["#/invite/..", "invite"],
  [`#/invite/./${BASE64URL}`, "invite"],
  [`#/invite/../${BASE64URL}`, "invite"],
  ["#/invite/%2E", "invite"],
  ["#/invite/%2e%2e", "invite"],
  [`#/invite/${UUID}\\x`, "invite"],
  ["#/reset", "reset"],
  ["#/reset/", "reset"],
  ["#/reset/.", "reset"],
  ["#/reset/..", "reset"],
  ["#/reset/.%2E", "reset"],
  [`#/reset/${HEX}/.`, "reset"],
  [`#/reset/${HEX}/..`, "reset"],
  [`#/reset/${HEX}/${HEX}`, "reset"],
  [`#/reset/${HEX};v=1`, "reset"],
  [`#/reset/${HEX}&x=1`, "reset"],
  [`#/reset/${HEX}=`, "reset"],
  [`#/reset/${HEX.slice(0, 32)}%00${HEX.slice(32)}`, "reset"],
  ["#/reset/пароль", "reset"],
];

const UNRELATED = [
  "",
  "#",
  "#/",
  "#/chat/chat-1",
  "#/app/my-app",
  "#/task/task_1/card/T-2",
  "#/settings/privacy",
  "#/file/%2Fworkspace%2Fa.ts",
  "#/dashboard",
  "#/chat/invite",
  "#section-2",
  "#sign-in",
  `#invite/${BASE64URL}`,
  `#!/invite/${BASE64URL}`,
  "#/sign-ins",
  `#/invites/${BASE64URL}`,
  `#/reset-password/${HEX}`,
  `#/Invite/${BASE64URL}`,
  "#/SIGN-IN",
  `#/%69nvite/${BASE64URL}`,
  `#/./invite/${BASE64URL}`,
  `#/chat/../invite/${BASE64URL}`,
  `#/app/my-app/../../reset/${HEX}`,
];

describe("parseAuthRoute", () => {
  describe.each(PAGES)("recipient links on %s", (page) => {
    const recipient = (fragment: string) => new URL(`${page}${fragment}`);

    it.each(VALID)("opens %s", (fragment, route) => {
      const url = recipient(fragment);
      expect(parseAuthRoute(url.hash)).toStrictEqual(route);
      expect(`${url.origin}${url.pathname}`).toBe(page);
    });

    it.each(INVALID)("reports %s as an invalid %s link", (fragment, kind) => {
      expect(parseAuthRoute(recipient(fragment).hash)).toStrictEqual({
        type: "invalid",
        kind,
      });
    });

    it.each(UNRELATED)("leaves %j to ordinary navigation", (fragment) => {
      expect(parseAuthRoute(recipient(fragment).hash)).toStrictEqual({
        type: "none",
      });
    });
  });

  it("accepts long codes and refuses them with an escape appended", () => {
    const code = `v1.${"Ab9-_.~".repeat(20_000)}`;
    expect(parseAuthRoute(`#/invite/${code}`)).toStrictEqual({
      type: "invite",
      code,
    });
    expect(parseAuthRoute(`#/reset/${code}%2F`)).toStrictEqual({
      type: "invalid",
      kind: "reset",
    });
  });

  it.each<[string, AuthRoute]>([
    [
      `${ORIGIN}/p/project/?refact_ide_bus=1#/reset/${HEX}`,
      { type: "reset", code: HEX },
    ],
    [`${ORIGIN}/invite/${BASE64URL}`, { type: "none" }],
    [`${ORIGIN}/p/project/reset/${HEX}`, { type: "none" }],
    [`${ORIGIN}/sign-in`, { type: "none" }],
    [`${ORIGIN}/?invite=${BASE64URL}`, { type: "none" }],
    [`${ORIGIN}/p/project/?reset=${HEX}#/chat/chat-1`, { type: "none" }],
  ])("reads only the hash of %s", (href, route) => {
    expect(parseAuthRoute(new URL(href).hash)).toStrictEqual(route);
  });

  it.each<[string, AuthLinkKind]>([
    [`#/invite/${BASE64URL} `, "invite"],
    [`#/invite/ ${BASE64URL}`, "invite"],
    [`#/invite/${BASE64URL}\t`, "invite"],
    [`#/invite/${BASE64URL}\n`, "invite"],
    [`#/invite\n/${BASE64URL}`, "invite"],
    [`#/reset/${HEX}\u0000`, "reset"],
    [`#/reset/${HEX}\u007f`, "reset"],
    [`#/reset/${HEX}\u00a0`, "reset"],
    [`#/reset/${HEX}\u2028`, "reset"],
    ["#/sign-in ", "sign-in"],
    ["#/sign-in\n", "sign-in"],
  ])("rejects raw whitespace and control characters in %j", (hash, kind) => {
    expect(parseAuthRoute(hash)).toStrictEqual({ type: "invalid", kind });
  });

  it("reads the location hash without navigating, fetching or logging", () => {
    window.history.replaceState(
      null,
      "",
      `/p/project/?refact_ide_bus=1#/invite/${BASE64URL}`,
    );
    const href = window.location.href;
    const entries = window.history.length;
    const spies = [
      vi.spyOn(globalThis, "fetch"),
      vi.spyOn(window.history, "pushState"),
      vi.spyOn(window.history, "replaceState"),
      ...(["debug", "error", "info", "log", "warn"] as const).map((method) =>
        vi.spyOn(console, method),
      ),
    ];
    try {
      expect(parseAuthRoute(window.location.hash)).toStrictEqual({
        type: "invite",
        code: BASE64URL,
      });
      for (const [hash] of [...VALID, ...INVALID]) parseAuthRoute(hash);
      for (const hash of UNRELATED) parseAuthRoute(hash);
      expect(window.location.href).toBe(href);
      expect(window.history.length).toBe(entries);
      for (const spy of spies) expect(spy).not.toHaveBeenCalled();
    } finally {
      for (const spy of spies) spy.mockRestore();
    }
  });
});
