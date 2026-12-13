// Optional browser regression: node tests/pink-home.test.mjs (Playwright + Edge).
// All HTML is local; no app, user profile, or remote debugging port is used.
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { loadPayload, verifySession, removeFromSession, verifyRemovedSession } from "../scripts/injector.mjs";

const { chromium } = createRequire(import.meta.url)("playwright");
const theme = fileURLToPath(new URL("../themes/pink-custom", import.meta.url));
const full = await loadPayload(theme, "full");
const enhanced = await loadPayload(theme, "enhanced");
const browser = await chromium.launch({ channel: "msedge", headless: true });

function home(native) {
  const card = '<div><button><span><span></span></span><span><span>Test</span></span></button></div>';
  return `<!doctype html><style>
    *{box-sizing:border-box}body{margin:0;padding-top:36px;display:flex;height:100vh}
    aside{width:260px}aside>div{width:100%}main{flex:1;min-width:0}
    [role=main]{height:calc(100% - 46px);margin-top:46px;overflow:auto}
    .flow{display:flex;flex-direction:column}.stage{display:flex;justify-content:center}
    .rail{max-width:1088px;margin:auto}.ProseMirror p{margin:0}
    [data-composer-surface-variant]{display:grid}
    [data-composer-layout] button{margin-top:40px;height:30px}
  </style><aside class="app-shell-left-panel"><div></div></aside>
  <main data-app-shell-main-surface><div role="main"><div class="home-banners"></div>
    <div class="flow"><div class="stage">
      <div class="heading" style="display:${native ? "block" : "contents"}">
        <div><div data-feature="game-source"><i data-testid="home-icon"></i></div></div>
        <div><section class="group/home-suggestions"><div><div>${native ? card.repeat(4) : ""}</div></div></section></div>
      </div>
    </div>
    <div class="rail ${native ? "max-w-(--thread-content-max-width)" : ""}">
      <div data-composer-surface-variant><div data-composer-layout>
        <div class="ProseMirror" contenteditable="true"><p data-placeholder="test"><br></p></div>
        <button data-composer-navigation-target="permissions">替我审批</button>
      </div></div>
    </div></div>
  </div></main>`;
}

try {
  const page = await browser.newPage();
  const session = { evaluate: (expr) => page.evaluate(expr) };
  for (const native of [false, true]) {
    await page.setContent(home(native));
    await page.evaluate(full);
    for (const [width, height] of [[2560, 1392], [1440, 900], [1100, 820]]) {
      await page.setViewportSize({ width, height });
      await page.evaluate(() => window.__CODEX_DREAM_SKIN_STATE__.ensure());
      const result = await verifySession(session, "full");
      if (!result.pass) console.error(JSON.stringify({ ...result, glyphAlignment: result.glyphAlignment[0] }));
      assert.equal(result.pass, true);
      assert.equal(result.cards.length, 4);
      assert.equal(await page.locator(".dream-compat-hero").count(), native ? 0 : 1);
      console.log(native ? "native" : "empty", width, result.hero.width, result.composer.width,
        result.polaroidComposerGap, result.composerToolbarBottomGap, "PASS");
    }
    if (!native) {
      await page.locator(".dream-suggestion-card").first().click({ timeout: 2000 });
      assert.equal(await page.locator(".ProseMirror").textContent(), "探索并理解代码");
      await page.locator(".dream-suggestion-card").last().click({ timeout: 2000 });
      assert.equal(await page.locator(".ProseMirror").textContent(), "探索并理解代码");
    }
    await page.evaluate(enhanced);
    assert.equal((await verifySession(session, "enhanced")).pass, true);
    assert.equal(await page.locator(".dream-compat-hero, .dream-hero-art, [data-dream-pink-inline]").count(), 0);
    assert.equal(await page.locator(".heading").evaluate((node) => node.style.display), native ? "block" : "contents");
    await removeFromSession(session);
    assert.equal(await verifyRemovedSession(session), true);
  }
} finally {
  await browser.close();
}
