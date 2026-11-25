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

function httpAddress(value: string): URL | undefined {
  const authority = /^https?:\/\/([^/?#]+)/i.exec(value)?.[1];
  if (!authority || authority.includes("@")) return;
  try {
    const url = new URL(value);
    if (!url.username && !url.password) return url;
  } catch {
    return;
  }
}

export function browserAddress(raw: string): string | undefined {
  const value = raw.trim();
  if (value === "about:blank") return value;
  if (!value || /[\s\\\p{Cc}]/u.test(value)) return;
  if (/^view-source:/i.test(value)) {
    const url = httpAddress(value.slice("view-source:".length));
    return url && `view-source:${url.href}`;
  }
  if (/^https?:\/\//i.test(value)) return httpAddress(value)?.href;
  const authority = value.split(/[/?#]/, 1)[0];
  const host = /^(\[[\da-f:.]+\]|[^:@%]+)(?::\d+)?$/i
    .exec(authority)?.[1]
    .toLowerCase();
  if (!host) return;
  const url = httpAddress(`${localHost(host) ? "http" : "https"}://${value}`);
  if (!url) return;
  if (!host.startsWith("[")) {
    const labels = url.hostname.replace(/\.$/, "").split(".");
    if (!labels.every((label) => dnsLabel.test(label))) return;
    if (labels.length < 2 && url.hostname !== "localhost") return;
    if (ipv4.test(url.hostname) && url.hostname !== host) return;
  }
  return url.href;
}
