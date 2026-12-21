import Foundation

/// HTML documents loaded into the isolated web views. Pure string builders,
/// unit tested without WebKit.
///
/// Every document starts with our own `<head>`: a Content-Security-Policy that
/// forbids all network and navigation-capable resource types, DNS prefetch
/// off and no referrer. Author markup always comes after it, so the policy is
/// parsed before any author element (author doctype/html/head tags that follow
/// are folded into ours by the HTML parser).
enum RichSandboxDocument {
  /// Interactive HTML (`html` fences and HTML artifacts): inline scripts and
  /// styles run, nothing can be fetched. Mirrors `HTML_PREVIEW_POLICY` and
  /// `REVIEW_ARTIFACT_CSP` in the web GUI.
  static let interactivePolicy =
    "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; font-src data:; media-src data: blob:; connect-src 'none'; frame-src 'none'; child-src 'none'; worker-src 'none'; object-src 'none'; manifest-src 'none'; form-action 'none'; base-uri 'none'"

  /// Drawings (SVG fences, Mermaid output, SVG artifacts): no scripts at all.
  static let drawingPolicy =
    "default-src 'none'; script-src 'none'; style-src 'unsafe-inline'; img-src data:; font-src data:; connect-src 'none'; form-action 'none'; base-uri 'none'"

  /// The Mermaid renderer page: only native-injected Mermaid runs.
  static let rendererPolicy = drawingPolicy

  static let maxInteractiveBytes = 1024 * 1024

  static func head(policy: String) -> String {
    "<meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\" content=\"\(policy)\">"
      + "<meta http-equiv=\"x-dns-prefetch-control\" content=\"off\"><meta name=\"referrer\" content=\"no-referrer\">"
      + "<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">"
  }

  /// Default styles from `wrapArtifactHtml`: `:where()` so author rules win,
  /// opt out with `<html data-artifact-styled>`.
  static let artifactStyles = """
    <style data-refact-artifact>
    :where(html:not([data-artifact-styled])) { color-scheme: light dark; }
    :where(html:not([data-artifact-styled]) body) { margin: 0; font: 14px/1.5 -apple-system, BlinkMacSystemFont, system-ui, sans-serif; color: CanvasText; }
    :where(html:not([data-artifact-styled]) :is(button, input, select, textarea)) { font: inherit; }
    :where(html:not([data-artifact-styled]) img) { max-width: 100%; height: auto; }
    </style>
    """

  static func interactive(_ code: String) -> String {
    let cleaned = stripHazards(code)
    let trimmed = cleaned.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
    let complete = trimmed.hasPrefix("<!doctype") || trimmed.hasPrefix("<html")
    let prefix = "<!DOCTYPE html><html><head>" + head(policy: interactivePolicy) + artifactStyles
    if complete { return prefix + "\n" + cleaned }
    return prefix + "</head><body>\n" + cleaned + "\n</body></html>"
  }

  static func drawing(_ svg: RichSVGDocument) -> String {
    let sizing =
      svg.aspectRatio == nil
      ? "svg{display:block;max-width:100%;height:auto;margin:0 auto}"
      : "svg{display:block;width:calc(100% * var(--rf-zoom, 1));height:auto;margin:0 auto}"
    return "<!DOCTYPE html><html><head>" + head(policy: drawingPolicy)
      + "<style>:root{color-scheme:light dark}html,body{margin:0;padding:0;color:CanvasText;font:13px -apple-system,BlinkMacSystemFont,system-ui,sans-serif}\(sizing)</style>"
      + "</head><body>" + svg.markup + "</body></html>"
  }

  static func rendererShell() -> String {
    "<!DOCTYPE html><html><head>" + head(policy: rendererPolicy)
      + "<style>body{margin:0;font:16px -apple-system,BlinkMacSystemFont,system-ui,sans-serif}</style></head><body></body></html>"
  }

  /// Defense in depth below the CSP and the dead proxy: drop `<base>`, meta
  /// refreshes, every `<link>` (prefetch, preconnect, dns-prefetch, preload,
  /// stylesheets) and hyperlink-auditing `ping` attributes.
  static func stripHazards(_ html: String) -> String {
    var out = html
    let patterns = [
      "<base\\b[^>]*>",
      "<meta\\b[^>]*http-equiv\\s*=\\s*[\"']?\\s*refresh[^>]*>",
      "<link\\b[^>]*>",
    ]
    for pattern in patterns {
      out = out.replacingOccurrences(of: pattern, with: "", options: [.regularExpression, .caseInsensitive])
    }
    out = out.replacingOccurrences(
      of: "(<(?:a|area)\\b[^>]*?)\\s+ping\\s*=\\s*(?:\"[^\"]*\"|'[^']*'|[^\\s>]+)", with: "$1",
      options: [.regularExpression, .caseInsensitive])
    return out
  }

  /// Installed as a page-world user script before author code: records the
  /// last script error and blocked requests as attributes on the root
  /// element, which the app reads from an isolated content world. No message
  /// handler or other native bridge exists.
  static let errorProbe = """
    (function(){
      function root(){ return document.documentElement; }
      function note(name, value){ try { var r = root(); if (r) r.setAttribute(name, String(value).slice(0, 500)); } catch (_) {} }
      window.addEventListener('error', function(e){ if (e && e.message) note('data-refact-error', e.message); }, true);
      window.addEventListener('unhandledrejection', function(e){ note('data-refact-error', 'Unhandled promise rejection: ' + String(e && e.reason)); });
      var blocked = 0;
      document.addEventListener('securitypolicyviolation', function(e){ blocked += 1; note('data-refact-blocked', blocked + ' ' + String(e && e.blockedURI || '')); }, true);
    })();
    """

  /// Evaluated in the isolated world to size the view (`wrapArtifactHtml`'s
  /// resize measurement) and to collect the probe attributes.
  static let measureScript = """
    var d = document.documentElement, b = document.body;
    if (!d) return null;
    var c = Math.max(b ? b.scrollHeight : 0, b ? b.offsetHeight : 0, d.offsetHeight);
    if (!c || d.scrollHeight > d.clientHeight) c = Math.max(c, d.scrollHeight);
    return { h: c + Math.max(0, window.innerHeight - d.clientHeight), e: d.getAttribute('data-refact-error') || '', x: d.getAttribute('data-refact-blocked') || '' };
    """
}

/// Height policy for measured web content (`refact-artifact-resize` handling
/// in `ArtifactBlock.tsx`): growth always applies so the view never scrolls
/// itself, small shrinks are ignored, the result is clamped.
enum RichHeightPolicy {
  static let defaultHeight: Double = 200
  static let maxHeight: Double = 800
  static let minDelta: Double = 5

  static func next(current: Double, measured: Double, maxHeight: Double = maxHeight) -> Double? {
    guard measured.isFinite, measured > 0 else { return nil }
    let target = max(1, min(measured.rounded(.up), maxHeight))
    if target == current || (target < current && current - target <= minDelta) { return nil }
    return target
  }
}
