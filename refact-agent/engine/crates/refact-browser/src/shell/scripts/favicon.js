(() => {
    const links = (selector) => Array.from(document.querySelectorAll(selector))
        .slice(0, 8).map((link) => link.href).filter((href) => href.length <= 8192);
    return {
        icons: links('link[href][rel~="icon" i], link[href][rel~="apple-touch-icon" i], link[href][rel~="apple-touch-icon-precomposed" i]'),
        manifest: links('link[href][rel~="manifest" i]')[0] ?? null,
    };
})()
