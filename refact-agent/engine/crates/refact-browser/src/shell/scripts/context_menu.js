(() => {
  const KEY = "__refact_shell_context_menu";
  if (globalThis[KEY]) return globalThis[KEY];

  const NAME = "shell-context-menu";
  const MAX_URL = 8192;
  const MAX_TEXT = 1024;
  const MAX_SELECTION = 10000;
  const TEXT_INPUTS = new Set(["", "text", "search", "url", "tel", "email", "password", "number"]);
  let armed = null;
  let lastImage = null;
  let keyboard = false;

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

  function clip(value, limit) {
    let text = String(value == null ? "" : value);
    if (text.length > limit) {
      text = text.slice(0, limit);
      const last = text.charCodeAt(text.length - 1);
      if (last >= 0xd800 && last <= 0xdbff) text = text.slice(0, -1);
    }
    return text;
  }

  function parentOf(node) {
    return node.parentElement || (node.parentNode && node.parentNode.host) || null;
  }

  function addressOf(node) {
    const value = node.href;
    if (typeof value === "string") return value;
    if (value && typeof value.baseVal === "string") {
      try {
        return new URL(value.baseVal, node.baseURI).href;
      } catch (error) {
        return "";
      }
    }
    return "";
  }

  function editableKind(node) {
    const name = node.localName;
    if (name === "input") {
      const type = (node.getAttribute("type") || "").toLowerCase();
      if (!TEXT_INPUTS.has(type) || node.disabled || node.readOnly) return null;
      return { kind: "input", is_password: type === "password" };
    }
    if (name === "textarea") {
      return node.disabled || node.readOnly ? null : { kind: "textarea", is_password: false };
    }
    if (node.isContentEditable) return { kind: "contenteditable", is_password: false };
    return null;
  }

  function activeElement() {
    let node = document.activeElement;
    while (node && node.shadowRoot && node.shadowRoot.activeElement) node = node.shadowRoot.activeElement;
    return node;
  }

  function selectionAt(event, target) {
    const active = activeElement();
    if (active && (active.localName === "input" || active.localName === "textarea")) {
      const type = (active.getAttribute("type") || "").toLowerCase();
      if (type === "password") return null;
      const start = active.selectionStart;
      const end = active.selectionEnd;
      if (typeof start === "number" && typeof end === "number" && end > start && (keyboard || target === active)) {
        return clip(active.value.slice(start, end), MAX_SELECTION);
      }
      return null;
    }
    const selection = window.getSelection();
    if (!selection || selection.isCollapsed || !selection.rangeCount) return null;
    const text = selection.toString();
    if (!text) return null;
    if (!keyboard) {
      let inside = false;
      for (let index = 0; index < selection.rangeCount && !inside; index++) {
        for (const box of selection.getRangeAt(index).getClientRects()) {
          if (
            event.clientX >= box.left - 1 &&
            event.clientX <= box.right + 1 &&
            event.clientY >= box.top - 1 &&
            event.clientY <= box.bottom + 1
          ) {
            inside = true;
            break;
          }
        }
      }
      if (!inside) return null;
    }
    return clip(text, MAX_SELECTION);
  }

  function describe(event) {
    const hit = { frame_url: clip(location.href, MAX_URL) };
    const path = typeof event.composedPath === "function" ? event.composedPath() : [event.target];
    const target = path.find((node) => node && node.nodeType === 1) || null;
    if (!target) return hit;
    let link = null;
    let image = null;
    let media = null;
    for (let node = target; node; node = parentOf(node)) {
      if (node.nodeType !== 1) continue;
      const name = node.localName;
      if (!link && (name === "a" || name === "area") && node.hasAttribute("href")) link = node;
      if (!image && name === "img") image = node;
      if (!media && (name === "video" || name === "audio")) media = node;
    }
    const editable = editableKind(target);
    if (link) {
      const text = (link.innerText || link.textContent || "").replace(/\s+/g, " ").trim();
      hit.link = { url: clip(addressOf(link), MAX_URL), text: clip(text, MAX_TEXT) };
    }
    if (image) {
      const src = typeof image.currentSrc === "string" ? image.currentSrc || image.src : "";
      hit.image = {
        src: clip(src, MAX_URL),
        alt: clip(image.alt, MAX_TEXT),
      };
      if (typeof src === "string" && src.length <= MAX_URL) hit.copy_image = src;
    }
    if (media) {
      hit.media = { kind: media.localName, src: clip(media.currentSrc || media.src, MAX_URL) };
    }
    const selection = selectionAt(event, target);
    if (selection) hit.selection = { text: selection };
    if (editable) hit.editable = editable;
    return hit;
  }

  function post(message) {
    if (typeof __refact_binding === "function") {
      __refact_binding(JSON.stringify(Object.assign({ name: NAME }, message)));
    }
  }

  window.addEventListener(
    "contextmenu",
    (event) => {
      if (!armed || !event.isTrusted) return;
      const { id, frame } = armed;
      armed = null;
      let hit = null;
      try {
        hit = describe(event);
      } catch (error) {
        hit = { frame_url: clip(location.href, MAX_URL) };
      }
      const copyImage = hit.copy_image;
      delete hit.copy_image;
      if (copyImage) lastImage = id;
      nextTask(() => post({ id, prevented: event.defaultPrevented, hit, image_frame: copyImage && frame, copy_image: copyImage }));
    },
    true,
  );

  const api = {
    arm(id, fromKeyboard, frame) {
      armed = { id, frame };
      lastImage = null;
      keyboard = fromKeyboard === true;
      return true;
    },
    disarm(id) {
      if (armed?.id === id) armed = null;
      return true;
    },
    matchesImage(id) {
      return lastImage === id;
    },
  };

  globalThis[KEY] = api;
  return api;
})()
