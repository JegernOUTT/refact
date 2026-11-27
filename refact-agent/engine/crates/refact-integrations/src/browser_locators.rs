use crate::browser_models::{BrowserTextMode, ElementInfo};

macro_rules! utf16_prefix_js {
    () => {
        r#"function utf16Prefix(text, limit) {
  if (text.length <= limit) return text;
  if (limit > 0 && text.codePointAt(limit - 1) > 0xffff) limit--;
  return text.slice(0, limit);
}"#
    };
}

const UTF16_PREFIX_JS: &str = utf16_prefix_js!();
const HTML_TRUNCATION_MARKER: &str = "... (truncated)";
pub const GET_HTML_MAX_CHARS: usize = 5_000;

pub const INSPECT_ELEMENT_JS: &str = concat!(
    r#"
if (!window.__refact_inspect_element) {
  "#,
    utf16_prefix_js!(),
    r#"
  window.__refact_inspect_element = function(el, count) {
    var rect = el.getBoundingClientRect();
    var tag = el.tagName.toLowerCase();
    var visibility = window.getComputedStyle(el).visibility;
    var target = (tag === 'label' && el.control) ? el.control : el;
    var targetTag = target.tagName.toLowerCase();
    var inputType = (targetTag === 'input') ? (target.type || 'text').toLowerCase() : null;
    var fieldKind = 'unknown';
    if (targetTag === 'textarea') { fieldKind = 'textarea'; }
    else if (targetTag === 'select') { fieldKind = 'select'; }
    else if (target.isContentEditable) { fieldKind = 'content_editable'; }
    else if (targetTag === 'input') {
      var typeMap = {
        'text': 'text_input', 'password': 'password_input',
        'email': 'email_input', 'search': 'search_input',
        'number': 'number_input', 'tel': 'tel_input',
        'url': 'url_input', 'date': 'date_input',
        'datetime-local': 'date_input', 'month': 'date_input',
        'week': 'date_input', 'time': 'date_input',
        'file': 'file_input', 'hidden': 'hidden_input',
        'checkbox': 'checkbox', 'radio': 'radio'
      };
      fieldKind = typeMap[inputType] || 'text_input';
    }
    return {
      found: true, count: count,
      tag: tag, input_type: inputType,
      id: el.id || null, name: el.name || null,
      placeholder: el.placeholder || null,
      aria_label: el.getAttribute('aria-label') || null,
      role: el.getAttribute('role') || null,
      visible: rect.width > 0 && rect.height > 0 && visibility !== 'hidden' && visibility !== 'collapse',
      enabled: !el.disabled,
      readonly: !!target.readOnly,
      content_editable: !!target.isContentEditable,
      value: (target.value !== undefined) ? String(target.value) : null,
      inner_text: utf16Prefix(el.innerText || '', 500),
      bbox: { x: rect.x, y: rect.y, width: rect.width, height: rect.height },
      field_kind: fieldKind
    };
  };
}
"#,
);

pub fn parse_element_info(json_str: &str) -> Result<ElementInfo, String> {
    let value: serde_json::Value =
        serde_json::from_str(json_str).map_err(|e| format!("Invalid JSON from browser: {}", e))?;

    if let Some(err) = value.get("error").and_then(|v| v.as_str()) {
        return Err(err.to_string());
    }

    serde_json::from_value(value).map_err(|e| format!("Failed to parse ElementInfo: {}", e))
}

pub fn js_click_element() -> &'static str {
    r#"function() {
  var el = this;
  if (!el) return JSON.stringify({error: 'No resolved element'});
  el.scrollIntoView({block: 'center', behavior: 'instant'});
  var rect = el.getBoundingClientRect();
  var cx = rect.left + rect.width / 2;
  var cy = rect.top + rect.height / 2;
  var opts = {bubbles: true, cancelable: true, view: window, clientX: cx, clientY: cy, button: 0};
  var events = ['pointerover', 'pointerenter', 'pointerdown', 'mousedown', 'pointerup', 'mouseup', 'click'];
  for (var i = 0; i < events.length; i++) {
    var type = events[i];
    var ev;
    if (type.indexOf('pointer') === 0 && typeof PointerEvent === 'function') {
      ev = new PointerEvent(type, opts);
    } else {
      ev = new MouseEvent(type, opts);
    }
    el.dispatchEvent(ev);
  }
  return JSON.stringify({ok: true});
}"#
}

pub fn js_hover_element() -> &'static str {
    r#"function() {
  var el = this;
  if (!el) return JSON.stringify({error: 'No resolved element'});
  el.scrollIntoView({block: 'center', behavior: 'instant'});
  el.dispatchEvent(new MouseEvent('mouseover', {bubbles: true}));
  el.dispatchEvent(new MouseEvent('mouseenter', {bubbles: true}));
  return JSON.stringify({ok: true});
}"#
}

pub fn js_focus_element() -> &'static str {
    r#"function() {
  var el = this;
  if (!el) return JSON.stringify({error: 'No resolved element'});
  el.scrollIntoView({block: 'center', behavior: 'instant'});
  el.focus();
  return JSON.stringify({ok: true});
}"#
}

pub fn js_blur_element() -> &'static str {
    r#"function() {
  var el = this;
  if (!el) return JSON.stringify({error: 'No resolved element'});
  el.blur();
  return JSON.stringify({ok: true});
}"#
}

pub fn js_scroll_to_element() -> &'static str {
    r#"function() {
  var el = this;
  if (!el) return JSON.stringify({error: 'No resolved element'});
  el.scrollIntoView({block: 'center', behavior: 'smooth'});
  return JSON.stringify({ok: true});
}"#
}

pub fn js_get_text() -> &'static str {
    r#"function() {
  var el = this;
  if (!el) return JSON.stringify({error: 'No resolved element'});
  return JSON.stringify({ok: true, text: el.innerText || ''});
}"#
}

pub fn js_get_html() -> String {
    format!(
        r#"function() {{
  var el = this;
  if (!el) return JSON.stringify({{error: 'No resolved element'}});
  {UTF16_PREFIX_JS}
  var full = el.outerHTML;
  var truncated = full.length > {GET_HTML_MAX_CHARS};
  var html = truncated ? utf16Prefix(full, {GET_HTML_MAX_CHARS}) + '{HTML_TRUNCATION_MARKER}' : full;
  return JSON.stringify({{ok: true, html: html, truncated: truncated, total_chars: full.length}});
}}"#
    )
}

pub fn js_dom_snapshot(selector: &str, limit: usize) -> String {
    format!(
        r#"(function() {{
  var el = document.querySelector({selector});
  if (!el) return JSON.stringify({{error: 'Selector not found'}});
  {UTF16_PREFIX_JS}
  var full = el.outerHTML;
  var truncated = full.length > {limit};
  var html = truncated ? utf16Prefix(full, {limit}) + '{HTML_TRUNCATION_MARKER}' : full;
  return JSON.stringify({{ok: true, html: html, length: full.length, truncated: truncated, max_chars: {limit}}});
}})()"#,
        selector = js_string_literal(selector),
    )
}

pub fn js_get_attribute(attribute: &str) -> String {
    format!(
        r#"function() {{
  var el = this;
  if (!el) return JSON.stringify({{error: 'No resolved element'}});
  var val = el.getAttribute({});
  return JSON.stringify({{ok: true, value: val}});
}}"#,
        js_string_literal(attribute),
    )
}

pub fn js_input_value() -> &'static str {
    r#"function() {
  var el = this;
  if (!el) return JSON.stringify({error: 'No resolved element'});
  var tag = el.tagName.toLowerCase();
  if (tag !== 'input' && tag !== 'textarea' && tag !== 'select') {
    return JSON.stringify({error: 'Node is not an <input>, <textarea> or <select> element'});
  }
  return JSON.stringify({ok: true, value: String(el.value)});
}"#
}

pub fn js_element_text(mode: BrowserTextMode) -> &'static str {
    match mode {
        BrowserTextMode::InnerText => {
            r#"function() {
  var el = this;
  if (!el) return JSON.stringify({error: 'No resolved element'});
  return JSON.stringify({ok: true, text: el.innerText || ''});
}"#
        }
        BrowserTextMode::TextContent => {
            r#"function() {
  var el = this;
  if (!el) return JSON.stringify({error: 'No resolved element'});
  return JSON.stringify({ok: true, text: el.textContent || ''});
}"#
        }
    }
}

pub fn js_extract_links(limit: usize) -> String {
    format!(
        r#"(function() {{
  var scope = document;
  var anchors = Array.from(scope.querySelectorAll('a[href]'));
  var links = anchors.slice(0, {limit}).map(function(a) {{
    return {{url: a.href, text: (a.innerText || '').trim().substring(0, 200)}};
  }});
  return JSON.stringify({{ok: true, links: links, total: anchors.length}});
}})()"#,
    )
}

pub fn js_extract_table() -> &'static str {
    r#"function() {
  var el = this;
  if (!el) return JSON.stringify({error: 'No resolved element'});
  var table = (el.tagName === 'TABLE') ? el : el.querySelector('table');
  if (!table) return JSON.stringify({error: 'No table found'});
  var rows = Array.from(table.rows);
  var data = rows.slice(0, 100).map(function(row) {
    return Array.from(row.cells).map(function(cell) {
      return (cell.innerText || '').trim().substring(0, 500);
    });
  });
  return JSON.stringify({ok: true, rows: data, total_rows: rows.length});
}"#
}

pub fn js_highlight_element() -> &'static str {
    r#"function() {
  var el = this;
  if (!el) return JSON.stringify({error: 'No resolved element'});
  el.style.outline = '3px solid #E7150D';
  el.style.outlineOffset = '2px';
  setTimeout(function() { el.style.outline = ''; el.style.outlineOffset = ''; }, 3000);
  return JSON.stringify({ok: true});
}"#
}

pub const DISMISS_OVERLAY_SELECTORS: [&str; 16] = [
    "[id*=\"cookie\"] button[id*=\"accept\"]",
    "[id*=\"cookie\"] button[id*=\"agree\"]",
    "[class*=\"cookie\"] button[class*=\"accept\"]",
    "[id*=\"consent\"] button[id*=\"accept\"]",
    "[class*=\"consent\"] button[class*=\"accept\"]",
    "[id*=\"gdpr\"] button",
    "button[id*=\"accept-all\"]",
    "button[class*=\"accept-all\"]",
    "#onetrust-accept-btn-handler",
    ".cc-btn.cc-dismiss",
    "[data-testid*=\"cookie\"] button",
    "[data-testid*=\"accept\"]",
    "dialog[open] button[aria-label=\"Close\"]",
    "dialog[open] button[aria-label=\"Dismiss\"]",
    "[role=\"dialog\"] button[aria-label=\"Close\"]",
    "[role=\"dialog\"] button[aria-label=\"Dismiss\"]",
];

const DISMISS_OVERLAY_REMOVAL_JS: &str = r#"
  if (document.body) {
    const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_ALL);
    const overlays = [];
    const maxNodes = 4096;
    for (let i = 0; i < maxNodes; i++) {
      const el = walker.nextNode();
      if (!el) break;
      if (el.nodeType !== Node.ELEMENT_NODE) continue;
      const style = window.getComputedStyle(el);
      if (style.position !== 'fixed' || !(Number(style.zIndex) > 1000)) continue;
      const rect = el.getBoundingClientRect();
      if (rect.width > window.innerWidth * 0.5 && rect.height > window.innerHeight * 0.3) {
        overlays.push(el);
      }
    }
    if (!dryRun) overlays.forEach(el => el.remove());
    count += overlays.length;
    removed += overlays.length;
  }"#;

fn overlay_selectors_js() -> String {
    DISMISS_OVERLAY_SELECTORS
        .iter()
        .map(|selector| js_string_literal(selector))
        .collect::<Vec<_>>()
        .join(", ")
}

const FIRST_VISIBLE_DISMISS_TARGET_JS: &str = "(doc, selector) => Array.from(doc.querySelectorAll(selector)).find(node => node.offsetWidth > 0 && node.offsetHeight > 0)";

pub fn js_is_overlay_dismiss_target() -> String {
    let selectors = overlay_selectors_js();
    format!("function() {{ const firstVisibleDismissTarget = {FIRST_VISIBLE_DISMISS_TARGET_JS}; return [{selectors}].some(selector => firstVisibleDismissTarget(this.ownerDocument, selector)?.contains(this)); }}")
}

pub fn js_dismiss_overlays(dry_run: bool, aggressive: bool) -> String {
    let selectors = overlay_selectors_js();
    let removal = if aggressive {
        DISMISS_OVERLAY_REMOVAL_JS
    } else {
        ""
    };
    format!(
        r#"(function() {{
  var dryRun = {dry_run};
  var count = 0;
  var removed = 0;
  var selectors = [{selectors}];
  const firstVisibleDismissTarget = {FIRST_VISIBLE_DISMISS_TARGET_JS};
  selectors.forEach(function(sel) {{
    try {{
      var btn = firstVisibleDismissTarget(document, sel);
      if (btn) {{
        if (!dryRun) btn.click();
        count++;
      }}
    }} catch(e) {{}}
  }});{removal}
  return JSON.stringify({{ok: true, count: count, removed: removed}});
}})()"#
    )
}

pub fn js_check_text_present(text: &str) -> String {
    format!(
        r#"(function() {{
  var target = {};
  return document.body && document.body.innerText && document.body.innerText.includes(target);
}})()"#,
        js_string_literal(text),
    )
}

pub fn js_string_literal(s: &str) -> String {
    let mut result = String::with_capacity(s.len() + 8);
    result.push('\'');
    for ch in s.chars() {
        match ch {
            '\'' => result.push_str("\\'"),
            '\\' => result.push_str("\\\\"),
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            '\0' => result.push_str("\\0"),
            _ => result.push(ch),
        }
    }
    result.push('\'');
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_probe_dismissal_and_target_check_share_visible_candidate_rule() {
        for script in [
            js_dismiss_overlays(false, false),
            js_dismiss_overlays(true, false),
            js_is_overlay_dismiss_target(),
        ] {
            assert!(script.contains(FIRST_VISIBLE_DISMISS_TARGET_JS));
        }
    }

    #[test]
    fn test_js_string_literal_with_backslash() {
        assert_eq!(js_string_literal("a\\b"), "'a\\\\b'");
    }

    #[test]
    fn test_js_string_literal_with_newline() {
        assert_eq!(js_string_literal("a\nb"), "'a\\nb'");
    }

    #[test]
    fn test_js_string_literal_complex_selector() {
        let s = "button[data-testid='submit'], .form-submit";
        let lit = js_string_literal(s);
        assert_eq!(lit, "'button[data-testid=\\'submit\\'], .form-submit'");
    }

    #[test]
    fn test_parse_element_info_error() {
        let json = r#"{"error": "Element not found", "count": 0}"#;
        let result = parse_element_info(json);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Element not found"));
    }

    #[test]
    fn test_parse_element_info_invalid_json() {
        let result = parse_element_info("not json");
        assert!(result.is_err());
    }
}
