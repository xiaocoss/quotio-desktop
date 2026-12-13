((artDataUrl, theme, version) => {
  // No full skin stylesheet, root classes, content edits or polling. CSS follows
  // the app's main surface automatically when the renderer replaces it.
  const key = "__CODEX_DREAM_SKIN_STATE__";
  const styleId = "codex-dream-skin-style";
  const comma = artDataUrl.indexOf(",");
  const mime = artDataUrl.slice(5, comma).split(";", 1)[0];
  const binary = atob(artDataUrl.slice(comma + 1));
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
  const focus = (value) => Number.isFinite(value) ? Math.min(1, Math.max(0, value)) * 100 : 50;
  window[key]?.cleanup?.();
  window.__CODEX_DREAM_SKIN_DISABLED__ = false;
  const artUrl = URL.createObjectURL(new Blob([bytes], { type: mime }));
  const style = document.createElement("style");
  style.id = styleId;
  style.dataset.dreamMode = "enhanced";
  const glow = typeof theme.glow === "string" && /^#[0-9a-f]{6}$/i.test(theme.glow)
    ? theme.glow + "30" : "color-mix(in srgb, currentColor 4%, transparent)";
  // Fade the image itself, never the window, its foreground, or its controls.
  // Preserve the native surface color underneath, including custom palettes.
  style.textContent = `
    main[data-app-shell-main-surface],
    html:not(:has(main[data-app-shell-main-surface])) main.main-surface {
      background-image:
        radial-gradient(ellipse at 90% 6%, ${glow}, transparent 40%),
        -webkit-cross-fade(linear-gradient(transparent, transparent), url("${artUrl}"), 19%) !important;
      background-position: center, ${focus(theme.art?.focusX)}% ${focus(theme.art?.focusY)}% !important;
      background-size: 100% 100%, cover !important;
      background-repeat: no-repeat !important;
    }`;
  const cleanup = () => {
    style.remove();
    URL.revokeObjectURL(artUrl);
    if (window[key]?.cleanup === cleanup) delete window[key];
    return true;
  };
  window[key] = { mode: "enhanced", version, theme, artUrl, cleanup };
  (document.head || document.documentElement).appendChild(style);
  return { installed: true, mode: "enhanced", version, theme: theme.id };
})(__DREAM_ART_JSON__, __DREAM_THEME_JSON__, __DREAM_VERSION_JSON__)
