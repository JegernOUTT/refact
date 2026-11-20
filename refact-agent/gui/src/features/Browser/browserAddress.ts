const dnsLabel = /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/i;
const ipv4 = /^\d{1,3}(?:\.\d{1,3}){3}$/;

function localHost(host: string) {
  return (
    host === "localhost" ||
    host.endsWith(".localhost") ||
    host === "[::1]" ||
    /^\[(?:f[cd][\da-f]{2}|fe[89ab][\da-f]):/i.test(host) ||
    (ipv4.test(host) &&
      /^(?:127\.|10\.|192\.168\.|172\.(?:1[6-9]|2\d|3[01])\.)/.test(host))
  );
}

export function browserAddress(raw: string): string | undefined {
  const value = raw.trim();
  if (value === "about:blank") return value;
  if (!value || /[\s\\]/u.test(value)) return;
  const scheme = /^https?:\/\//i.exec(value)?.[0];
  const authority = value.slice(scheme?.length ?? 0).split(/[/?#]/, 1)[0];
  if (scheme) {
    if (!authority || authority.includes("@")) return;
    try {
      return new URL(value).href;
    } catch {
      return;
    }
  }
  const match = /^(\[[\da-f:.]+\]|[\w.-]+)(?::\d+)?$/i.exec(authority);
  if (!match) return;
  const host = match[1].toLowerCase();
  if (!host.startsWith("[")) {
    const labels = host.split(".");
    if (!labels.every((label) => dnsLabel.test(label))) return;
    if (labels.length < 2 && host !== "localhost") return;
  }
  try {
    const url = new URL(`${localHost(host) ? "http" : "https"}://${value}`);
    // Do not expand WHATWG's shorthand/hex/octal IPv4 spellings into a different host.
    if (ipv4.test(url.hostname) && url.hostname !== host) return;
    return url.href;
  } catch {
    return;
  }
}
