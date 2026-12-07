export const OAUTH_SECURE_TRANSPORT_MESSAGE =
  "To finish sign-in from another machine, open Refact over HTTPS or through a local SSH tunnel.";

function isLoopbackHttp(url: URL): boolean {
  return (
    url.protocol === "http:" &&
    (url.hostname === "localhost" ||
      url.hostname === "[::1]" ||
      /^127(?:\.\d+){3}$/.test(url.hostname))
  );
}

export function canSubmitOAuthCallback(requestUrl: string): boolean {
  try {
    const page = new URL(window.location.href);
    const target = new URL(requestUrl, page);
    const ide =
      page.origin === "http://refactai" ||
      (page.protocol === "vscode-webview:" &&
        /^[a-z0-9-]+$/i.test(page.hostname));
    if (ide) return isLoopbackHttp(target);
    return (
      (page.protocol === "https:" || isLoopbackHttp(page)) &&
      (target.protocol === "https:" || isLoopbackHttp(target))
    );
  } catch {
    return false;
  }
}
