(() => {
  const KEY = "__refact_shell_find";
  if (globalThis[KEY]) return globalThis[KEY];

  const NAME = "shell-find";
  const BASE = "refact-find";
  const ACTIVE = "refact-find-active";
  const REPORT_DELAY_MS = 250;
  const MAX_REPORT_DELAY_MS = 5000;
  const MAX_RECTS = 200;
  const MAX_DEPTH = 1500;
  const MAX_FRAME_DEPTH = 16;
  const MAX_SCROLL_TEXT = 200000;
  const SKIPPED = new Set([
    "script", "style", "noscript", "template", "head", "title", "desc", "metadata",
    "select", "option", "optgroup", "iframe", "frame", "frameset",
    "object", "embed", "canvas", "video", "audio",
  ]);
  const FIELD_TYPES = new Set(["text", "search", "url", "tel", "email", "number"]);
  const OBSERVE = {
    childList: true,
    characterData: true,
    subtree: true,
    attributes: true,
    attributeFilter: ["class", "style", "hidden", "open", "type"],
    attributeOldValue: true,
  };
  const VISIBILITY = { checkVisibilityCSS: true, visibilityProperty: true };
  const SCROLLABLE = /auto|scroll|overlay/;
  const NON_ASCII = /[^\u0000-\u007f]/;
  const HANGUL = /[\uac00-\ud7a3]/g;
  const CLUSTER = /[^\p{M}]\p{M}*|\p{M}+/gu;
  const ANY_MARK = /\p{M}/u;
  const MARKS = new RegExp(
    "([\\u0438\\u0418]\\u0306)|[\\u0300-\\u036f\\u1ab0-\\u1aff\\u1dc0-\\u1dff\\u20d0-\\u20ff\\ufe20-\\ufe2f\\u0591-\\u05bd\\u05bf\\u05c1\\u05c2\\u05c4\\u05c5\\u05c7\\u0610-\\u061a\\u064b-\\u065f\\u0670\\u0e48-\\u0e4b]",
    "g",
  );
  const LETTER = /[\u00df\u1e9e\u00e6\u00c6\u0153\u0152\u00f8\u00d8\u0111\u0110\u00f0\u00d0\u0142\u0141\u0127\u0126\u0140\u013f]/;
  const LETTERS = new RegExp(LETTER.source, "g");
  const COMPAT = /[\u00b2\u00b3\u00b9\u2070-\u209f\ufb00-\ufb06\uff01-\uff5e]/;
  const EXPANSIONS = {
    "\u00df": "ss", "\u1e9e": "SS", "\u00e6": "ae", "\u00c6": "AE", "\u0153": "oe", "\u0152": "OE",
    "\u00f8": "o", "\u00d8": "O", "\u0111": "d", "\u0110": "D", "\u00f0": "d", "\u00d0": "D",
    "\u0142": "l", "\u0141": "L", "\u0127": "h", "\u0126": "H", "\u0140": "l", "\u013f": "L",
  };
  const FIELDS = new WeakMap();
  const canHighlight =
    typeof Highlight === "function" && typeof CSS === "object" && CSS !== null && !!CSS.highlights;
  let state = null;
  let measurer = null;

  function styled() {
    if (!canHighlight || !document.documentElement) return false;
    const present = CSS.highlights.has(BASE);
    if (!present) CSS.highlights.set(BASE, new Highlight());
    const color = getComputedStyle(document.documentElement, "::highlight(" + BASE + ")")
      .backgroundColor;
    if (!present) CSS.highlights.delete(BASE);
    return color !== "rgba(0, 0, 0, 0)" && color !== "transparent";
  }

  function stable(text, accents) {
    return (
      text.normalize("NFD") === text &&
      !ANY_MARK.test(text) &&
      !(accents && (LETTER.test(text) || COMPAT.test(text)))
    );
  }

  function fold(text, accents) {
    if (!NON_ASCII.test(text) || stable(text.replace(HANGUL, ""), accents)) return null;
    const pieces = [];
    const from = [];
    for (const cluster of text.matchAll(CLUSTER)) {
      const whole = cluster[0];
      const code = whole.codePointAt(0);
      let piece = whole;
      if (!(whole.length === 1 && ((code >= 0xac00 && code <= 0xd7a3) || code < 0x80))) {
        piece = whole.normalize(accents && COMPAT.test(whole) ? "NFKD" : "NFD");
        if (accents) {
          piece = piece
            .replace(MARKS, (_, keep) => keep || "")
            .replace(LETTERS, (letter) => EXPANSIONS[letter]);
        }
      }
      pieces.push(piece);
      for (let index = 0; index < piece.length; index++) from.push(cluster.index);
    }
    return { text: pieces.join(""), from };
  }

  function needleOf(query, accents) {
    const folded = fold(query, accents);
    return folded ? folded.text : query;
  }

  function buildPattern(needle, matchCase, wholeWord, literal) {
    let source = needle.replace(/[\\^$.*+?()[\]{}|\/]/g, "\\$&");
    if (!literal) source = source.replace(/\s+/g, "\\s+");
    if (wholeWord) {
      source = "(?<![\\p{L}\\p{M}\\p{N}_])" + source + "(?![\\p{L}\\p{M}\\p{N}_])";
    }
    return new RegExp(source, matchCase ? "gu" : "giu");
  }

  function matches(text, accents, pattern, take) {
    const folded = fold(text, accents);
    const haystack = folded ? folded.text : text;
    const from = folded ? folded.from : null;
    pattern.lastIndex = 0;
    for (let found = pattern.exec(haystack); found; found = pattern.exec(haystack)) {
      let start = found.index;
      let end = start + found[0].length;
      if (from) {
        const inside =
          (start > 0 && from[start] === from[start - 1]) ||
          (end < haystack.length && from[end] === from[end - 1]);
        if (inside) {
          pattern.lastIndex = start + (haystack.codePointAt(start) > 0xffff ? 2 : 1);
          continue;
        }
        start = from[start];
        end = end < from.length ? from[end] : text.length;
      }
      if (!take(start, end)) return false;
    }
    return true;
  }

  function partAt(parts, index) {
    let low = 0;
    let high = parts.length - 1;
    while (low < high) {
      const middle = (low + high + 1) >> 1;
      if (parts[middle].start <= index) low = middle;
      else high = middle - 1;
    }
    return parts[low];
  }

  function toRange(parts, start, end) {
    const first = partAt(parts, start);
    const last = partAt(parts, end - 1);
    const range = new Range();
    range.setStart(first.node, start - first.start);
    range.setEnd(last.node, end - last.start);
    return range;
  }

  function searchable(node, style) {
    if (node.localName === "textarea") return style.webkitTextSecurity === "none";
    return FIELD_TYPES.has(node.type) && style.webkitTextSecurity === "none";
  }

  function collect(query, matchCase, wholeWord, limit, shadowRoots) {
    const accents = !matchCase;
    const needle = needleOf(query, accents);
    const ranges = [];
    let capped = false;
    if (!needle) return { ranges, capped };
    const pattern = buildPattern(needle, matchCase, wholeWord, false);
    const literal = buildPattern(needle, matchCase, wholeWord, true);
    let text = "";
    let parts = [];

    const scan = () => {
      matches(text, accents, pattern, (start, end) => {
        if (ranges.length >= limit) {
          capped = true;
          return false;
        }
        ranges.push(toRange(parts, start, end));
        return true;
      });
    };
    const scanField = (element) => {
      if (!element.value) return;
      matches(element.value, accents, literal, (start, end) => {
        if (ranges.length >= limit) {
          capped = true;
          return false;
        }
        const range = new Range();
        range.selectNode(element);
        FIELDS.set(range, { element, start, end });
        ranges.push(range);
        return true;
      });
    };
    const flush = () => {
      if (text && !capped) scan();
      text = "";
      parts = [];
    };
    const children = (parent, depth) => {
      for (let child = parent.firstChild; child && !capped; child = child.nextSibling) {
        visit(child, depth + 1);
      }
    };
    const visit = (node, depth) => {
      if (capped || depth > MAX_DEPTH) return;
      if (node.nodeType === 3) {
        if (node.data) {
          parts.push({ node, start: text.length });
          text += node.data;
        }
        return;
      }
      if (node.nodeType === 9 || node.nodeType === 11) {
        children(node, depth);
        return;
      }
      if (node.nodeType !== 1) return;
      const name = node.localName;
      if (SKIPPED.has(name)) {
        flush();
        return;
      }
      const style = getComputedStyle(node);
      const display = style.display;
      if (display === "none") {
        flush();
        return;
      }
      const transparent = display === "contents";
      if (!transparent && typeof node.checkVisibility === "function" && !node.checkVisibility(VISIBILITY)) {
        flush();
        return;
      }
      if (name === "input" || name === "textarea") {
        flush();
        if (searchable(node, style)) scanField(node);
        return;
      }
      const inline = transparent || display === "inline" || display.startsWith("ruby");
      if (!inline || name === "br") flush();
      if (name === "br") return;
      const assigned = name === "slot" ? node.assignedNodes() : [];
      if (assigned.length) {
        flush();
        for (const slotted of node.assignedNodes({ flatten: true })) visit(slotted, depth + 1);
        flush();
      } else if (node.shadowRoot) {
        shadowRoots.add(node.shadowRoot);
        flush();
        children(node.shadowRoot, depth);
        flush();
      } else {
        children(node, depth);
      }
      if (!inline) flush();
    };

    visit(document.documentElement, 0);
    flush();
    return { ranges, capped };
  }

  function report() {
    if (!state || typeof __refact_binding !== "function") return;
    __refact_binding(
      JSON.stringify({
        name: NAME,
        session: state.session,
        frame: state.frame,
        matches: state.ranges.length,
        active: state.active + 1,
        capped: state.capped,
      }),
    );
  }

  function paint() {
    if (!state || !state.highlight) return;
    const visible = state.ranges.slice(0, state.paintLimit);
    if (visible.length) CSS.highlights.set(BASE, new Highlight(...visible));
    else CSS.highlights.delete(BASE);
    if (state.active >= 0 && state.active < visible.length) {
      const active = new Highlight(state.ranges[state.active]);
      active.priority = 1;
      CSS.highlights.set(ACTIVE, active);
    } else {
      CSS.highlights.delete(ACTIVE);
    }
  }

  function schedule() {
    if (!state || state.timer) return;
    state.timer = setTimeout(() => {
      if (state) state.timer = 0;
      rescan();
    }, state.delay);
  }

  function observe() {
    state.observer = new MutationObserver((records) => {
      if (!state || state.timer) return;
      if (
        records.some(
          (record) =>
            record.type !== "attributes" ||
            record.target.getAttribute(record.attributeName) !== record.oldValue,
        )
      ) {
        schedule();
      }
    });
    state.observer.observe(document, OBSERVE);
    for (const root of state.shadowRoots) state.observer.observe(root, OBSERVE);
    state.typing = schedule;
    document.addEventListener("input", state.typing, true);
  }

  function same(left, right) {
    const a = FIELDS.get(left);
    const b = FIELDS.get(right);
    if (a || b) {
      return !!a && !!b && a.element === b.element && a.start === b.start && a.end === b.end;
    }
    return left.startContainer === right.startContainer && left.startOffset === right.startOffset;
  }

  function hold(field) {
    const held = state.held;
    const { element, start, end } = field;
    if (held && held.element === element) {
      held.start = start;
      held.end = end;
    } else {
      release();
      state.held = {
        element,
        start,
        end,
        before: {
          start: element.selectionStart,
          end: element.selectionEnd,
          direction: element.selectionDirection,
        },
      };
    }
    if (typeof element.selectionStart === "number") element.setSelectionRange(start, end, "none");
  }

  function release() {
    const held = state && state.held;
    if (!held) return;
    state.held = null;
    const element = held.element;
    if (
      element.isConnected &&
      typeof element.selectionStart === "number" &&
      element.selectionStart === held.start &&
      element.selectionEnd === held.end
    ) {
      element.setSelectionRange(held.before.start, held.before.end, held.before.direction);
    }
  }

  function rescan() {
    if (!state) return;
    const began = performance.now();
    const current = state;
    const previous = current.active >= 0 ? current.ranges[current.active] : null;
    const roots = new Set();
    const found = collect(current.query, current.matchCase, current.wholeWord, current.limit, roots);
    if (state !== current) return;
    const before = [current.ranges.length, current.active, current.capped];
    current.ranges = found.ranges;
    current.capped = found.capped;
    current.active = previous ? found.ranges.findIndex((range) => same(range, previous)) : -1;
    if (current.active < 0) release();
    for (const root of roots) {
      if (!current.shadowRoots.has(root)) {
        current.shadowRoots.add(root);
        current.observer.observe(root, OBSERVE);
      }
    }
    current.delay = Math.min(
      MAX_REPORT_DELAY_MS,
      Math.max(REPORT_DELAY_MS, (performance.now() - began) * 5),
    );
    paint();
    if (
      before[0] !== current.ranges.length ||
      before[1] !== current.active ||
      before[2] !== current.capped
    ) {
      report();
    }
  }

  function teardown() {
    if (!state) return;
    release();
    if (state.observer) state.observer.disconnect();
    if (state.typing) document.removeEventListener("input", state.typing, true);
    if (state.timer) clearTimeout(state.timer);
    if (state.highlight) {
      CSS.highlights.delete(BASE);
      CSS.highlights.delete(ACTIVE);
    }
    state = null;
  }

  function flatParent(node) {
    return node.parentElement || (node.parentNode && node.parentNode.host) || null;
  }

  function scrollersOf(start, win) {
    const doc = start.ownerDocument;
    const found = [];
    for (let node = start; node; node = flatParent(node)) {
      if (node === doc.documentElement || node === doc.body) continue;
      const style = win.getComputedStyle(node);
      if (
        (SCROLLABLE.test(style.overflowY) && node.scrollHeight > node.clientHeight) ||
        (SCROLLABLE.test(style.overflowX) && node.scrollWidth > node.clientWidth)
      ) {
        found.push(node);
      }
    }
    return found;
  }

  function centerIn(win, start, rectOf) {
    for (const scroller of scrollersOf(start, win)) {
      const rect = rectOf();
      const box = scroller.getBoundingClientRect();
      const top = box.top + scroller.clientTop;
      const left = box.left + scroller.clientLeft;
      const dy = rect.top + rect.height / 2 - (top + scroller.clientHeight / 2);
      const hidden = rect.left < left || rect.right > left + scroller.clientWidth;
      const dx = hidden ? rect.left + rect.width / 2 - (left + scroller.clientWidth / 2) : 0;
      scroller.scrollTo({
        top: scroller.scrollTop + dy,
        left: scroller.scrollLeft + dx,
        behavior: "instant",
      });
    }
    const root = win.document.documentElement;
    const rect = rectOf();
    const dy = rect.top + rect.height / 2 - root.clientHeight / 2;
    const hidden = rect.left < 0 || rect.right > root.clientWidth;
    const dx = hidden ? rect.left + rect.width / 2 - root.clientWidth / 2 : 0;
    win.scrollBy({ top: dy, left: dx, behavior: "instant" });
  }

  function textWidth(style) {
    if (!measurer) measurer = document.createElement("canvas").getContext("2d");
    if (!measurer) return null;
    measurer.font =
      style.font ||
      [style.fontStyle, style.fontWeight, style.fontSize, style.fontFamily].join(" ");
    measurer.letterSpacing = style.letterSpacing === "normal" ? "0px" : style.letterSpacing;
    const upper = style.textTransform === "uppercase";
    const lower = style.textTransform === "lowercase";
    return (text) =>
      measurer.measureText(upper ? text.toUpperCase() : lower ? text.toLowerCase() : text).width;
  }

  function lineStarts(line, room, width) {
    const starts = [0];
    let used = 0;
    for (const token of line.matchAll(/\s+|\S+/g)) {
      const word = token[0];
      const size = width(word);
      if (/\s/.test(word[0])) {
        used += size;
        continue;
      }
      if (used > 0 && used + size > room) {
        starts.push(token.index);
        used = 0;
      }
      if (size > room) {
        let run = 0;
        for (let index = 0; index < word.length; index++) {
          const glyph = width(word[index]);
          if (run > 0 && run + glyph > room) {
            starts.push(token.index + index);
            run = 0;
          }
          run += glyph;
        }
        used = run;
      } else {
        used += size;
      }
    }
    return starts;
  }

  function scrollInside(field) {
    const { element, start, end } = field;
    const value = element.value;
    const style = getComputedStyle(element);
    if (style.direction === "rtl" || value.length > MAX_SCROLL_TEXT) return;
    const width = textWidth(style);
    if (!width) return;
    const room =
      element.clientWidth - (parseFloat(style.paddingLeft) || 0) - (parseFloat(style.paddingRight) || 0);
    const lineFrom = value.lastIndexOf("\n", start - 1) + 1;
    const lineTo = value.indexOf("\n", start);
    const line = lineTo < 0 ? value.slice(lineFrom) : value.slice(lineFrom, lineTo);
    const column = start - lineFrom;
    if (element.localName === "textarea") {
      const wraps = !/^(pre|nowrap)$/.test(style.whiteSpace);
      let height = parseFloat(style.lineHeight);
      if (!(height > 0)) {
        const box = measurer.measureText("M");
        height = box.fontBoundingBoxAscent + box.fontBoundingBoxDescent;
      }
      let row = 0;
      for (const earlier of value.slice(0, lineFrom).split("\n").slice(0, -1)) {
        row += wraps ? lineStarts(earlier, room, width).length : 1;
      }
      if (wraps) row += lineStarts(line, room, width).filter((index) => index <= column).length - 1;
      const top = (parseFloat(style.paddingTop) || 0) + row * height;
      if (top < element.scrollTop || top + height > element.scrollTop + element.clientHeight) {
        element.scrollTop = top + height / 2 - element.clientHeight / 2;
      }
      if (wraps) return;
    }
    const indent = parseFloat(style.textIndent) || 0;
    const left = indent + width(line.slice(0, column));
    const right = indent + width(line.slice(0, Math.min(end - lineFrom, line.length)));
    if (left < element.scrollLeft || right > element.scrollLeft + room) {
      element.scrollLeft = (left + right) / 2 - room / 2;
    }
  }

  function reveal(range) {
    const field = FIELDS.get(range);
    const node = range.startContainer;
    const start = field ? field.element : node.nodeType === 1 ? node : node.parentElement;
    if (!start) return;
    if (field) scrollInside(field);
    let rectOf = () => range.getBoundingClientRect();
    centerIn(window, start, rectOf);
    let win = window;
    for (let depth = 0; depth < MAX_FRAME_DEPTH; depth++) {
      let owner = null;
      try {
        owner = win.frameElement;
      } catch (error) {
        owner = null;
      }
      if (!owner) break;
      const inner = rectOf;
      rectOf = () => {
        const rect = inner();
        const box = owner.getBoundingClientRect();
        const left = box.left + owner.clientLeft + rect.left;
        const top = box.top + owner.clientTop + rect.top;
        return {
          left,
          top,
          right: left + rect.width,
          bottom: top + rect.height,
          width: rect.width,
          height: rect.height,
        };
      };
      win = owner.ownerDocument.defaultView;
      centerIn(win, owner, rectOf);
    }
  }

  function frameOffset() {
    let x = 0;
    let y = 0;
    let win = window;
    for (let depth = 0; depth < MAX_FRAME_DEPTH; depth++) {
      let owner = null;
      try {
        owner = win.frameElement;
      } catch (error) {
        owner = null;
      }
      if (!owner) break;
      const box = owner.getBoundingClientRect();
      x += box.left + owner.clientLeft;
      y += box.top + owner.clientTop;
      win = owner.ownerDocument.defaultView;
    }
    return { x, y };
  }

  const api = {
    start(session, frame, query, matchCase, wholeWord, limit, highlight) {
      teardown();
      const shadowRoots = new Set();
      const found = collect(query, matchCase, wholeWord, limit, shadowRoots);
      state = {
        session,
        frame,
        query,
        matchCase,
        wholeWord,
        limit,
        paintLimit: 0,
        highlight: highlight === true && canHighlight,
        ranges: found.ranges,
        capped: found.capped,
        active: -1,
        observer: null,
        typing: null,
        held: null,
        timer: 0,
        delay: REPORT_DELAY_MS,
        shadowRoots,
      };
      paint();
      observe();
      return {
        matches: state.ranges.length,
        capped: state.capped,
        highlight: state.highlight,
        styled: state.highlight && styled(),
      };
    },

    styled() {
      return styled();
    },

    paintLimit(session, limit) {
      if (!state || state.session !== session) return false;
      state.paintLimit = limit;
      paint();
      return true;
    },

    activate(session, index) {
      if (!state || state.session !== session || index < 0 || index >= state.ranges.length) {
        return { ok: false, matches: state ? state.ranges.length : 0 };
      }
      state.active = index;
      const field = FIELDS.get(state.ranges[index]);
      if (field) hold(field);
      else release();
      paint();
      reveal(state.ranges[index]);
      return { ok: true, matches: state.ranges.length };
    },

    deactivate(session) {
      if (state && state.session === session && state.active >= 0) {
        state.active = -1;
        release();
        paint();
      }
      return true;
    },

    rects(session) {
      if (!state || state.session !== session) return [];
      const offset = frameOffset();
      const out = [];
      for (let index = 0; index < Math.min(state.ranges.length, state.paintLimit) && out.length < MAX_RECTS; index++) {
        for (const box of state.ranges[index].getClientRects()) {
          const visible =
            box.width > 0 &&
            box.height > 0 &&
            box.bottom >= 0 &&
            box.top <= window.innerHeight &&
            box.right >= 0 &&
            box.left <= window.innerWidth;
          if (!visible) continue;
          out.push({
            x: box.x + offset.x,
            y: box.y + offset.y,
            width: box.width,
            height: box.height,
            active: index === state.active,
          });
          if (out.length >= MAX_RECTS) break;
        }
      }
      return out;
    },

    stop() {
      teardown();
      return true;
    },
  };

  globalThis[KEY] = api;
  return api;
})()
