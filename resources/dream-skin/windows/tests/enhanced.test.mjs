import assert from "node:assert/strict";
import { resolveObjectURL } from "node:buffer";
import { readFile } from "node:fs/promises";
import vm from "node:vm";

// No real app, debug port or browser required. Only expose the DOM operations
// the wallpaper needs: changes to the native root, editor, or timers must fail.
const renderer = await readFile(new URL("../assets/renderer-enhanced.js", import.meta.url), "utf8");
const styles = new Set();
const head = { appendChild: (node) => styles.add(node) };
const document = {
  head,
  createElement(tag) {
    assert.equal(tag, "style");
    return { dataset: {}, remove() { styles.delete(this); } };
  },
};
let restored = false;
const window = {
  __CODEX_DREAM_SKIN_STATE__: { cleanup() { restored = true; } },
};
const ctx = vm.createContext({
  window, document, URL, atob, Blob,
  __DREAM_ART_JSON__: "data:image/png;base64,AAAA",
  __DREAM_THEME_JSON__: { id: "pink-custom", art: { focusX: 2, focusY: -1 } },
  __DREAM_VERSION_JSON__: "test",
});
const install = () => vm.runInContext(renderer, ctx);
assert.equal(install().mode, "enhanced");
assert.ok(restored);
const first = window.__CODEX_DREAM_SKIN_STATE__;
assert.ok(resolveObjectURL(first.artUrl));
install();
assert.equal(resolveObjectURL(first.artUrl), undefined);
assert.equal(styles.size, 1);
const [style] = styles;
assert.match(style.textContent, /100% 0%/);
assert.doesNotMatch(style.textContent, /font-family|color-scheme|--color-|\.ProseMirror/);
const current = window.__CODEX_DREAM_SKIN_STATE__;
assert.ok(style.textContent.includes(current.artUrl));
assert.ok(current.cleanup());
assert.equal(resolveObjectURL(current.artUrl), undefined);
assert.equal(styles.size, 0);
assert.equal(window.__CODEX_DREAM_SKIN_STATE__, undefined);
