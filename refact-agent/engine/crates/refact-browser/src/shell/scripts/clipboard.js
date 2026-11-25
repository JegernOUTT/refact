(() => {
  const KEY = "__refact_shell_clipboard";
  if (globalThis[KEY]) return globalThis[KEY];

  const NAME = "shell-clipboard";
  let copyId = null;
  let pasteId = null;

  const queue = [];
  let channel = null;
  function nextTask(task) {
    if (typeof MessageChannel !== "function") {
      setTimeout(task, 0);
      return;
    }
    if (!channel) {
      channel = new MessageChannel();
      channel.port1.onmessage = () => {
        const next = queue.shift();
        if (next) next();
      };
    }
    queue.push(task);
    channel.port2.postMessage(0);
  }

  function post(message) {
    if (typeof __refact_binding === "function") {
      __refact_binding(JSON.stringify(Object.assign({ name: NAME }, message)));
    }
  }

  function activeElement() {
    let node = document.activeElement;
    while (node && node.shadowRoot && node.shadowRoot.activeElement) node = node.shadowRoot.activeElement;
    return node;
  }

  function selected() {
    const active = activeElement();
    if (active && (active.localName === "input" || active.localName === "textarea")) {
      const type = (active.getAttribute("type") || "").toLowerCase();
      if (type === "password") return { text: null, html: null };
      const start = active.selectionStart;
      const end = active.selectionEnd;
      if (typeof start === "number" && typeof end === "number") {
        return end > start
          ? { text: active.value.slice(start, end), html: null }
          : { text: null, html: null };
      }
      const text = window.getSelection().toString();
      return { text: text || null, html: null };
    }
    const selection = window.getSelection();
    if (!selection || selection.isCollapsed || !selection.rangeCount) return { text: null, html: null };
    const text = selection.toString();
    const holder = document.createElement("div");
    for (let index = 0; index < selection.rangeCount; index++) {
      holder.append(selection.getRangeAt(index).cloneContents());
    }
    return { text: text || null, html: holder.innerHTML || null };
  }

  function dataOf(transfer) {
    if (!transfer) return null;
    const text = transfer.getData("text/plain");
    const html = transfer.getData("text/html");
    return { text: text || null, html: html || null };
  }

  function onClipboard(event) {
    if (!copyId || !event.isTrusted) return;
    const id = copyId;
    copyId = null;
    let snapshot = { text: null, html: null };
    try {
      snapshot = selected();
    } catch (error) {
      snapshot = { text: null, html: null };
    }
    let observed = null;
    const late = (later) => {
      if (later !== event) return;
      window.removeEventListener(event.type, late, false);
      observed = dataOf(later.clipboardData);
    };
    window.addEventListener(event.type, late, false);
    nextTask(() => {
      window.removeEventListener(event.type, late, false);
      const prevented = event.defaultPrevented;
      const result = prevented ? observed || { text: null, html: null } : snapshot;
      post({ id, kind: event.type, prevented, text: result.text, html: result.html });
    });
  }

  window.addEventListener("copy", onClipboard, true);
  window.addEventListener("cut", onClipboard, true);
  window.addEventListener(
    "paste",
    (event) => {
      if (!pasteId || !event.isTrusted) return;
      const id = pasteId;
      pasteId = null;
      nextTask(() => post({ id, kind: "paste", prevented: event.defaultPrevented }));
    },
    true,
  );

  const api = {
    armCopy(id) {
      copyId = id;
      return true;
    },
    armPaste(id) {
      pasteId = id;
      return true;
    },
    disarm(id) {
      if (copyId === id) copyId = null;
      if (pasteId === id) pasteId = null;
      return true;
    },
    async write(text, html) {
      if (!navigator.clipboard) return { ok: false, error: "clipboard API unavailable" };
      try {
        if (html) {
          await navigator.clipboard.write([
            new ClipboardItem({
              "text/plain": new Blob([text], { type: "text/plain" }),
              "text/html": new Blob([html], { type: "text/html" }),
            }),
          ]);
        } else {
          await navigator.clipboard.writeText(text);
        }
        return { ok: true };
      } catch (error) {
        return { ok: false, error: String((error && error.name) || error) };
      }
    },
  };

  globalThis[KEY] = api;
  return api;
})()
