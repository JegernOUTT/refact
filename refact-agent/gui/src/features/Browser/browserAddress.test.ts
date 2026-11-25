import { describe, expect, it } from "vitest";
import { browserAddress } from "./browserAddress";

describe("browser address", () => {
  it.each([
    [" example.test/a?q=1#top ", "https://example.test/a?q=1#top"],
    ["example.test:8080", "https://example.test:8080/"],
    ["8.8.8.8", "https://8.8.8.8/"],
    ["localhost:8123/path", "http://localhost:8123/path"],
    ["127.0.0.1:8000", "http://127.0.0.1:8000/"],
    ["[::1]:8000/a", "http://[::1]:8000/a"],
    ["192.168.1.2", "http://192.168.1.2/"],
    ["https://localhost", "https://localhost/"],
    ["https://münchen.example/", "https://xn--mnchen-3ya.example/"],
    ["münchen.example/a", "https://xn--mnchen-3ya.example/a"],
    ["view-source:https://example.test", "view-source:https://example.test/"],
    ["http://example.test", "http://example.test/"],
    ["about:blank", "about:blank"],
  ])("normalizes %s", (draft, expected) =>
    expect(browserAddress(draft)).toBe(expected),
  );
  it.each([
    "",
    "foo",
    "//example.test",
    "/example.test",
    "../a.test",
    "./a.test",
    "path/to/page",
    "user@example.test",
    "https://user:pwd@example.test",
    "http://@example.test",
    "ftp://example.test",
    "mailto:me@example.test",
    "about:config",
    "javascript:123",
    "https:/example.test",
    "https:///example.test",
    "data:text/plain,foo",
    "exa mple.test",
    "example.test:99999",
    "example.test:no",
    "example..test",
    "-bad.test",
    "127.1",
    "0x7f000001",
    "foo\\bar.test",
  ])("keeps %s out of navigation", (draft) =>
    expect(browserAddress(draft)).toBeUndefined(),
  );
});
