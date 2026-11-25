(() => {
  const slot = "__refact_shell_key_prevented";
  if (globalThis[slot]) return globalThis[slot];
  let armed;
  const nextTask = setTimeout.bind(window);
  addEventListener("keydown", (event) => {
    if (!armed || !event.isTrusted || event.code !== armed.code) return;
    const { id } = armed;
    armed = undefined;
    nextTask(() => __refact_binding(JSON.stringify({
      name: "shell-key-prevented", id, prevented: event.defaultPrevented,
    })), 0);
  }, true);
  const api = {
    arm(id, code) {
      armed = { id, code };
      nextTask(() => {
        if (armed?.id === id) armed = undefined;
      }, 300);
      return true;
    },
  };
  globalThis[slot] = api;
  return api;
})()
