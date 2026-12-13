import fs from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const root = path.resolve(here, "..");
const SKIN_VERSION = "1.2.1";
const PINK_CARD_FRAME_BOTTOM = 16;
const LOOPBACK_HOSTS = new Set(["127.0.0.1", "localhost", "[::1]", "::1"]);
const BROWSER_ID_PATTERN = /^[A-Za-z0-9._-]{1,200}$/;

class CdpIdentityMismatchError extends Error {}

function parseArgs(argv) {
  const options = {
    port: 9335,
    mode: "watch",
    timeoutMs: 30000,
    screenshot: null,
    reload: false,
    browserId: null,
    themeDir: null,
    skinMode: "full",
  };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--port") options.port = Number(argv[++i]);
    else if (arg === "--once") options.mode = "once";
    else if (arg === "--watch") options.mode = "watch";
    else if (arg === "--verify") options.mode = "verify";
    else if (arg === "--remove") options.mode = "remove";
    else if (arg === "--timeout-ms") options.timeoutMs = Number(argv[++i]);
    else if (arg === "--browser-id") options.browserId = argv[++i];
    else if (arg === "--theme-dir") options.themeDir = path.resolve(argv[++i]);
    else if (arg === "--skin-mode") options.skinMode = argv[++i];
    else if (arg === "--screenshot") options.screenshot = path.resolve(argv[++i]);
    else if (arg === "--reload") options.reload = true;
    else if (arg === "--self-test") options.mode = "self-test";
    else if (arg === "--check-payload") options.mode = "check-payload";
    else throw new Error(`Unknown argument: ${arg}`);
  }
  if (!["full", "enhanced"].includes(options.skinMode)) {
    throw new Error(`Invalid skin mode: ${options.skinMode}`);
  }
  if (!Number.isInteger(options.port) || options.port < 1024 || options.port > 65535) {
    throw new Error(`Invalid port: ${options.port}`);
  }
  if (!Number.isInteger(options.timeoutMs) || options.timeoutMs < 250 || options.timeoutMs > 120000) {
    throw new Error(`Invalid timeout: ${options.timeoutMs}`);
  }
  if (options.browserId !== null && !BROWSER_ID_PATTERN.test(options.browserId)) {
    throw new Error(`Invalid browser ID: ${options.browserId}`);
  }
  if (["watch", "once", "verify", "remove"].includes(options.mode) && !options.browserId) {
    throw new Error(`--browser-id is required in ${options.mode} mode`);
  }
  return options;
}

function validatedDebuggerUrl(target, port) {
  const url = new URL(target.webSocketDebuggerUrl);
  const pathIsValid = /^\/devtools\/(?:page|browser)\/[A-Za-z0-9._-]{1,200}$/.test(url.pathname);
  if (url.protocol !== "ws:" || !LOOPBACK_HOSTS.has(url.hostname) || Number(url.port) !== port ||
      url.username || url.password || url.search || url.hash || !pathIsValid) {
    throw new Error("Rejected a CDP WebSocket URL outside the allowed loopback endpoint shape");
  }
  return url.href;
}

function browserIdFromVersion(version, port) {
  const url = validatedDebuggerUrl(version, port);
  const parsed = new URL(url);
  const match = parsed.pathname.match(/^\/devtools\/browser\/([A-Za-z0-9._-]{1,200})$/);
  if (!match || parsed.search || parsed.hash || !BROWSER_ID_PATTERN.test(match[1])) {
    throw new Error("Rejected an invalid CDP browser identity URL");
  }
  return match[1];
}

function isValidCdpPageTarget(item, port) {
  if (item?.type !== "page" || !item.url?.startsWith("app://") || typeof item.id !== "string" ||
      !BROWSER_ID_PATTERN.test(item.id) || !item.webSocketDebuggerUrl) return false;
  try {
    const debuggerUrl = new URL(validatedDebuggerUrl(item, port));
    return debuggerUrl.pathname === `/devtools/page/${item.id}`;
  } catch {
    return false;
  }
}

class CdpSession {
  constructor(target, port) {
    this.target = target;
    this.ws = new WebSocket(validatedDebuggerUrl(target, port));
    this.nextId = 1;
    this.pending = new Map();
    this.listeners = new Map();
    this.closed = false;
  }

  async open() {
    await new Promise((resolve, reject) => {
      const timeout = setTimeout(() => {
        try { this.ws.close(); } catch {}
        reject(new Error("CDP WebSocket open timed out"));
      }, 5000);
      this.ws.addEventListener("open", () => { clearTimeout(timeout); resolve(); }, { once: true });
      this.ws.addEventListener("error", () => { clearTimeout(timeout); reject(new Error("CDP WebSocket open failed")); }, { once: true });
    });
    this.ws.addEventListener("message", (event) => this.onMessage(event));
    this.ws.addEventListener("error", () => this.close());
    this.ws.addEventListener("close", () => {
      this.closed = true;
      for (const waiter of this.pending.values()) {
        clearTimeout(waiter.timeout);
        waiter.reject(new Error("CDP socket closed"));
      }
      this.pending.clear();
    });
    await this.send("Runtime.enable");
    await this.send("Page.enable");
    return this;
  }

  onMessage(event) {
    let message;
    try {
      message = JSON.parse(String(event.data));
    } catch {
      this.close();
      return;
    }
    if (message.id) {
      const waiter = this.pending.get(message.id);
      if (!waiter) return;
      clearTimeout(waiter.timeout);
      this.pending.delete(message.id);
      if (message.error) waiter.reject(new Error(`${message.error.message} (${message.error.code})`));
      else waiter.resolve(message.result);
      return;
    }
    for (const listener of this.listeners.get(message.method) ?? []) listener(message.params ?? {});
  }

  on(method, listener) {
    const listeners = this.listeners.get(method) ?? [];
    listeners.push(listener);
    this.listeners.set(method, listeners);
  }

  send(method, params = {}) {
    if (this.closed) return Promise.reject(new Error("CDP session is closed"));
    return new Promise((resolve, reject) => {
      const id = this.nextId++;
      const timeout = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`CDP command timed out: ${method}`));
      }, 10000);
      this.pending.set(id, { resolve, reject, timeout });
      try {
        this.ws.send(JSON.stringify({ id, method, params }));
      } catch (error) {
        clearTimeout(timeout);
        this.pending.delete(id);
        reject(error);
      }
    });
  }

  async evaluate(expression) {
    const result = await this.send("Runtime.evaluate", {
      expression,
      awaitPromise: true,
      returnByValue: true,
      userGesture: false,
    });
    if (result.exceptionDetails) {
      const detail = result.exceptionDetails.exception?.description ?? result.exceptionDetails.text;
      throw new Error(`Renderer evaluation failed: ${detail}`);
    }
    return result.result?.value;
  }

  close() {
    for (const waiter of this.pending.values()) {
      clearTimeout(waiter.timeout);
      waiter.reject(new Error("CDP session closed"));
    }
    this.pending.clear();
    if (!this.closed) {
      try { this.ws.close(); } catch {}
    }
    this.closed = true;
  }
}

class BrowserIdentityAnchor {
  constructor(url) {
    this.ws = new WebSocket(url);
    this.closed = false;
    this.ws.addEventListener("close", () => { this.closed = true; });
    this.ws.addEventListener("error", () => {
      this.closed = true;
      try { this.ws.close(); } catch {}
    });
  }

  async open() {
    await new Promise((resolve, reject) => {
      const timeout = setTimeout(() => {
        this.close();
        reject(new Error("CDP browser identity WebSocket open timed out"));
      }, 5000);
      this.ws.addEventListener("open", () => { clearTimeout(timeout); resolve(); }, { once: true });
      this.ws.addEventListener("error", () => {
        clearTimeout(timeout);
        reject(new Error("CDP browser identity WebSocket open failed"));
      }, { once: true });
      this.ws.addEventListener("close", () => {
        clearTimeout(timeout);
        reject(new Error("CDP browser identity WebSocket closed during startup"));
      }, { once: true });
    });
    if (this.closed) throw new Error("CDP browser identity WebSocket is already closed");
    return this;
  }

  close() {
    if (!this.closed) {
      try { this.ws.close(); } catch {}
    }
    this.closed = true;
  }
}

async function fetchCdpJson(port, resource) {
  const controller = new AbortController();
  const timeout = setTimeout(() => controller.abort(), 2000);
  try {
    const response = await fetch(`http://127.0.0.1:${port}${resource}`, {
      redirect: "error",
      signal: controller.signal,
    });
    if (!response.ok) throw new Error(`HTTP ${response.status}`);
    return await response.json();
  } finally {
    clearTimeout(timeout);
  }
}

async function listAppTargets(port, expectedBrowserId = null) {
  const targets = await fetchCdpJson(port, "/json/list");
  if (!Array.isArray(targets)) throw new Error("CDP target list is not an array");
  if (expectedBrowserId) {
    const version = await fetchCdpJson(port, "/json/version");
    const actualBrowserId = browserIdFromVersion(version, port);
    if (actualBrowserId !== expectedBrowserId) {
      throw new CdpIdentityMismatchError(
        `CDP browser identity changed from ${expectedBrowserId} to ${actualBrowserId}`,
      );
    }
  }
  return targets.filter((item) => isValidCdpPageTarget(item, port));
}

async function connectBrowserIdentityAnchor(port, expectedBrowserId) {
  const version = await fetchCdpJson(port, "/json/version");
  const actualBrowserId = browserIdFromVersion(version, port);
  if (actualBrowserId !== expectedBrowserId) {
    throw new CdpIdentityMismatchError(
      `CDP browser identity changed from ${expectedBrowserId} to ${actualBrowserId}`,
    );
  }
  return new BrowserIdentityAnchor(validatedDebuggerUrl(version, port)).open();
}

async function loadTheme(themeDir, skinMode) {
  const fallback = {
    schemaVersion: 1,
    id: "dream",
    name: "梦境粉紫",
    brandTitle: "Quotio Dream Skin",
    brandSubtitle: "DREAM THEME",
    signature: "Dream ♡",
  };
  if (!themeDir) {
    return {
      theme: fallback,
      themeCss: "",
      artPath: path.join(root, "assets", "dream-reference.png"),
    };
  }

  const configPath = path.join(themeDir, "theme.json");
  const raw = JSON.parse(await fs.readFile(configPath, "utf8"));
  if (raw?.schemaVersion !== 1 || typeof raw.id !== "string" || typeof raw.name !== "string") {
    throw new Error(`Unsupported Dream Skin theme config: ${configPath}`);
  }
  if (!/^[a-z0-9][a-z0-9_-]{0,31}$/i.test(raw.id)) {
    throw new Error(`Invalid Dream Skin theme id: ${raw.id}`);
  }
  const themeCss = skinMode === "enhanced" ? "" : await fs.readFile(path.join(themeDir, "theme.css"), "utf8");
  let artPath = path.join(root, "assets", "dream-reference.png");
  if (raw.image) {
    if (path.basename(raw.image) !== raw.image) throw new Error("Theme image must stay inside its theme directory");
    artPath = path.join(themeDir, raw.image);
  }
  return {
    theme: {
      ...fallback,
      ...raw,
      name: raw.name.slice(0, 80),
      brandTitle: String(raw.brandTitle || fallback.brandTitle).slice(0, 80),
      brandSubtitle: String(raw.brandSubtitle || fallback.brandSubtitle).slice(0, 80),
      signature: String(raw.signature || raw.name).slice(0, 80),
    },
    themeCss,
    artPath,
  };
}

async function loadPayload(themeDir, skinMode) {
  const loaded = await loadTheme(themeDir, skinMode);
  const enhanced = skinMode === "enhanced";
  const [baseCss, template, art] = await Promise.all([
    enhanced ? "" : fs.readFile(path.join(root, "assets", "dream-skin.css"), "utf8"),
    fs.readFile(path.join(root, "assets", enhanced ? "renderer-enhanced.js" : "renderer-inject.js"), "utf8"),
    fs.readFile(loaded.artPath),
  ]);
  if (art.length < 1 || art.length > 16 * 1024 * 1024) {
    throw new Error("Theme image must be non-empty and no larger than 16 MB");
  }
  const extension = path.extname(loaded.artPath).toLowerCase();
  if (![".png", ".jpg", ".jpeg", ".webp"].includes(extension)) {
    throw new Error(`Unsupported Dream Skin image format: ${extension || "missing"}`);
  }
  const mime = extension === ".jpg" || extension === ".jpeg" ? "image/jpeg"
    : extension === ".webp" ? "image/webp" : "image/png";
  const artDataUrl = `data:${mime};base64,${art.toString("base64")}`;
  const css = `${baseCss}\n${loaded.themeCss}`;
  const values = {
    CSS: css,
    ART: artDataUrl,
    THEME: enhanced ? {
      id: loaded.theme.id,
      art: loaded.theme.art,
      // Palette-only presets share the bundled art; distinguish their decorative glow.
      glow: loaded.theme.image ? undefined : loaded.theme.colors?.accent,
    } : loaded.theme,
    VERSION: SKIN_VERSION,
  };
  return template.replace(/__DREAM_(CSS|ART|THEME|VERSION)_JSON__/g, (_, key) => JSON.stringify(values[key]));
}

/// Codex 26.730.8199.0(2026-08-05 商店版更新)把外壳的语义类名换成了带 hash 的
/// CSS module 类(`main.main-surface` → `main._MainContentSurface_<hash>`),hash 每次
/// 构建都会变,不能直接匹配。好在同一版给出了稳定的语义 `data-*` 属性,这里优先认它们,
/// 旧类名保留作回退,新旧两代 Codex 都能连上。
/// 侧栏 `aside.app-shell-left-panel` 两代未变。
/// 按优先级逐个查(不能写成一次 querySelector 的选择器列表 —— 列表没有优先级,返回的是
/// 文档顺序最靠前的匹配;新版 Codex 的第一个 <main> 是被 `.invisible` 藏起来的窗口浮层)。
const SHELL_MAIN_SELECTORS = ['main[data-app-shell-main-surface]', 'main.main-surface'];
const SHELL_MAIN_PICK_JS =
  `(${JSON.stringify(SHELL_MAIN_SELECTORS)}.reduce((found, s) => found || document.querySelector(s), null))`;
const SHELL_SIDEBAR_SELECTOR = 'aside.app-shell-left-panel';
const COMPOSER_MARKER_SELECTOR = '[data-codex-composer], .composer-surface-chrome';
/// 输入框的**视觉外框**(旧版是 .composer-surface-chrome)。新版 Codex 用
/// `_ComposerLayoutRoot_<hash>` 承载,同时带一组稳定的 data-composer-* 属性;
/// data-composer-surface-variant 只出现在 Root 上,足以唯一定位,且与 Body 同尺寸。
const COMPOSER_CHROME_SELECTOR = '[data-composer-surface-variant], .composer-surface-chrome';
/// 设计稿里 composerFooter 指的是输入框的**内容主体**(约 109 单位高),新版 Codex 对应
/// `_ComposerLayoutBody_<hash>`(= Root 的直接子节点,带 data-composer-layout)。
/// 不能用 [data-composer-footer-responsive] —— 那是更靠内的 `_ComposerLayoutFooter_`,
/// 实测只有 76px(期望 ~101),差出的 25px 正好也让 toolbar 间距量错。
const COMPOSER_BODY_SELECTOR = '[data-composer-surface-variant] > [data-composer-layout]';

async function probeSession(session) {
  return session.evaluate(`(() => {
    const markers = {
      shell: Boolean(${SHELL_MAIN_PICK_JS}),
      sidebar: Boolean(document.querySelector(${JSON.stringify(SHELL_SIDEBAR_SELECTOR)})),
      composer: Boolean(document.querySelector(${JSON.stringify(COMPOSER_MARKER_SELECTOR)})),
      main: Boolean(document.querySelector('[role="main"]')),
    };
    return {
      markers,
      codex: location.protocol === 'app:' && markers.shell && markers.sidebar && (markers.composer || markers.main),
    };
  })()`);
}

async function connectTarget(target, port) {
  return new CdpSession(target, port).open();
}

async function connectCodexTargets(port, timeoutMs) {
  const deadline = Date.now() + timeoutMs;
  let lastError;
  while (Date.now() < deadline) {
    try {
      const targets = await listAppTargets(port, options.browserId);
      const connected = [];
      for (const target of targets) {
        let session;
        try {
          session = await connectTarget(target, port);
          const probe = await probeSession(session);
          if (probe?.codex) connected.push({ target, session, probe });
          else session.close();
        } catch (error) {
          session?.close();
          lastError = error;
        }
      }
      if (connected.length) return connected;
      lastError = new Error("No page matched the expected Codex shell markers");
    } catch (error) {
      if (error instanceof CdpIdentityMismatchError) throw error;
      lastError = error;
    }
    await new Promise((resolve) => setTimeout(resolve, 350));
  }
  throw new Error(`No verified Codex renderer on 127.0.0.1:${port}: ${lastError?.message ?? "timed out"}`);
}

async function applyToSession(session, payload) {
  return session.evaluate(payload);
}

async function removeFromSession(session) {
  return session.evaluate(`(() => {
    window.__CODEX_DREAM_SKIN_DISABLED__ = true;
    const state = window.__CODEX_DREAM_SKIN_STATE__;
    if (state?.cleanup) return state.cleanup();
    document.documentElement?.classList.remove('codex-dream-skin');
    document.documentElement?.style.removeProperty('--dream-art');
    document.querySelectorAll('.dream-home').forEach((node) => node.classList.remove('dream-home'));
    document.querySelectorAll('.dream-home-shell').forEach((node) => node.classList.remove('dream-home-shell'));
    document.getElementById('codex-dream-skin-style')?.remove();
    document.getElementById('codex-dream-skin-chrome')?.remove();
    delete window.__CODEX_DREAM_SKIN_STATE__;
    return true;
  })()`);
}

async function verifyRemovedSession(session) {
  return session.evaluate(`(() =>
    !document.documentElement.classList.contains('codex-dream-skin') &&
    !document.documentElement.style.getPropertyValue('--dream-art') &&
    !document.querySelector('.dream-home') &&
    !document.querySelector('.dream-home-shell') &&
    !document.getElementById('codex-dream-skin-style') &&
    !document.getElementById('codex-dream-skin-chrome') &&
    !window.__CODEX_DREAM_SKIN_STATE__
  )()`);
}

async function verifySession(session, skinMode) {
  if (skinMode === "enhanced") {
    return session.evaluate(`(() => {
      const state = window.__CODEX_DREAM_SKIN_STATE__;
      const surface = ${SHELL_MAIN_PICK_JS};
      const style = document.getElementById('codex-dream-skin-style');
      const wallpaper = !!surface && !!state?.artUrl &&
        getComputedStyle(surface).backgroundImage.includes(state.artUrl);
      const pass = state?.mode === 'enhanced' && state.version === ${JSON.stringify(SKIN_VERSION)}
        && style?.dataset.dreamMode === 'enhanced' && wallpaper
        && !document.documentElement.classList.contains('codex-dream-skin')
        && !document.getElementById('codex-dream-skin-chrome');
      return { pass, mode: state?.mode, theme: state?.theme?.id, wallpaper };
    })()`);
  }
  return session.evaluate(`(() => {
    const box = (node) => {
      if (!node) return null;
      const r = node.getBoundingClientRect();
      return { x: Math.round(r.x), y: Math.round(r.y), width: Math.round(r.width), height: Math.round(r.height) };
    };
    const home = document.querySelector('.dream-home');
    const suggestions = home?.querySelector('.dream-home-suggestions') ?? null;
    const cardNodes = suggestions ? [...suggestions.querySelectorAll('button')] : [];
    const cards = cardNodes.map(box);
    // Verify the nodes actually used by the renderer, not hidden native placeholders.
    const hero = box(home?.querySelector('.dream-hero'));
    const composerNode = home?.querySelector('.dream-home-composer')
      ?? document.querySelector(${JSON.stringify(COMPOSER_CHROME_SELECTOR)});
    const composer = box(composerNode);
    const composerEditor = composerNode?.querySelector('.ProseMirror[contenteditable="true"]') ?? null;
    const composerFooter = composerEditor?.closest('.dream-home-composer > .contents > div')
      ?? composerEditor?.closest(${JSON.stringify(COMPOSER_BODY_SELECTOR)}) ?? null;
    const composerFooterBox = box(composerFooter);
    const composerButtons = composerNode ? [...composerNode.querySelectorAll('button')] : [];
    const composerToolbarBottom = composerButtons.length
      ? Math.max(...composerButtons.map((button) => button.getBoundingClientRect().bottom))
      : null;
    const composerRawBox = composerNode?.getBoundingClientRect() ?? null;
    const composerToolbarBottomGap = composerRawBox && Number.isFinite(composerToolbarBottom)
      ? composerRawBox.bottom - composerToolbarBottom
      : null;
    const sidebarNode = document.querySelector('aside.app-shell-left-panel');
    const sidebar = box(sidebarNode);
    const sidebarInner = box(sidebarNode?.firstElementChild);
    const mainNode = ${SHELL_MAIN_PICK_JS};
    const main = box(mainNode);
    const headerNode = mainNode?.querySelector(
      ':scope > header[data-app-shell-application-menu-bar], :scope > header.app-header-tint',
    ) ?? null;
    const header = box(headerNode);
    const headerContentNode = headerNode
      ? [...headerNode.children].sort((a, b) => b.getBoundingClientRect().width - a.getBoundingClientRect().width)[0] ?? null
      : null;
    const headerContent = box(headerContentNode);
    const chromeNode = document.getElementById('codex-dream-skin-chrome');
    const chrome = box(chromeNode);
    const brandNode = chromeNode?.querySelector('.dream-brand') ?? null;
    const brand = box(brandNode);
    const polaroidNode = chromeNode?.querySelector('.dream-polaroid') ?? null;
    const polaroid = box(polaroidNode);
    const polaroidStyle = polaroidNode ? getComputedStyle(polaroidNode) : null;
    const polaroidBeforeStyle = polaroidNode ? getComputedStyle(polaroidNode, '::before') : null;
    const polaroidAfterStyle = polaroidNode ? getComputedStyle(polaroidNode, '::after') : null;
    const polaroidTapeNode = polaroidNode?.querySelector('.dream-polaroid-tape') ?? null;
    const polaroidVisible = Boolean(polaroid && polaroid.width > 0 && polaroid.height > 0 &&
      polaroidStyle?.display !== 'none');
    const polaroidContent = polaroidStyle ? {
      width: Number.parseFloat(polaroidStyle.width),
      height: Number.parseFloat(polaroidStyle.height),
    } : null;

    const theme = window.__CODEX_DREAM_SKIN_STATE__?.theme?.id ?? null;
    const layoutScale = Number(document.documentElement.dataset.dreamPinkScale || 1);
    const near = (actual, expected, tolerance = 4) =>
      Number.isFinite(actual) && Number.isFinite(expected) && Math.abs(actual - expected) <= tolerance;
    const polaroidVisualDetails = theme === 'pink-custom' && home
      ? Boolean(polaroidStyle && polaroidBeforeStyle && polaroidAfterStyle && polaroidTapeNode) &&
        near(Number.parseFloat(polaroidStyle.borderBottomWidth), 67 * layoutScale, 3) &&
        polaroidStyle.backgroundSize === 'auto 164%' &&
        polaroidStyle.backgroundPosition === '75% 0%' &&
        polaroidBeforeStyle.backgroundImage !== 'none' &&
        polaroidAfterStyle.content.includes('一直陪伴') &&
        polaroidAfterStyle.content.includes('应援')
      : true;
    const glyphAlignment = cardNodes.map((cardNode) => {
      const inner = cardNode.querySelector(':scope > span:first-child > span:first-child');
      if (!inner) return { centered: false };
      const innerBox = inner.getBoundingClientRect();
      const style = getComputedStyle(inner, '::before');
      const width = Number.parseFloat(style.width);
      const height = Number.parseFloat(style.height);
      const left = Number.parseFloat(style.left);
      const top = Number.parseFloat(style.top);
      const values = (style.transform.match(/^matrix(?:3d)?\\(([^)]+)\\)$/)?.[1] || '')
        .split(',').map(Number);
      const translateX = values.length === 6 ? values[4] : values.length === 16 ? values[12] : 0;
      const translateY = values.length === 6 ? values[5] : values.length === 16 ? values[13] : 0;
      const glyphCenterX = left + translateX + (width / 2);
      const glyphCenterY = top + translateY + (height / 2);
      return {
        centered: style.position === 'absolute' && style.display !== 'none' &&
          near(glyphCenterX, innerBox.width / 2, 2) && near(glyphCenterY, innerBox.height / 2, 2),
        glyphCenterX,
        glyphCenterY,
        innerCenterX: innerBox.width / 2,
        innerCenterY: innerBox.height / 2,
      };
    });
    const glyphsCentered = theme !== 'pink-custom' || !home ||
      (glyphAlignment.length === cards.length && glyphAlignment.every((item) => item.centered));
    const sidebarAligned = Boolean(sidebar && main) &&
      Math.abs(main.x - (sidebar.x + sidebar.width)) <= 2;
    const sidebarInnerAligned = Boolean(sidebar && sidebarInner) &&
      Math.abs(sidebarInner.x - sidebar.x) <= 2 &&
      Math.abs(sidebarInner.width - sidebar.width) <= 2;
    const headerAligned = Boolean(header && main) &&
      Math.abs(header.x - main.x) <= 2 && Math.abs(header.width - main.width) <= 2;
    const headerContentAligned = !headerContent || !main || headerContent.width < 100 ||
      Math.abs(headerContent.x - (main.x + 8)) <= 40;
    const chromeAligned = Boolean(chrome && main) &&
      Math.abs(chrome.x - main.x) <= 2 && Math.abs(chrome.width - main.width) <= 2;
    const brandAligned = theme !== 'pink-custom' || Boolean(brand && main) &&
      (home && hero
        ? Math.abs(brand.x - Math.max(main.x + 18, hero.x - 20)) <= 4
        : Math.abs(brand.x - (main.x + 27)) <= 4);
    const cardsInsideHero = Boolean(hero) && cards.length > 0 && cards.every((card) =>
      card.y >= hero.y - 2 && card.y + card.height <= hero.y + hero.height + 2);
    const homeStructurePass = !home || (Boolean(hero) && (
      theme === 'pink-custom'
        ? Boolean(suggestions) && cards.length >= 2 && cards.length <= 4 && cardsInsideHero
        : !suggestions || (cards.length >= 2 && cards.length <= 4)
    ));
    const pinkLayoutAligned = theme !== 'pink-custom' ||
      (Boolean(sidebar) && sidebarAligned && sidebarInnerAligned && chromeAligned &&
        brandAligned && headerContentAligned && (!header || headerAligned));
    const pinkUniformScale = theme !== 'pink-custom' || !home || (
      Number.isFinite(layoutScale) && layoutScale >= .75 && layoutScale <= 2.5 &&
      Boolean(hero) && Boolean(composer) && Boolean(sidebar) &&
      near(hero.width, 1073 * layoutScale) && near(hero.height, 532 * layoutScale) &&
      near(composer.width, 883 * layoutScale) &&
      cards.every((card) => near(card.height, 184 * layoutScale, 6))
    );
    const composerContentGeometry = theme !== 'pink-custom' || !home || (
      Boolean(composer && composerEditor && composerFooterBox) &&
      // 内容块要撑满外框(只减掉边框),否则说明塌了或者多夹了一层。
      // 这里不能断言「高 = 常数 * layoutScale」: 输入框高度 = Codex 工具栏的固有高度
      // (不随缩放变化) + 设计稿留白 * 缩放,把它当成纯缩放量在别的窗口尺寸下必然对不上。
      composerFooterBox.height >= composer.height - 6 &&
      near(composerToolbarBottomGap, 18 * layoutScale, 5)
    );
    const composerPointerReady = theme !== 'pink-custom' || !home ||
      typeof window.__CODEX_DREAM_SKIN_STATE__?.composerPointerHandler === 'function';
    const polaroidExpected = Boolean(home) && innerWidth > 1120;
    const polaroidComposerGap = polaroid && composer
      ? polaroid.x - (composer.x + composer.width)
      : null;
    const polaroidBottomGap = polaroid && composer
      ? (composer.y + composer.height) - (polaroid.y + polaroid.height)
      : null;
    const polaroidPositionAligned = theme !== 'pink-custom' || !home ||
      (polaroidExpected
        ? near(polaroidComposerGap, 40 * layoutScale, 6) &&
          near(polaroidBottomGap, 0, 16 * layoutScale)
        : !polaroidVisible);
    const polaroidGeometry = !polaroidExpected ? !polaroidVisible :
      Boolean(polaroid) && polaroidVisible && Boolean(polaroidContent) &&
      near(polaroidContent.width, 139 * layoutScale, 3) &&
      near(polaroidContent.height, 185 * layoutScale, 3) &&
      polaroidVisualDetails && polaroidPositionAligned &&
      polaroid.x >= 0 && polaroid.x + polaroid.width <= innerWidth + 4 &&
      polaroid.y >= 0 && polaroid.y + polaroid.height <= innerHeight + 4;
    const pinkCompositionGeometry = theme !== 'pink-custom' || !home || (
      pinkUniformScale && glyphsCentered && composerContentGeometry && composerPointerReady && polaroidGeometry &&
      near(composer.x - hero.x, 8 * layoutScale, 8) &&
      near(composer.y - (hero.y + hero.height), 69 * layoutScale, 8) &&
      cards.every((card) =>
        near(card.width, 235 * layoutScale, 10) &&
        near(card.y - hero.y, (532 - 184 - ${JSON.stringify(PINK_CARD_FRAME_BOTTOM)}) * layoutScale, 8)) &&
      near(hero.y + hero.height - (cards.at(-1)?.y + cards.at(-1)?.height),
        ${JSON.stringify(PINK_CARD_FRAME_BOTTOM)} * layoutScale, 8) &&
      near(cards[0]?.x - hero.x, 37 * layoutScale, 8) &&
      near((hero.x + hero.width) - (cards.at(-1)?.x + cards.at(-1)?.width), 66 * layoutScale, 12) &&
      document.documentElement.scrollWidth <= document.documentElement.clientWidth &&
      document.documentElement.scrollHeight <= document.documentElement.clientHeight
    );
    const surfacePresent = Boolean(composer || main);
    const result = {
      installed: document.documentElement.classList.contains('codex-dream-skin'),
      version: window.__CODEX_DREAM_SKIN_STATE__?.version ?? null,
      expectedVersion: ${JSON.stringify(SKIN_VERSION)},
      theme,
      layoutScale,
      stylePresent: Boolean(document.getElementById('codex-dream-skin-style')),
      chromePresent: Boolean(document.getElementById('codex-dream-skin-chrome')),
      chromePointerEvents: getComputedStyle(document.getElementById('codex-dream-skin-chrome') || document.body).pointerEvents,
      homePresent: Boolean(home),
      suggestionsPresent: Boolean(suggestions),
      hero,
      cards,
      glyphAlignment,
      glyphsCentered,
      cardsInsideHero,
      homeStructurePass,
      pinkLayoutAligned,
      pinkUniformScale,
      pinkCompositionGeometry,
      surfacePresent,
      composer,
      composerFooter: composerFooterBox,
      composerToolbarBottomGap,
      composerContentGeometry,
      composerPointerReady,
      sidebar,
      sidebarInner,
      main,
      header,
      headerContent,
      chrome,
      brand,
      polaroid,
      polaroidContent,
      polaroidVisualDetails,
      polaroidComposerGap,
      polaroidBottomGap,
      polaroidPositionAligned,
      sidebarAligned,
      sidebarInnerAligned,
      headerAligned,
      headerContentAligned,
      chromeAligned,
      brandAligned,
      polaroidVisible,
      viewport: { width: innerWidth, height: innerHeight },
      documentOverflow: {
        x: document.documentElement.scrollWidth > document.documentElement.clientWidth,
        y: document.documentElement.scrollHeight > document.documentElement.clientHeight,
      },
    };
    result.pass = result.installed && result.version === result.expectedVersion &&
      result.stylePresent && result.chromePresent &&
      result.chromePointerEvents === 'none' && result.surfacePresent && Boolean(result.sidebar) &&
      result.homeStructurePass && result.pinkLayoutAligned &&
      result.pinkUniformScale && result.pinkCompositionGeometry;
    return result;
  })()`);
}

async function waitForVerifiedSession(session, timeoutMs, skinMode, expectedTheme) {
  const deadline = Date.now() + timeoutMs;
  let lastResult;
  let lastError;
  while (Date.now() < deadline) {
    try {
      lastResult = await verifySession(session, skinMode);
      if (expectedTheme && lastResult?.theme !== expectedTheme) {
        lastResult = { ...lastResult, pass: false, expectedTheme };
      }
      lastError = null;
      if (lastResult.pass) return lastResult;
    } catch (error) {
      lastError = error;
    }
    await new Promise((resolve) => setTimeout(resolve, 500));
  }
  if (!lastResult && lastError) throw lastError;
  return lastResult;
}

async function capture(session, outputPath) {
  await fs.mkdir(path.dirname(outputPath), { recursive: true });
  await session.send("Input.dispatchKeyEvent", { type: "keyDown", key: "Escape", code: "Escape", windowsVirtualKeyCode: 27 });
  await session.send("Input.dispatchKeyEvent", { type: "keyUp", key: "Escape", code: "Escape", windowsVirtualKeyCode: 27 });
  const viewport = await session.evaluate("({ width: innerWidth, height: innerHeight })");
  await session.send("Input.dispatchMouseEvent", {
    type: "mouseMoved",
    x: Math.round(viewport.width * 0.64),
    y: Math.round(viewport.height * 0.62),
    button: "none",
  });
  await new Promise((resolve) => setTimeout(resolve, 300));
  const result = await session.send("Page.captureScreenshot", {
    format: "png",
    fromSurface: true,
    captureBeyondViewport: false,
  });
  await fs.writeFile(outputPath, Buffer.from(result.data, "base64"));
}

async function runOneShot(options) {
  const payload = (options.mode === "once" || options.reload) ? await loadPayload(options.themeDir, options.skinMode) : null;
  const expectedTheme = options.themeDir && options.mode === "verify"
    ? (await loadTheme(options.themeDir, options.skinMode)).theme.id : null;
  const connected = await connectCodexTargets(options.port, options.timeoutMs);
  const results = [];
  let screenshotCaptured = false;
  try {
    for (const { target, session, probe } of connected) {
      try {
        if (options.mode === "remove") await removeFromSession(session);
        else if (options.mode === "once") await applyToSession(session, payload);
        if (options.mode === "once") {
          await new Promise((resolve) => setTimeout(resolve, 850));
        }
        if (options.reload) {
          await session.send("Page.reload", { ignoreCache: true });
          await new Promise((resolve) => setTimeout(resolve, 1600));
          if (options.mode !== "remove") await applyToSession(session, payload);
        }
        const verified = options.mode === "remove"
          ? await verifyRemovedSession(session)
          : (options.reload || options.mode === "once" || options.mode === "verify")
            ? await waitForVerifiedSession(session, options.timeoutMs, options.skinMode, expectedTheme)
            : await verifySession(session, options.skinMode);
        results.push({ targetId: target.id, markers: probe.markers, result: verified });
        if (options.screenshot && !screenshotCaptured) {
          await capture(session, options.screenshot);
          screenshotCaptured = true;
        }
      } finally {
        session.close();
      }
    }
  } finally {
    for (const { session } of connected) session.close();
  }
  console.log(JSON.stringify({ mode: options.mode, port: options.port, targets: results }, null, 2));
  const failed = results.length === 0 || results.some((item) =>
    options.mode === "remove" ? item.result !== true : !item.result?.pass);
  if (failed) process.exitCode = 2;
}

async function runWatch(options) {
  const identityAnchor = await connectBrowserIdentityAnchor(options.port, options.browserId);
  const sessions = new Map();
  const targetFailures = new Map();
  let stopping = false;
  let listFailures = 0;
  let lastListErrorLogAt = 0;
  const stop = () => { stopping = true; };
  const rejectTarget = (target, baseDelayMs, error = null) => {
    const previous = targetFailures.get(target.id) ?? { failures: 0, lastLogAt: 0 };
    const failures = previous.failures + 1;
    const delayMs = Math.min(30000, baseDelayMs * (2 ** Math.min(failures - 1, 4)));
    const now = Date.now();
    if (error && (failures === 1 || now - previous.lastLogAt >= 30000)) {
      console.error(`[dream-skin] inject failed for ${target.id}: ${error.message}; retrying in ${delayMs}ms`);
      previous.lastLogAt = now;
    }
    targetFailures.set(target.id, { failures, lastLogAt: previous.lastLogAt, until: now + delayMs });
  };
  process.on("SIGINT", stop);
  process.on("SIGTERM", stop);

  try {
    const payload = await loadPayload(options.themeDir, options.skinMode);
    while (!stopping) {
      if (identityAnchor.closed) {
        console.error("[dream-skin] original CDP browser identity closed; watcher is stopping instead of reconnecting");
        process.exitCode = 3;
        break;
      }
      let targets = [];
      try {
        targets = await listAppTargets(options.port);
        listFailures = 0;
      } catch (error) {
        listFailures += 1;
        const retryMs = Math.min(10000, 1000 * (2 ** Math.min(listFailures - 1, 4)));
        if (listFailures === 1 || Date.now() - lastListErrorLogAt >= 30000) {
          console.error(`[dream-skin] ${new Date().toISOString()} ${error.message}; retrying in ${retryMs}ms`);
          lastListErrorLogAt = Date.now();
        }
        await new Promise((resolve) => setTimeout(resolve, retryMs));
        continue;
      }

      const activeIds = new Set(targets.map((target) => target.id));
      for (const id of targetFailures.keys()) {
        if (!activeIds.has(id)) targetFailures.delete(id);
      }
      for (const [id, session] of sessions) {
        if (!activeIds.has(id) || session.closed) {
          session.close();
          sessions.delete(id);
          targetFailures.delete(id);
        }
      }

      for (const target of targets) {
        if (identityAnchor.closed) break;
        if (sessions.has(target.id)) continue;
        if ((targetFailures.get(target.id)?.until ?? 0) > Date.now()) continue;
        let session;
        try {
          session = await connectTarget(target, options.port);
          if (identityAnchor.closed) throw new CdpIdentityMismatchError("Original CDP browser identity closed");
          const probe = await probeSession(session);
          if (!probe?.codex) {
            rejectTarget(target, 5000);
            session.close();
            continue;
          }
          let lastReinjectErrorLogAt = 0;
          session.on("Page.loadEventFired", () => {
            setTimeout(() => applyToSession(session, payload).catch((error) => {
              if (Date.now() - lastReinjectErrorLogAt >= 30000) {
                console.error(`[dream-skin] reinject failed for ${target.id}: ${error.message}`);
                lastReinjectErrorLogAt = Date.now();
              }
            }), 250);
          });
          if (identityAnchor.closed) throw new CdpIdentityMismatchError("Original CDP browser identity closed");
          await applyToSession(session, payload);
          sessions.set(target.id, session);
          targetFailures.delete(target.id);
          console.log(`[dream-skin] injected target ${target.id}`);
        } catch (error) {
          session?.close();
          if (identityAnchor.closed || error instanceof CdpIdentityMismatchError) break;
          rejectTarget(target, 2500, error);
        }
      }
      await new Promise((resolve) => setTimeout(resolve, 1200));
    }
  } finally {
    identityAnchor.close();
    for (const session of sessions.values()) session.close();
  }
}

export { loadPayload, verifySession, removeFromSession, verifyRemovedSession };

function runSelfTest(options) {
  const valid = validatedDebuggerUrl({ webSocketDebuggerUrl: `ws://127.0.0.1:${options.port}/devtools/page/test` }, options.port);
  const browserId = browserIdFromVersion({
    webSocketDebuggerUrl: `ws://127.0.0.1:${options.port}/devtools/browser/test-browser`,
  }, options.port);
  const invalid = [
    "ws://example.com/devtools/page/test",
    `ws://127.0.0.1:${options.port + 1}/devtools/page/test`,
    `wss://127.0.0.1:${options.port}/devtools/page/test`,
    `ws://user@127.0.0.1:${options.port}/devtools/page/test`,
    `ws://127.0.0.1:${options.port}/unexpected/test`,
    `ws://127.0.0.1:${options.port}/devtools/page/test?query=1`,
  ];
  for (const value of invalid) {
    let rejected = false;
    try { validatedDebuggerUrl({ webSocketDebuggerUrl: value }, options.port); } catch { rejected = true; }
    if (!rejected) throw new Error(`CDP URL validation accepted an unsafe URL: ${value}`);
  }
  const invalidBrowserUrls = [
    `ws://127.0.0.1:${options.port}/devtools/page/not-a-browser`,
    `ws://127.0.0.1:${options.port}/devtools/browser/bad%20id`,
    `ws://127.0.0.1:${options.port}/devtools/browser/test?query=1`,
  ];
  for (const value of invalidBrowserUrls) {
    let rejected = false;
    try { browserIdFromVersion({ webSocketDebuggerUrl: value }, options.port); } catch { rejected = true; }
    if (!rejected) throw new Error(`Browser identity validation accepted an unsafe URL: ${value}`);
  }
  const validPageTarget = {
    id: "page-test",
    type: "page",
    url: "app://codex/",
    webSocketDebuggerUrl: `ws://127.0.0.1:${options.port}/devtools/page/page-test`,
  };
  const invalidPageTargets = [
    { ...validPageTarget, webSocketDebuggerUrl: `ws://127.0.0.1:${options.port}/devtools/browser/page-test` },
    { ...validPageTarget, id: "other-page" },
    { ...validPageTarget, id: 123 },
    { ...validPageTarget, type: "other" },
  ];
  if (!valid || browserId !== "test-browser" || !isValidCdpPageTarget(validPageTarget, options.port) ||
      invalidPageTargets.some((item) => isValidCdpPageTarget(item, options.port))) {
    throw new Error("CDP URL and target validation self-test failed");
  }
  console.log(JSON.stringify({ pass: true, version: SKIN_VERSION, test: "loopback-cdp-validation" }));
}

async function checkPayload(options) {
  const payload = await loadPayload(options.themeDir, options.skinMode);
  if (/__DREAM_(CSS|ART|THEME|VERSION)_JSON__/.test(payload)) {
    throw new Error("Payload placeholders were not fully replaced");
  }
  console.log(JSON.stringify({ pass: true, version: SKIN_VERSION, payloadBytes: Buffer.byteLength(payload) }));
}

// import.meta.main is available from Node 22.18. Older Node 22 releases
// also run the launcher, so keep an entry-point check for them.
if (import.meta.main ?? (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url))) {
  const options = parseArgs(process.argv.slice(2));
  if (options.mode === "self-test") runSelfTest(options);
  else if (options.mode === "check-payload") await checkPayload(options);
  else if (options.mode === "watch") await runWatch(options);
  else await runOneShot(options);
}
