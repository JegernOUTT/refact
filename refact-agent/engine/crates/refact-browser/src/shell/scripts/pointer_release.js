(() => {
  if (globalThis.__refactPointerRelease) return;
  const capture = true;
  let listener;
  let timeout;
  const disarm = () => {
    if (listener) removeEventListener("click", listener, capture);
    clearTimeout(timeout);
    listener = undefined;
  };
  globalThis.__refactPointerRelease = {
    arm() {
      disarm();
      listener = event => {
        if (!event.isTrusted || event.clientX !== -1 || event.clientY !== -1) return;
        event.stopImmediatePropagation();
        event.preventDefault();
        disarm();
      };
      addEventListener("click", listener, capture);
      timeout = setTimeout(disarm, 1000);
    },
    disarm,
  };
})()
