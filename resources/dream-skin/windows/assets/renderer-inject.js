((cssText, artDataUrl, theme) => {
  const STATE_KEY = "__CODEX_DREAM_SKIN_STATE__";
  const STYLE_ID = "codex-dream-skin-style";
  const CHROME_ID = "codex-dream-skin-chrome";
  const SKIN_VERSION = __DREAM_VERSION_JSON__;
  const STYLE_VERSION = "7";
  const PINK_PLACEHOLDER = "随心输入，让灵感陪你一起写代码吧～";
  window.__CODEX_DREAM_SKIN_DISABLED__ = false;

  // Codex 26.730.8199.0(2026-08-05 商店版更新)把外壳语义类名换成了带 hash 的 CSS module
  // 类(hash 每次构建都变),但给出了稳定的语义 data-* 属性。优先认 data 属性,旧类名回退,
  // 新旧两代都能锚到正确节点。注意不能只回退成 document.querySelector("main") —— 新版里
  // 第一个 <main> 是最外层窗口壳(整窗大小),不是内容区,拿它算布局会整体偏掉。
  // 必须**按优先级逐个查**,不能写成 'A, B, C' 一次 querySelector —— 选择器列表没有优先级,
  // querySelector 返回的是文档顺序最靠前的匹配。新版 Codex 里第一个 <main> 是一个被
  // Tailwind `.invisible` 父元素藏起来的窗口浮层(整窗大小),裸 `main` 兜底会命中它,
  // 于是 .dream-home-shell 被打到隐藏壳上、布局全锚到一个不可见的 1280×820 盒子,
  // 表现就是主内容整块消失、只剩皮肤浮层。
  const SHELL_MAIN_SELECTORS = ['main[data-app-shell-main-surface]', 'main.main-surface', 'main'];
  const SHELL_HEADER_SELECTOR =
    ':scope > header[data-app-shell-application-menu-bar], :scope > header.app-header-tint';
  const resolveShellMain = () => {
    for (const selector of SHELL_MAIN_SELECTORS) {
      const node = document.querySelector(selector);
      if (node) return node;
    }
    return null;
  };

  // ── 配色令牌层 ───────────────────────────────────────────────────────────
  // 主题只在 theme.json 里声明 colors / appearance / art,运行时把它们翻译成 CSS 变量
  // 和语义部件属性;主题 CSS 于是不必再逐个手写 Codex 的选择器(现有 10 个主题为此写了
  // 4000 多行,而且每次 Codex 换 DOM 都要跟着改)。
  // 变量名与 [data-ds-part] 沿用 Fei-Away/Codex-Dream-Skin 的约定,按那套格式写的
  // 主题(theme.css 往往只有几行)可以直接放进 themes/ 用。
  const DS_COLOR_KEYS = Object.freeze([
    "background", "panel", "panelAlt", "accent", "accentAlt",
    "secondary", "highlight", "text", "muted", "line",
  ]);
  const DS_PART_ATTR = "data-ds-part";
  const toKebab = (value) => value.replace(/[A-Z]/g, (ch) => `-${ch.toLowerCase()}`);

  const applyThemeTokens = (root) => {
    const colors = theme?.colors && typeof theme.colors === "object" ? theme.colors : {};
    // 只有声明了 colors 的主题才打这个标记 —— dream-skin.css 末尾的令牌接管块以它为闸门,
    // 没声明的老主题不会命中,外观与加令牌层之前完全一致(零回归)。
    if (DS_COLOR_KEYS.some((key) => typeof colors[key] === "string" && colors[key].trim())) {
      root.dataset.dsTokens = "true";
    } else {
      delete root.dataset.dsTokens;
    }
    for (const key of DS_COLOR_KEYS) {
      const raw = colors[key];
      const value = typeof raw === "string" ? raw.trim() : "";
      // 驼峰与短横线两种拼法都写一份:CSS 自定义属性区分大小写,而主题作者两种都可能用,
      // 多设一条变量远比猜错便宜。
      for (const name of new Set([`--ds-theme-color-${key}`, `--ds-theme-color-${toKebab(key)}`])) {
        if (value) root.style.setProperty(name, value);
        else root.style.removeProperty(name);
      }
    }
    if (theme?.appearance === "light" || theme?.appearance === "dark") {
      root.dataset.dsAppearance = theme.appearance;
    } else {
      delete root.dataset.dsAppearance;
    }
    const art = theme?.art && typeof theme.art === "object" ? theme.art : {};
    const focus = (value, fallback) => {
      const parsed = Number(value);
      return Number.isFinite(parsed) ? Math.min(1, Math.max(0, parsed)) : fallback;
    };
    root.style.setProperty("--ds-art-focus-x", `${(focus(art.focusX, 0.5) * 100).toFixed(2)}%`);
    root.style.setProperty("--ds-art-focus-y", `${(focus(art.focusY, 0.5) * 100).toFixed(2)}%`);
    for (const [key, prop] of [["safeArea", "dsSafeArea"], ["taskMode", "dsTaskMode"]]) {
      if (typeof art[key] === "string" && art[key]) root.dataset[prop] = art[key];
      else delete root.dataset[prop];
    }
  };

  // Codex 每次重渲染都会换掉节点,所以每轮先清空再打,不能只增不减。
  const tagThemeParts = (parts) => {
    document.querySelectorAll(`[${DS_PART_ATTR}]`)
      .forEach((node) => node.removeAttribute(DS_PART_ATTR));
    for (const [name, value] of Object.entries(parts)) {
      for (const node of Array.isArray(value) ? value : [value]) {
        node?.setAttribute?.(DS_PART_ATTR, name);
      }
    }
  };

  const escapeHtml = (value) => String(value ?? "")
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");

  // 单位 = 设计稿(设计图/皮肤/skin-01.jpg, 1400x890)的像素。
  // 渲染值 = 本表数值 * layoutScale, layoutScale = min(flow.w/flowWidth, home.h/homeHeight)。
  //
  // 逐项实测(扫描 skin-01.jpg 的边缘得到,勿凭手感回调):
  //   侧栏右缘 251 / hero 288..1361 x 124..656 / 输入框 296..1179 x 673..854
  //   卡片 326..573, 584..817, 826..1058, 1067..1295, y 456..640
  // flowWidth 取设计稿 flow 宽: 内容区(1400-251=1149) 减去 flow 相对 home 的左右内边距
  // (线上实测各 15px, 折算设计稿 ≈16) => 1149-32 = 1117。
  // 早先这里是 1025,比真值小 8%,导致 widthScale 永远大于 heightScale、宽度约束失效,
  // 于是 hero 只能按高度定尺寸而比设计稿窄了 9% —— 这就是"跟设计图不一样"的根因。
  const PINK_LAYOUT = Object.freeze({
    flowWidth: 1117,
    homeHeight: 790,
    heroWidth: 1073,
    heroHeight: 532,
    flowTop: 45,
    flowGap: 22,
    copyTop: 172,
    copyLeft: 74,
    cardHeight: 184,
    cardFrameBottom: 16,
    cardFrameLeft: 37,
    cardFrameRight: 66,
    cardGridGap: 10,
    heroRadius: 18,
    signatureSize: 38,
    signatureLineHeight: 40,
    titleSize: 40,
    titleLineHeight: 49,
    subtitleSize: 16,
    subtitleLineHeight: 24.8,
    cardRadius: 16,
    cardHoverLift: -2,
    cardIconTop: 18,
    cardIconSize: 74,
    cardGlyphOne: 48,
    cardGlyphTwo: 45,
    cardGlyphThree: 44,
    cardTextTop: 98,
    cardTextInset: 12,
    cardTextHeight: 50,
    cardFontSize: 18,
    cardLineHeight: 25,
    cardHeartBottom: 16,
    cardHeartWidth: 18,
    cardHeartHeight: 16,
    composerWidth: 883,
    // 人物头部越过 hero 卡片上沿的高度。设计稿实测: 毛帽顶 y≈60、卡片上沿 124 => 64。
    heroPeekRise: 89,
    // 设计稿里工具栏下方留白 18 单位 —— 这才是真正的设计量,输入框总高是推导出来的。
    composerBottomGap: 18,
    // 仅在拿不到工具栏位置时兜底(正常路径按内容实高动态算,见上面的注释)。
    composerMinHeight: 124,
    projectHeight: 54,
    projectPaddingTop: 24,
    projectPaddingX: 6,
    projectPaddingBottom: 4,
    projectLabelLeft: 13,
    projectLabelTop: 6,
    projectLabelSize: 13,
    projectLabelLineHeight: 19.5,
    composerTopOffset: 69,
    railOffsetX: 8,
    panelRadius: 18,
    flowerWidth: 190,
    flowerHeight: 72,
    flowerBottom: 24,
    // 拍立得实测(同样来自 skin-01.jpg):
    //   照片区水平弦长 126 / 左右边拟合倾角 11.8deg => 照片真实宽 126*cos(11.8)=123
    //   相纸 = 123 + 2*8(白边) = 139 宽; 高 = 110(照片) + 8(上白边) + 67(下白边) = 185
    //   未旋转盒 左1236 下840; 输入框 右1179 下854 => 间距 57 / 底部内缩 14
    polaroidWidth: 139,
    polaroidHeight: 185,
    polaroidBorder: 8,
    polaroidBottomBorder: 67,
    polaroidLabelSize: 11,
    // 左上角悬挂的心形吊坠(含上方挂钩),不是蝴蝶结 —— 蝴蝶结在顶边中央。
    polaroidBowWidth: 34,
    polaroidBowHeight: 52,
    // 顶边中央的蝴蝶结: 设计稿里拍立得就是靠它"挂"在 hero 卡底缘上的。
    polaroidRibbonWidth: 22,
    polaroidRibbonHeight: 34,
    polaroidComposerGap: 57,
    polaroidBottomInset: 14,
  });
  const MANAGED_CLASSES = Object.freeze([
    "dream-home-flow",
    "dream-home-stage",
    "dream-hero",
    "dream-hero-copy",
    "dream-home-suggestions",
    "dream-suggestion-card",
    "dream-project-panel",
    "dream-home-composer",
    "dream-composer-rail",
    "dream-approval-mode",
    "dream-home-header",
    "dream-home-upsell",
    "dream-header-native-context",
  ]);

  const scaledCssLength = (value, scale) => {
    const rounded = Math.round(value * scale * 100) / 100;
    return `${rounded}px`;
  };

  const restoreManagedInlineStylesForNode = (node) => {
    if (!node) return;
    const properties = (node.dataset.dreamPinkInline || "").split(",").filter(Boolean);
    if (!properties.length) return;
    let ledger = {};
    try {
      ledger = JSON.parse(node.dataset.dreamPinkInlineOriginal || "{}");
    } catch {
      ledger = {};
    }
    properties.forEach((property) => {
      const record = ledger[property] || {};
      const hasManagedSignature = Object.prototype.hasOwnProperty.call(record, "managedValue");
      const stillManaged = !hasManagedSignature || (
        node.style.getPropertyValue(property) === record.managedValue &&
        node.style.getPropertyPriority(property) === (record.managedPriority || "important")
      );
      if (!stillManaged) return;
      node.style.removeProperty(property);
      if (record.value) node.style.setProperty(property, record.value, record.priority || "");
    });
    delete node.dataset.dreamPinkInline;
    delete node.dataset.dreamPinkInlineOriginal;
  };

  const clearManagedInlineStyles = () => {
    document.querySelectorAll("[data-dream-pink-inline]").forEach(restoreManagedInlineStylesForNode);
  };

  const setManagedInlineStyles = (node, styles) => {
    if (!node) return;
    restoreManagedInlineStylesForNode(node);
    const properties = [];
    const ledger = {};
    for (const [property, value] of Object.entries(styles)) {
      ledger[property] = {
        value: node.style.getPropertyValue(property),
        priority: node.style.getPropertyPriority(property),
      };
      node.style.setProperty(property, value, "important");
      ledger[property].managedValue = node.style.getPropertyValue(property);
      ledger[property].managedPriority = node.style.getPropertyPriority(property);
      properties.push(property);
    }
    node.dataset.dreamPinkInline = properties.join(",");
    node.dataset.dreamPinkInlineOriginal = JSON.stringify(ledger);
  };

  const updateManagedInlineStyle = (node, property, value) => {
    if (!node) return;
    const properties = (node.dataset.dreamPinkInline || "").split(",").filter(Boolean);
    if (!properties.includes(property)) {
      setManagedInlineStyles(node, { [property]: value });
      return;
    }
    node.style.setProperty(property, value, "important");
    let ledger = {};
    try {
      ledger = JSON.parse(node.dataset.dreamPinkInlineOriginal || "{}");
    } catch {
      ledger = {};
    }
    ledger[property] = {
      ...(ledger[property] || {}),
      managedValue: node.style.getPropertyValue(property),
      managedPriority: node.style.getPropertyPriority(property),
    };
    node.dataset.dreamPinkInlineOriginal = JSON.stringify(ledger);
  };

  const restoreManagedText = () => {
    document.querySelectorAll("[data-dream-placeholder-original]").forEach((node) => {
      const managed = node.dataset.dreamPlaceholderManaged;
      const current = node.getAttribute("data-placeholder");
      if (managed == null || current === managed) {
        if (node.dataset.dreamPlaceholderOriginalPresent === "false") {
          node.removeAttribute("data-placeholder");
        } else {
          node.setAttribute("data-placeholder", node.dataset.dreamPlaceholderOriginal || "");
        }
      }
      delete node.dataset.dreamPlaceholderOriginal;
      delete node.dataset.dreamPlaceholderOriginalPresent;
      delete node.dataset.dreamPlaceholderManaged;
    });
  };

  // Enhanced mode only owns its stylesheet and blob. Release both before
  // installing the full layout, even if the selected theme ID is unchanged.
  if (window[STATE_KEY]?.mode === "enhanced") window[STATE_KEY].cleanup();
  const previous = window[STATE_KEY];
  if (previous?.observer) previous.observer.disconnect();
  if (previous?.layoutObserver) previous.layoutObserver.disconnect();
  if (previous?.timer) clearInterval(previous.timer);
  if (previous?.scheduler?.timeout) clearTimeout(previous.scheduler.timeout);
  if (previous?.layoutScheduler?.frame != null) cancelAnimationFrame(previous.layoutScheduler.frame);
  if (previous?.resizeHandler) window.removeEventListener("resize", previous.resizeHandler);
  if (previous?.composerPointerHandler) {
    document.removeEventListener("pointerdown", previous.composerPointerHandler, true);
  }
  let previousArtUrl = previous?.artUrl || null;
  const artUrl = (() => {
    const comma = artDataUrl.indexOf(",");
    const mime = artDataUrl.slice(5, comma).split(";", 1)[0] || "image/png";
    const binary = atob(artDataUrl.slice(comma + 1));
    const bytes = new Uint8Array(binary.length);
    for (let index = 0; index < binary.length; index += 1) bytes[index] = binary.charCodeAt(index);
    return URL.createObjectURL(new Blob([bytes], { type: mime }));
  })();
  const existingStyle = document.getElementById(STYLE_ID);
  if (existingStyle) {
    existingStyle.textContent = cssText;
    existingStyle.dataset.dreamVersion = STYLE_VERSION;
  }

  let observeLayoutTargets = () => {};

  // When the responsive home composer is taller than its editor content,
  // delegate clicks in the remaining surface to the real editor. Keep native
  // controls (and direct editor clicks) on their normal event path.
  const composerPointerHandler = (event) => {
    if (theme?.id !== "pink-custom" || event.button !== 0) return;
    const target = event.target instanceof Element ? event.target : null;
    const composer = target?.closest(".dream-home-composer");
    if (!composer || target.closest([
      "button",
      "a",
      "input",
      "textarea",
      "select",
      "[role='button']",
      "[role='combobox']",
      "[contenteditable='true']",
    ].join(","))) return;
    const editor = composer.querySelector(".ProseMirror[contenteditable='true']");
    editor?.focus({ preventScroll: true });
  };
  document.addEventListener("pointerdown", composerPointerHandler, true);

  const ensure = () => {
    if (window.__CODEX_DREAM_SKIN_DISABLED__) return;
    const root = document.documentElement;
    if (!root) return;
    root.classList.add("codex-dream-skin");
    // Codex 26.730 的配色由 `html.electron-dark` 驱动 Tailwind 的 --token-* 变量,
    // 光靠 CSS 的 `color-scheme: light` 翻不过来(那只影响原生控件)。粉系皮肤整体是浅色稿,
    // 生效期间把暗色类摘掉、并记下来供 cleanup 还原,别让用户的 Codex 永久变浅色。
    if (root.classList.contains("electron-dark")) {
      root.dataset.dreamRestoreElectronDark = "true";
      root.classList.remove("electron-dark");
    }
    root.dataset.dreamTheme = theme?.id || "dream";
    if (theme?.galleryPreset === true) {
      root.dataset.dreamGallery = "true";
    } else {
      delete root.dataset.dreamGallery;
    }
    root.style.setProperty("--dream-art", `url("${artUrl}")`);
    applyThemeTokens(root);
    if (previousArtUrl && previousArtUrl !== artUrl) {
      URL.revokeObjectURL(previousArtUrl);
      previousArtUrl = null;
    }

    let style = document.getElementById(STYLE_ID);
    if (!style) {
      style = document.createElement("style");
      style.id = STYLE_ID;
      (document.head || root).appendChild(style);
    }
    // 印记要带上主题 id:只比 STYLE_VERSION 的话,在同一个页面里换主题时 cssText 变了、
    // 版本号没变,旧主题的样式表会原封不动留着,新主题只有令牌生效、选择器全被旧规则压住。
    const styleStamp = `${STYLE_VERSION}:${theme?.id || "dream"}`;
    if (style.dataset.dreamVersion !== styleStamp) {
      style.textContent = cssText;
      style.dataset.dreamVersion = styleStamp;
    }

    const shellMain = resolveShellMain();
    observeLayoutTargets(shellMain);
    const sidebar = document.querySelector("aside.app-shell-left-panel");
    const homeSelector = '[role="main"]:has([data-testid="home-icon"])';
    const home = shellMain?.matches(homeSelector) ? shellMain : shellMain?.querySelector(homeSelector) || null;
    for (const candidate of document.querySelectorAll('[role="main"].dream-home')) {
      if (candidate !== home) candidate.classList.remove("dream-home");
    }
    if (home) home.classList.add("dream-home");

    for (const className of MANAGED_CLASSES) {
      document.querySelectorAll(`.${className}`).forEach((node) => node.classList.remove(className));
    }
    clearManagedInlineStyles();
    restoreManagedText();

    // 沿标题容器逐层下钻,不能用 firstElementChild:Codex 26.730 在 home 首位插了个
    // 塌陷的横幅占位(div.home-banners,高 0),按位置取会整条走进死枝 —— 而且随后还会给
    // 它设 min-height:100% 的内联样式,把真正的内容整块顶到视口外(表现为主区域全空)。
    const HOME_HEAD = '[data-feature="game-source"]';
    const stepDown = (node) => node?.querySelector(`:scope > div:has(${HOME_HEAD})`) || null;
    const pink = theme?.id === "pink-custom";
    const homeFlow = stepDown(home) || (!pink && home?.firstElementChild) || null;
    const homeStage = stepDown(homeFlow) || (!pink && homeFlow?.firstElementChild) || null;
    const nativeHero = stepDown(homeStage) || (!pink && homeStage?.firstElementChild) || null;
    const composer = home?.querySelector("[data-composer-surface-variant], .composer-surface-chrome") || null;
    let suggestions = home?.querySelector(".group\\/home-suggestions:not(.dream-fallback-suggestions)") || null;
    // Some home variants render a zero-sized heading or an empty suggestions
    // shell. Own just the panel in that case, never move the native editor.
    const nativeBox = nativeHero?.getBoundingClientRect();
    const needsPanel = pink && home && composer && (
      !nativeBox?.width || !nativeBox.height || nativeHero.contains(composer) ||
      !nativeHero.children[1]?.contains(suggestions) ||
      suggestions?.querySelectorAll("button").length !== 4
    );
    let panel = home?.querySelector(":scope > .dream-compat-hero");
    for (const old of document.querySelectorAll(".dream-compat-hero")) {
      if (!needsPanel || old !== panel) old.remove();
    }
    if (needsPanel) {
      if (!panel) {
        panel = document.createElement("section");
        panel.className = "dream-compat-hero";
        panel.innerHTML = '<div><div class="dream-compat-heading"></div></div>';
        home.appendChild(panel);
      }
      if (getComputedStyle(home).position === "static") setManagedInlineStyles(home, { position: "relative" });
      const heading = nativeHero && !nativeHero.contains(composer)
        ? nativeHero : home.querySelector(HOME_HEAD) || home.querySelector('[data-testid="home-icon"]');
      if (!heading?.contains(composer)) setManagedInlineStyles(heading, { display: "none" });
      if (!suggestions?.contains(composer)) setManagedInlineStyles(suggestions, { display: "none" });
      suggestions = null;
    }
    const hero = needsPanel ? panel : nativeHero;
    const heroCopy = hero?.querySelector('[data-feature="game-source"], .dream-compat-heading') || null;
    let fallbackFrame = hero?.querySelector(":scope > .dream-fallback-frame") || null;
    if (needsPanel) {
      if (!fallbackFrame) {
        const labels = [
          "探索并理解代码",
          "构建新功能、应用或工具",
          "审查代码并提出修改建议",
          "修复问题和失败",
        ];
        fallbackFrame = document.createElement("div");
        fallbackFrame.className = "dream-fallback-frame";
        fallbackFrame.innerHTML = `<section class="group/home-suggestions dream-fallback-suggestions"><div><div>${labels.map((label) => `
          <div><button type="button"><span><span></span></span><span><span>${escapeHtml(label)}</span></span></button></div>`).join("")}
        </div></div></section>`;
        fallbackFrame.addEventListener("click", (event) => {
          const button = event.target.closest("button");
          const editor = home.querySelector('.dream-home-composer .ProseMirror[contenteditable="true"]');
          if (!button || !editor) return;
          editor.focus({ preventScroll: true });
          if (document.activeElement === editor && !editor.textContent.trim() &&
              !editor.querySelector('[contenteditable="false"], img') && document.getSelection()?.isCollapsed) {
            document.execCommand("insertText", false, button.textContent.trim());
          }
        });
        hero.appendChild(fallbackFrame);
      }
      suggestions = fallbackFrame.querySelector(".dream-fallback-suggestions");
    } else if (fallbackFrame) {
      fallbackFrame.remove();
      fallbackFrame = null;
    }
    const projectSelector = home?.querySelector(".group\\/project-selector") || null;
    const projectPanel = projectSelector?.closest("div:has(> .horizontal-scroll-fade-mask)") || null;
    const placeholder = composer?.querySelector("p[data-placeholder]") || null;
    let composerRail = composer?.parentElement || null;
    while (composerRail && composerRail !== home &&
      !composerRail.classList.contains("max-w-(--thread-content-max-width)")) {
      composerRail = composerRail.parentElement;
    }
    if (composerRail === home || composerRail?.contains(hero) || composerRail?.contains(nativeHero)) composerRail = null;
    if (!composerRail && composer && theme?.id === "pink-custom") {
      const parent = composer.parentElement;
      composerRail = parent !== home && parent !== homeFlow && parent !== homeStage &&
        !parent.contains(nativeHero) && parent.getBoundingClientRect().width ? parent : composer;
    }
    const homeHeader = shellMain?.querySelector(SHELL_HEADER_SELECTOR) || null;
    // 语义部件:主题 CSS 用 [data-ds-part="..."] 选中它们,不必再跟着 Codex 的类名/层级跑。
    tagThemeParts({
      root: document.documentElement,
      shell: shellMain,
      sidebar,
      menubar: homeHeader,
      home,
      hero,
      composer,
      editor: composer?.querySelector('.ProseMirror[contenteditable="true"]') || null,
      card: suggestions ? [...suggestions.querySelectorAll("button")] : [],
    });
    const headerSurface = homeHeader?.querySelector('[data-testid="app-shell-header-context-menu-surface"]') || null;
    const headerGrid = headerSurface?.firstElementChild?.firstElementChild || null;
    const nativeHeaderContext = headerGrid?.firstElementChild || null;

    homeFlow?.classList.add("dream-home-flow");
    homeStage?.classList.add("dream-home-stage");
    hero?.classList.add("dream-hero");
    heroCopy?.classList.add("dream-hero-copy");
    suggestions?.classList.add("dream-home-suggestions");
    suggestions?.querySelectorAll("button").forEach((button, index) => {
      button.classList.add("dream-suggestion-card");
      button.dataset.dreamCard = String(index + 1);
    });
    projectPanel?.classList.add("dream-project-panel");
    composer?.classList.add("dream-home-composer");
    composerRail?.classList.add("dream-composer-rail");
    composer?.querySelectorAll("button").forEach((button) => {
      if (button.matches('[data-composer-navigation-target="permissions"]') ||
          /替我审批|请求批准|完全访问|ask for approval|request approval|full access/i.test(button.textContent || "")) {
        button.classList.add("dream-approval-mode");
      }
    });
    if (home) homeHeader?.classList.add("dream-home-header");
    nativeHeaderContext?.classList.add("dream-header-native-context");
    if (home && homeHeader) {
      for (const control of homeHeader.querySelectorAll("button, a")) {
        const label = `${control.textContent || ""} ${control.getAttribute("aria-label") || ""}`;
        if (/\bplus\b|获取\s*plus|升级/i.test(label)) control.classList.add("dream-home-upsell");
      }
    }

    if (theme?.id === "pink-custom") {
      const sidebarBox = sidebar?.getBoundingClientRect() || null;
      const shellMainBox = shellMain?.getBoundingClientRect() || null;
      setManagedInlineStyles(homeHeader, {
        left: `${Math.round(sidebarBox?.right ?? shellMainBox?.left ?? 0)}px`,
        right: "0",
        width: "auto",
      });
      setManagedInlineStyles(nativeHeaderContext, {
        visibility: "hidden",
      });
    }
    if (theme?.id === "pink-custom" && hero) {
      const homeBox = home?.getBoundingClientRect() || null;
      const flowBox = homeFlow?.getBoundingClientRect() || null;
      const widthScale = (flowBox?.width || homeBox.width) / PINK_LAYOUT.flowWidth;
      const heightScale = homeBox?.height ? homeBox.height / PINK_LAYOUT.homeHeight : 1;
      const layoutScale = Math.max(.78, Math.min(2.4, widthScale, heightScale));
      const px = (value) => scaledCssLength(value, layoutScale);
      const suggestionFrame = suggestions?.closest(".dream-fallback-frame") || hero.children[1] || null;
      const suggestionViewport = suggestions?.firstElementChild || null;
      const suggestionGrid = suggestionViewport?.firstElementChild || null;
      root.dataset.dreamPinkScale = layoutScale.toFixed(4);
      setManagedInlineStyles(root, {
        "--pink-layout-scale": layoutScale.toFixed(4),
        "--pink-canvas-width": px(PINK_LAYOUT.heroWidth),
        "--pink-composer-width": px(PINK_LAYOUT.composerWidth),
        "--pink-flow-top": px(PINK_LAYOUT.flowTop),
        "--pink-flow-gap": px(PINK_LAYOUT.flowGap),
        "--pink-hero-height": px(PINK_LAYOUT.heroHeight),
        "--pink-hero-radius": px(PINK_LAYOUT.heroRadius),
        "--pink-signature-size": px(PINK_LAYOUT.signatureSize),
        "--pink-signature-line-height": px(PINK_LAYOUT.signatureLineHeight),
        "--pink-title-size": px(PINK_LAYOUT.titleSize),
        "--pink-title-line-height": px(PINK_LAYOUT.titleLineHeight),
        "--pink-subtitle-size": px(PINK_LAYOUT.subtitleSize),
        "--pink-subtitle-line-height": px(PINK_LAYOUT.subtitleLineHeight),
        "--pink-card-height": px(PINK_LAYOUT.cardHeight),
        "--pink-card-frame-bottom": px(PINK_LAYOUT.cardFrameBottom),
        "--pink-card-grid-gap": px(PINK_LAYOUT.cardGridGap),
        "--pink-card-radius": px(PINK_LAYOUT.cardRadius),
        "--pink-card-hover-lift": px(PINK_LAYOUT.cardHoverLift),
        "--pink-card-icon-top": px(PINK_LAYOUT.cardIconTop),
        "--pink-card-icon-size": px(PINK_LAYOUT.cardIconSize),
        "--pink-card-glyph-one": px(PINK_LAYOUT.cardGlyphOne),
        "--pink-card-glyph-two": px(PINK_LAYOUT.cardGlyphTwo),
        "--pink-card-glyph-three": px(PINK_LAYOUT.cardGlyphThree),
        "--pink-card-text-top": px(PINK_LAYOUT.cardTextTop),
        "--pink-card-text-inset": px(PINK_LAYOUT.cardTextInset),
        "--pink-card-text-height": px(PINK_LAYOUT.cardTextHeight),
        "--pink-card-font-size": px(PINK_LAYOUT.cardFontSize),
        "--pink-card-line-height": px(PINK_LAYOUT.cardLineHeight),
        "--pink-card-heart-bottom": px(PINK_LAYOUT.cardHeartBottom),
        "--pink-card-heart-width": px(PINK_LAYOUT.cardHeartWidth),
        "--pink-card-heart-height": px(PINK_LAYOUT.cardHeartHeight),
        "--pink-composer-min-height": "0px",
        "--pink-project-height": px(PINK_LAYOUT.projectHeight),
        "--pink-project-label-left": px(PINK_LAYOUT.projectLabelLeft),
        "--pink-project-label-top": px(PINK_LAYOUT.projectLabelTop),
        "--pink-project-label-size": px(PINK_LAYOUT.projectLabelSize),
        "--pink-project-label-line-height": px(PINK_LAYOUT.projectLabelLineHeight),
        "--pink-panel-radius": px(PINK_LAYOUT.panelRadius),
        "--pink-flower-width": px(PINK_LAYOUT.flowerWidth),
        "--pink-flower-height": px(PINK_LAYOUT.flowerHeight),
        "--pink-flower-bottom": `-${px(PINK_LAYOUT.flowerBottom)}`,
        "--pink-polaroid-width": px(PINK_LAYOUT.polaroidWidth),
        "--pink-polaroid-height": px(PINK_LAYOUT.polaroidHeight),
        "--pink-polaroid-border": px(PINK_LAYOUT.polaroidBorder),
        "--pink-polaroid-bottom-border": px(PINK_LAYOUT.polaroidBottomBorder),
        "--pink-polaroid-label-size": px(PINK_LAYOUT.polaroidLabelSize),
        "--pink-polaroid-bow-width": px(PINK_LAYOUT.polaroidBowWidth),
        "--pink-polaroid-bow-height": px(PINK_LAYOUT.polaroidBowHeight),
        "--pink-polaroid-ribbon-width": px(PINK_LAYOUT.polaroidRibbonWidth),
        "--pink-polaroid-ribbon-height": px(PINK_LAYOUT.polaroidRibbonHeight),
      });
      setManagedInlineStyles(homeFlow, {
        "padding-top": px(PINK_LAYOUT.flowTop),
        "row-gap": px(PINK_LAYOUT.flowGap),
        "column-gap": px(PINK_LAYOUT.flowGap),
      });
      setManagedInlineStyles(hero, {
        ...(needsPanel ? {
          position: "absolute",
          top: px(PINK_LAYOUT.flowTop),
          left: "50%",
          transform: "translateX(-50%)",
          "z-index": "4",
        } : {}),
        width: px(PINK_LAYOUT.heroWidth),
        "max-width": px(PINK_LAYOUT.heroWidth),
        height: px(PINK_LAYOUT.heroHeight),
        "min-height": px(PINK_LAYOUT.heroHeight),
        "flex-grow": "0",
        "flex-shrink": "0",
        "flex-basis": "auto",
        overflow: "visible",
        border: "0",
        "background-image": "none",
      });
      // The reference artwork lets the girl's head rise above the hero's top
      // edge. One aligned artwork layer pair recreates it: .dream-hero-art
      // clips the panel render to the rounded frame (and carries its border),
      // .dream-hero-peek shows the same aligned render above the edge through
      // a soft silhouette mask. Both must stay AFTER the copy container and
      // card frame, which are addressed through :first-child / :nth-child(2).
      let heroArt = hero.querySelector(":scope > .dream-hero-art");
      if (!heroArt) {
        heroArt = document.createElement("div");
        heroArt.className = "dream-hero-art";
        heroArt.setAttribute("aria-hidden", "true");
        const heroArtImg = document.createElement("div");
        heroArtImg.className = "dream-hero-art-img";
        heroArt.append(heroArtImg);
        hero.append(heroArt);
      }
      // 全局查找而不是 hero 的直接子节点: 下面 chrome 那段会把它移出 hero(躲开滚动容器
      // 的裁剪),再按 :scope 找就永远找不到,于是每次 ensure 都会多建一个,残留节点还会
      // 顶替掉真正被定位的那个。
      let heroPeek = document.querySelector(".dream-hero-peek");
      if (!heroPeek) {
        heroPeek = document.createElement("div");
        heroPeek.className = "dream-hero-peek";
        heroPeek.setAttribute("aria-hidden", "true");
        hero.append(heroPeek);
      }
      setManagedInlineStyles(hero.firstElementChild, {
        "align-items": "flex-start",
        "justify-content": "flex-start",
        "padding-top": px(PINK_LAYOUT.copyTop),
        "padding-right": "0",
        "padding-bottom": "0",
        "padding-left": px(PINK_LAYOUT.copyLeft),
      });
      setManagedInlineStyles(suggestionFrame, {
        position: "absolute",
        "z-index": "4",
        left: px(PINK_LAYOUT.cardFrameLeft),
        right: px(PINK_LAYOUT.cardFrameRight),
        width: "auto",
        top: "auto",
        bottom: px(PINK_LAYOUT.cardFrameBottom),
        height: px(PINK_LAYOUT.cardHeight),
        "margin-top": "0",
        "margin-right": "0",
        "margin-bottom": "0",
        "margin-left": "0",
      });
      setManagedInlineStyles(suggestions, { width: "100%", height: "100%", "align-items": "stretch" });
      setManagedInlineStyles(suggestionViewport, { width: "100%", height: "100%" });
      setManagedInlineStyles(suggestionGrid, {
        display: "grid", "grid-template-columns": "repeat(4, minmax(0, 1fr))",
        gap: px(PINK_LAYOUT.cardGridGap), width: "100%", height: "100%", "align-items": "stretch",
      });
      suggestionGrid?.querySelectorAll(":scope > div").forEach((cardFrame) => {
        setManagedInlineStyles(cardFrame, { width: "100%", height: "100%", "min-width": "0" });
      });
      suggestions?.querySelectorAll("button").forEach((button) => {
        setManagedInlineStyles(button, { width: "100%", height: "100%", "min-width": "0", "min-height": "0" });
      });
      if (shellMain && composerRail) {
        const railWidth = Math.round(PINK_LAYOUT.composerWidth * layoutScale);
        setManagedInlineStyles(composerRail, {
          position: "relative",
          width: `${railWidth}px`,
          "max-width": `${railWidth}px`,
          left: "auto",
          top: "auto",
          "margin-left": "auto",
          "margin-right": "auto",
          "padding-left": "0",
          "padding-right": "0",
          transform: "none",
          "z-index": "6",
        });
        if (composerRail !== composer) {
          setManagedInlineStyles(composer, { width: `${railWidth}px`, "max-width": "none" });
        }
        setManagedInlineStyles(projectPanel, {
          width: "100%",
          height: px(PINK_LAYOUT.projectHeight),
          "min-height": px(PINK_LAYOUT.projectHeight),
          "margin-top": "0",
          "margin-right": "0",
          "margin-bottom": "0",
          "margin-left": "0",
          top: "0",
          "padding-top": px(PINK_LAYOUT.projectPaddingTop),
          "padding-right": px(PINK_LAYOUT.projectPaddingX),
          "padding-bottom": px(PINK_LAYOUT.projectPaddingBottom),
          "padding-left": px(PINK_LAYOUT.projectPaddingX),
        });
        // Codex 工具栏自身的高度由它自己决定、不随 layoutScale 缩放,所以输入框的高度
        // 不能定成「常数 * scale」—— 那样工具栏下方的空洞会等于 常数*scale - 工具栏高,
        // 窗口越大洞越大(实测 1280 宽时留白 17px,1920 宽时涨到 58px)。
        // 改为按「工具栏实际底边 + 设计稿的 18 单位留白」算,两种窗口尺寸下都成立。
        // 注意 theme.css 里那条 min-height 带 !important,会盖过内联样式,
        // 所以必须把结果写回 --pink-composer-min-height 变量。
        const composerChromeBox = composer?.getBoundingClientRect() ?? null;
        const composerToolbarBottom = composer
          ? [...composer.querySelectorAll("button")]
              .reduce((low, node) => Math.max(low, node.getBoundingClientRect().bottom), 0)
          : 0;
        const composerMinHeight = composerChromeBox && composerToolbarBottom > 0
          ? Math.round((composerToolbarBottom - composerChromeBox.top) +
              (PINK_LAYOUT.composerBottomGap * layoutScale))
          : Math.round(PINK_LAYOUT.composerMinHeight * layoutScale);
        updateManagedInlineStyle(root, "--pink-composer-min-height", `${composerMinHeight}px`);
        // Measure after width and height changes: the new shell can center
        // the editor inside a narrower wrapper and no longer uses the old rail.
        const heroBox = hero.getBoundingClientRect();
        const editorBox = composer.getBoundingClientRect();
        const dx = Math.round(heroBox.left + PINK_LAYOUT.railOffsetX * layoutScale - editorBox.left);
        const dy = Math.round(heroBox.bottom + PINK_LAYOUT.composerTopOffset * layoutScale - editorBox.top);
        updateManagedInlineStyle(composerRail, "transform", `translate(${dx}px, ${dy}px)`);
      }
      if (placeholder) {
        placeholder.dataset.dreamPlaceholderOriginal = placeholder.getAttribute("data-placeholder") || "";
        placeholder.dataset.dreamPlaceholderOriginalPresent = String(placeholder.hasAttribute("data-placeholder"));
        placeholder.dataset.dreamPlaceholderManaged = PINK_PLACEHOLDER;
        placeholder.setAttribute("data-placeholder", PINK_PLACEHOLDER);
      }
    } else {
      delete root.dataset.dreamPinkScale;
    }

    if (!shellMain || !document.body) return;
    shellMain.classList.toggle("dream-home-shell", Boolean(home));
    let chrome = document.getElementById(CHROME_ID);
    if (!chrome || chrome.parentElement !== document.body) {
      chrome?.remove();
      chrome = document.createElement("div");
      chrome.id = CHROME_ID;
      chrome.setAttribute("aria-hidden", "true");
      chrome.innerHTML = `
        <div class="dream-brand"><span class="dream-note">♫</span><span><b>${escapeHtml(theme?.brandTitle || "Quotio Dream Skin")}</b><small>${escapeHtml(theme?.brandSubtitle || "CODEX THEME")} ✦</small></span></div>
        <div class="dream-signature">${escapeHtml(theme?.signature || theme?.name || "Dream ♡")}</div>
        <div class="dream-sparkles"><i></i><i></i><i></i><i></i><i></i><i></i></div>
        <div class="dream-ribbon"><span>♡</span>🎀<span>✦</span></div>
        <div class="dream-polaroid"><span class="dream-polaroid-tape"></span></div>`;
      document.body.appendChild(chrome);
    }
    const brandTitle = chrome.querySelector(".dream-brand b");
    const brandSubtitle = chrome.querySelector(".dream-brand small");
    const signature = chrome.querySelector(".dream-signature");
    const syncText = (node, text) => {
      if (node && node.textContent !== text) node.textContent = text;
    };
    syncText(brandTitle, theme?.brandTitle || "Quotio Dream Skin");
    syncText(brandSubtitle, `${theme?.brandSubtitle || "CODEX THEME"} ✦`);
    syncText(signature, theme?.signature || theme?.name || "Dream ♡");
    const shellBox = shellMain.getBoundingClientRect();
    chrome.style.left = `${Math.round(shellBox.left)}px`;
    chrome.style.top = `${Math.round(shellBox.top)}px`;
    chrome.style.width = `${Math.round(shellBox.width)}px`;
    chrome.style.height = `${Math.round(shellBox.height)}px`;
    chrome.classList.toggle("dream-home-shell", Boolean(home));
    if (theme?.id === "pink-custom" && home && hero) {
      const heroBox = hero.getBoundingClientRect();
      const composerBox = composer?.getBoundingClientRect() || null;
      const brand = chrome.querySelector(".dream-brand");
      const polaroid = chrome.querySelector(".dream-polaroid");
      const scale = Number(root.dataset.dreamPinkScale || 1);
      // 人物越过卡片上沿的那一截必须挂在 chrome 上,不能留在 hero 里:
      // hero 的祖先 `div.[container-type:size]` 是滚动容器(overflow:hidden auto),
      // 顶边就在顶栏下方,会把伸出去的部分裁掉 —— 留在里面最多只能探出
      // (hero.top - 该容器 top) 那么多,实测 45 单位,到不了设计稿的 64。
      // chrome 是皮肤自己的覆盖层,贴着 main 定位、在滚动容器之外,不受这个裁剪。
      const heroPeekNode = document.querySelector(".dream-hero-peek");
      if (heroPeekNode) {
        if (heroPeekNode.parentElement !== chrome) chrome.appendChild(heroPeekNode);
        const peekRise = PINK_LAYOUT.heroPeekRise * scale;
        setManagedInlineStyles(heroPeekNode, {
          position: "absolute",
          left: `${Math.round(heroBox.left - shellBox.left)}px`,
          top: `${Math.round(heroBox.top - shellBox.top - peekRise)}px`,
          width: `${Math.round(heroBox.width)}px`,
          height: `${Math.round(heroBox.height + peekRise)}px`,
        });
      }
      if (polaroid && !polaroid.querySelector(".dream-polaroid-tape")) {
        const tape = document.createElement("span");
        tape.className = "dream-polaroid-tape";
        polaroid.appendChild(tape);
      }
      setManagedInlineStyles(brand, {
        left: `${Math.round(Math.max(18, heroBox.left - shellBox.left - 20))}px`,
        top: "3px",
      });
      setManagedInlineStyles(polaroid, {
        left: composerBox
          ? `${Math.round(composerBox.right - shellBox.left + (PINK_LAYOUT.polaroidComposerGap * scale))}px`
          : `${Math.round(heroBox.right - shellBox.left - (88 * scale))}px`,
        right: "auto",
        top: composerBox
          ? `${Math.round(composerBox.bottom - shellBox.top - ((PINK_LAYOUT.polaroidHeight + PINK_LAYOUT.polaroidBottomInset) * scale))}px`
          : "auto",
        bottom: "auto",
      });
    }
  };

  const cleanup = () => {
    window.__CODEX_DREAM_SKIN_DISABLED__ = true;
    document.documentElement?.classList.remove("codex-dream-skin");
    if (document.documentElement?.dataset.dreamRestoreElectronDark === "true") {
      document.documentElement.classList.add("electron-dark");
      delete document.documentElement.dataset.dreamRestoreElectronDark;
    }
    document.documentElement?.style.removeProperty("--dream-art");
    if (document.documentElement) {
      delete document.documentElement.dataset.dreamTheme;
      delete document.documentElement.dataset.dreamGallery;
      delete document.documentElement.dataset.dreamPinkScale;
      // 配色令牌层留下的变量与属性,同样要还原,否则关掉皮肤后 Codex 还挂着一身主题色。
      for (const key of DS_COLOR_KEYS) {
        document.documentElement.style.removeProperty(`--ds-theme-color-${key}`);
        document.documentElement.style.removeProperty(`--ds-theme-color-${toKebab(key)}`);
      }
      document.documentElement.style.removeProperty("--ds-art-focus-x");
      document.documentElement.style.removeProperty("--ds-art-focus-y");
      delete document.documentElement.dataset.dsAppearance;
      delete document.documentElement.dataset.dsSafeArea;
      delete document.documentElement.dataset.dsTaskMode;
      delete document.documentElement.dataset.dsTokens;
    }
    document.querySelectorAll(`[${DS_PART_ATTR}]`)
      .forEach((node) => node.removeAttribute(DS_PART_ATTR));
    document.querySelectorAll(".dream-home").forEach((node) => node.classList.remove("dream-home"));
    document.querySelectorAll(".dream-home-shell").forEach((node) => node.classList.remove("dream-home-shell"));
    for (const className of MANAGED_CLASSES) {
      document.querySelectorAll(`.${className}`).forEach((node) => node.classList.remove(className));
    }
    document.querySelectorAll("[data-dream-card]").forEach((node) => delete node.dataset.dreamCard);
    document.querySelectorAll(".dream-fallback-frame").forEach((node) => node.remove());
    document.querySelectorAll(".dream-compat-hero").forEach((node) => node.remove());
    document.querySelectorAll(".dream-hero-art").forEach((node) => node.remove());
    document.querySelectorAll(".dream-hero-peek").forEach((node) => node.remove());
    clearManagedInlineStyles();
    restoreManagedText();
    document.getElementById(STYLE_ID)?.remove();
    document.getElementById(CHROME_ID)?.remove();
    const state = window[STATE_KEY];
    state?.observer?.disconnect();
    state?.layoutObserver?.disconnect();
    if (state?.timer) clearInterval(state.timer);
    if (state?.scheduler?.timeout) clearTimeout(state.scheduler.timeout);
    if (state?.layoutScheduler?.frame != null) cancelAnimationFrame(state.layoutScheduler.frame);
    if (state?.resizeHandler) window.removeEventListener("resize", state.resizeHandler);
    if (state?.composerPointerHandler) {
      document.removeEventListener("pointerdown", state.composerPointerHandler, true);
    }
    if (state?.artUrl) URL.revokeObjectURL(state.artUrl);
    delete window[STATE_KEY];
    return true;
  };

  const scheduler = { timeout: null };
  const scheduleEnsure = () => {
    if (scheduler.timeout) clearTimeout(scheduler.timeout);
    scheduler.timeout = setTimeout(() => {
      scheduler.timeout = null;
      ensure();
    }, 180);
  };
  const layoutScheduler = { frame: null };
  const scheduleLayoutEnsure = () => {
    if (layoutScheduler.frame != null) return;
    layoutScheduler.frame = requestAnimationFrame(() => {
      layoutScheduler.frame = null;
      ensure();
    });
  };
  let observedShellMain = null;
  let observedSidebar = null;
  let observedHeader = null;
  const layoutObserver = typeof ResizeObserver === "function"
    ? new ResizeObserver(scheduleLayoutEnsure)
    : null;
  observeLayoutTargets = (shellMain = resolveShellMain()) => {
    if (!layoutObserver) return;
    const sidebar = document.querySelector("aside.app-shell-left-panel");
    const header = shellMain?.querySelector(SHELL_HEADER_SELECTOR) || null;
    if (shellMain === observedShellMain && sidebar === observedSidebar && header === observedHeader) return;
    layoutObserver.disconnect();
    observedShellMain = shellMain;
    observedSidebar = sidebar;
    observedHeader = header;
    if (observedShellMain) layoutObserver.observe(observedShellMain);
    if (observedSidebar) layoutObserver.observe(observedSidebar);
    if (observedHeader) layoutObserver.observe(observedHeader);
  };
  const observer = new MutationObserver(() => {
    observeLayoutTargets();
    scheduleEnsure();
  });
  observer.observe(document.documentElement, { childList: true, subtree: true });
  const timer = setInterval(ensure, 5000);
  const resizeHandler = scheduleLayoutEnsure;
  window.addEventListener("resize", resizeHandler, { passive: true });
  window[STATE_KEY] = {
    mode: "full",
    ensure,
    cleanup,
    observer,
    layoutObserver,
    timer,
    scheduler,
    layoutScheduler,
    resizeHandler,
    composerPointerHandler,
    artUrl,
    theme,
    version: SKIN_VERSION,
  };
  observeLayoutTargets();
  ensure();
  return { installed: true, version: SKIN_VERSION, theme: theme?.id || "dream" };
})(__DREAM_CSS_JSON__, __DREAM_ART_JSON__, __DREAM_THEME_JSON__)
