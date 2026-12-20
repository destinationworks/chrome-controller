import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import http from 'node:http';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { chromium, type Browser } from 'playwright-core';

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const extensionDir = path.join(repoRoot, 'Chrome Extension');

const CHROME_EXECUTABLES = [
  process.env['CHROME_PATH'],
  '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
  '/Applications/Chromium.app/Contents/MacOS/Chromium',
].filter((p): p is string => Boolean(p));

async function launchBrowser(): Promise<Browser> {
  for (const executablePath of CHROME_EXECUTABLES) {
    try {
      await fs.access(executablePath);
      return await chromium.launch({ executablePath, headless: true });
    } catch {
      // Try next
    }
  }
  return await chromium.launch({ channel: 'chrome', headless: true });
}

test('browser: "hide overlay" checkbox and Alt+O completely remove HUD and overlay to unblock website controls', async () => {
  const css = await fs.readFile(path.join(extensionDir, 'content.css'), 'utf8');
  const js = await fs.readFile(path.join(extensionDir, 'content.js'), 'utf8');

  // Start local HTTP server to provide valid origin for sessionStorage and DOM controls
  const server = http.createServer((_req, res) => {
    res.writeHead(200, { 'content-type': 'text/html; charset=utf-8' });
    res.end(`<!DOCTYPE html>
<html>
<head>
  <style>
    /* Website menu button in standard top-right corner */
    #website-menu-btn {
      position: fixed;
      top: 18px;
      right: 18px;
      z-index: 1000;
      padding: 8px 14px;
    }
  </style>
</head>
<body>
  <button id="website-menu-btn">Account Menu</button>
</body>
</html>`);
  });

  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', () => resolve()));
  const port = (server.address() as any).port;
  const url = `http://127.0.0.1:${port}/`;

  try {
    const browser = await launchBrowser();
    try {
      const page = await browser.newPage();
      await page.goto(url);

      const setupPage = async () => {
        await page.addScriptTag({
          content: `
            window.__chromeMessageListeners = [];
            window.__sentRuntimeMessages = [];
            window.chrome = {
              runtime: {
                onMessage: {
                  addListener: (fn) => window.__chromeMessageListeners.push(fn),
                },
                sendMessage: async (msg) => {
                  window.__sentRuntimeMessages.push(msg);
                  return { success: true };
                },
              },
            };
          `,
        });
        await page.addStyleTag({ content: css });
        await page.addScriptTag({ content: js });
      };

      await setupPage();

      const dispatchMessage = async (msg: any) => {
        return await page.evaluate((message) => {
          let lastRes: any = null;
          for (const listener of (window as any).__chromeMessageListeners) {
            listener(message, {}, (res: any) => {
              lastRes = res;
            });
          }
          return lastRes;
        }, msg);
      };

      // 1. Initial tab targeting
      await dispatchMessage({
        action: 'setControllerState',
        selected: true,
        status: 'targeted',
        tab: { tabId: 1, title: 'Test Tab' },
      });

      // Initially, the overlay root and HUD are mounted
      const initialRoot = await page.evaluate(() => {
        const root = document.getElementById('chrome-controller-overlay-root');
        const hud = document.querySelector('.chrome-controller-hud');
        return {
          rootDisplay: root ? window.getComputedStyle(root).display : null,
          hudDisplay: hud ? window.getComputedStyle(hud).display : null,
        };
      });
      assert.equal(initialRoot.rootDisplay, 'block');
      assert.equal(initialRoot.hudDisplay, 'block');

      // 2. Click "Hide overlay" checkbox
      await page.hover('.chrome-controller-hud');
      const hideToggle = await page.$('.chrome-controller-hide-toggle');
      assert.ok(hideToggle, 'hide overlay checkbox must exist');
      await hideToggle.click();

      // Verify that when hidden, the entire overlay root (including HUD) is completely display: none
      // so it never blocks common menu controls on websites
      const hiddenState = await page.evaluate(() => {
        const root = document.getElementById('chrome-controller-overlay-root');
        const hud = document.querySelector('.chrome-controller-hud');
        const frame = document.querySelector('.chrome-controller-frame');
        const websiteMenu = document.getElementById('website-menu-btn');
        const elemAtPoint = document.elementFromPoint(
          websiteMenu!.getBoundingClientRect().left + 5,
          websiteMenu!.getBoundingClientRect().top + 5
        );
        return {
          rootDisplay: root ? window.getComputedStyle(root).display : null,
          hudDisplay: hud ? window.getComputedStyle(hud).display : null,
          frameDisplay: frame ? window.getComputedStyle(frame).display : null,
          rootHasHiddenClass: root ? root.classList.contains('chrome-controller-hidden-overlay') : false,
          topElementAtWebsiteMenu: elemAtPoint ? elemAtPoint.id : null,
        };
      });

      assert.equal(hiddenState.rootHasHiddenClass, true, 'root has hidden class');
      assert.equal(hiddenState.rootDisplay, 'none', 'root must be display: none when hidden');
      assert.equal(hiddenState.hudDisplay, 'none', 'HUD must be display: none so it does not block website controls');
      assert.equal(hiddenState.frameDisplay, 'none', 'frame must be display: none');
      // Decisive check: element at top-right website menu coordinate is the website menu button itself!
      assert.equal(
        hiddenState.topElementAtWebsiteMenu,
        'website-menu-btn',
        'website menu button must receive pointer events without being blocked by overlay'
      );

      // 3. Test unhiding via Alt+O keyboard shortcut
      await page.keyboard.press('Alt+KeyO');

      const unhiddenViaHotkey = await page.evaluate(() => {
        const root = document.getElementById('chrome-controller-overlay-root');
        const hud = document.querySelector('.chrome-controller-hud');
        const toggle = document.querySelector<HTMLInputElement>('.chrome-controller-hide-toggle');
        return {
          rootDisplay: root ? window.getComputedStyle(root).display : null,
          hudDisplay: hud ? window.getComputedStyle(hud).display : null,
          toggleChecked: toggle ? toggle.checked : false,
        };
      });

      assert.equal(unhiddenViaHotkey.rootDisplay, 'block', 'Alt+O restores overlay root');
      assert.equal(unhiddenViaHotkey.hudDisplay, 'block', 'Alt+O restores HUD');
      assert.equal(unhiddenViaHotkey.toggleChecked, false, 'toggle is unchecked after Alt+O unhide');

      // 4. Test re-hiding via Alt+O keyboard shortcut
      await page.keyboard.press('Alt+KeyO');

      const rehiddenViaHotkey = await page.evaluate(() => {
        const root = document.getElementById('chrome-controller-overlay-root');
        return root ? window.getComputedStyle(root).display : null;
      });
      assert.equal(rehiddenViaHotkey, 'none', 'Alt+O re-hides overlay');

      // Unhide again for drag testing
      await page.keyboard.press('Alt+KeyO');

      // 5. Test dragging HUD to move it away from top-right corner
      await page.hover('.chrome-controller-hud');
      await page.waitForFunction(() => {
        const hud = document.querySelector('.chrome-controller-hud');
        return hud ? hud.getBoundingClientRect().width >= 300 : false;
      });
      const statusEl = await page.$('.chrome-controller-status');
      assert.ok(statusEl);
      const initialHudPos = await page.evaluate(() => {
        const hud = document.querySelector('.chrome-controller-hud');
        const rect = hud!.getBoundingClientRect();
        return { left: rect.left, top: rect.top };
      });

      // Perform drag gesture on the status label inside statusRow (expanded, clear of audio button)
      const statusBox = await statusEl.boundingBox();
      assert.ok(statusBox);
      await page.mouse.move(statusBox.x + statusBox.width / 2, statusBox.y + statusBox.height / 2);
      await page.mouse.down();

      // Verify dragging state locks expanded HUD dimensions without CSS transition jitter
      const duringDrag = await page.evaluate(() => {
        const root = document.getElementById('chrome-controller-overlay-root');
        const hud = document.querySelector('.chrome-controller-hud');
        return {
          hasDraggingClass: root ? root.classList.contains('chrome-controller-dragging') : false,
          hudTransition: hud ? window.getComputedStyle(hud).transitionProperty : null,
        };
      });
      assert.equal(duringDrag.hasDraggingClass, true, 'root must have chrome-controller-dragging class during drag');
      assert.equal(duringDrag.hudTransition, 'none', 'HUD CSS transitions must be disabled during drag');

      await page.mouse.move(100, 300);
      await page.mouse.up();

      const draggedHudPos = await page.evaluate(() => {
        const root = document.getElementById('chrome-controller-overlay-root');
        const hud = document.querySelector('.chrome-controller-hud');
        const rect = hud!.getBoundingClientRect();
        return {
          left: rect.left,
          top: rect.top,
          sessionHudPos: sessionStorage.getItem('chrome_controller_hud_pos'),
          sessionHideOverlay: sessionStorage.getItem('chrome_controller_hide_overlay'),
          sentMessages: (window as any).__sentRuntimeMessages as Array<Record<string, unknown>>,
          hasDraggingClass: root ? root.classList.contains('chrome-controller-dragging') : true,
        };
      });

      assert.equal(draggedHudPos.hasDraggingClass, false, 'chrome-controller-dragging class must be removed on mouseup');
      assert.notEqual(draggedHudPos.left, initialHudPos.left, 'HUD position changed after drag');
      assert.ok(draggedHudPos.left < 200, `HUD moved to target x region (got left=${draggedHudPos.left})`);
      assert.equal(draggedHudPos.sessionHudPos, null, 'HUD position must NOT be stored in page sessionStorage');
      assert.equal(draggedHudPos.sessionHideOverlay, null, 'overlay hidden flag must NOT be stored in page sessionStorage');
      assert.ok(
        draggedHudPos.sentMessages.some((m) => m.action === 'setHudPosition' && typeof m.left === 'string' && typeof m.top === 'string'),
        'HUD position must be persisted via chrome.runtime.sendMessage',
      );
      assert.ok(
        draggedHudPos.sentMessages.some((m) => m.action === 'setOverlayHidden'),
        'overlay hidden state must be persisted via chrome.runtime.sendMessage',
      );

      // 6. Test logAction HTML escaping (no DOM XSS when selector/text contains HTML)
      await dispatchMessage({
        action: 'visualizeAction',
        type: 'insertText',
        detail: '<img id="xss-probe" src=x onerror="window.__xss=true">',
        sound: false,
      });
      const xssCheck = await page.evaluate(() => {
        const probe = document.getElementById('xss-probe');
        const detailEl = document.querySelector('.chrome-controller-feed li b');
        return {
          probeExists: Boolean(probe),
          xssTriggered: Boolean((window as any).__xss),
          detailText: detailEl ? detailEl.textContent : null,
        };
      });
      assert.equal(xssCheck.probeExists, false, 'HTML inside logAction detail must not be parsed as DOM nodes');
      assert.equal(xssCheck.xssTriggered, false, 'XSS payload must not execute');
      assert.ok(xssCheck.detailText?.startsWith('<img id="xss-probe"'), 'literal text must be rendered');

      // 7. Test page error capture boundary (ISOLATED world does NOT monkey-patch console.error;
      //    window 'error' and 'unhandledrejection' are captured honestly).
      const consoleErrorPatched = await page.evaluate(() => {
        const fnSource = Function.prototype.toString.call(console.error);
        return fnSource.includes('recordError');
      });
      assert.equal(consoleErrorPatched, false, 'content script must not monkey-patch console.error (ineffective in ISOLATED world)');

      await page.evaluate(() => {
        window.dispatchEvent(new ErrorEvent('error', { message: 'synthetic-window-error', filename: 'test.js', lineno: 10, colno: 2 }));
        const rej = new Event('unhandledrejection') as any;
        rej.reason = new Error('synthetic-rejection');
        window.dispatchEvent(rej);
      });
      const pageErrorsRes = await dispatchMessage({ action: 'getPageErrors' });
      assert.equal(pageErrorsRes.success, true);
      const errorMessages = (pageErrorsRes.errors as Array<{ message: string; type: string }>).map((e) => `${e.type}:${e.message}`);
      assert.ok(errorMessages.some((m) => m.includes('error:synthetic-window-error')), `got: ${JSON.stringify(errorMessages)}`);
      assert.ok(errorMessages.some((m) => m.includes('unhandledrejection:synthetic-rejection')), `got: ${JSON.stringify(errorMessages)}`);
    } finally {
      await browser.close();
    }
  } finally {
    await new Promise((resolve) => server.close(resolve));
  }
});

test('browser: content script protects passwords, handles fixed elements, validates elementId, gates Alt+O, cleans drag on blur, and resists DOM clobbering', async () => {
  const css = await fs.readFile(path.join(extensionDir, 'content.css'), 'utf8');
  const js = await fs.readFile(path.join(extensionDir, 'content.js'), 'utf8');
  const browser = await launchBrowser();
  try {
    const page = await browser.newPage();
    await page.setContent(`<!DOCTYPE html>
<html>
<body>
  <div id="chrome-controller-overlay-root" data-spoof="true">
    <button id="spoof-hidden-btn">Spoof Wrapped Button</button>
  </div>
  <input id="pw" type="password" value="super-secret-pw" />
  <input id="otp" type="text" autocomplete="one-time-code" value="987654" />
  <input id="cc" type="text" autocomplete="billing cc-csc" value="432" />
  <input id="notes" type="text" value="public-note" />
  <button id="fixed-btn" style="position: fixed; bottom: 20px; right: 20px;">Fixed Action</button>
  <button id="hidden-btn" style="display: none;">Hidden</button>
  <button id="vis-hidden-btn" style="visibility: hidden;">VisHidden</button>
  <button id="stale-btn" data-cc-id="999">Stale</button>
</body>
</html>`);
    await page.addScriptTag({
      content: `
        window.__chromeMessageListeners = [];
        window.__sentRuntimeMessages = [];
        window.chrome = {
          runtime: {
            onMessage: { addListener: (fn) => window.__chromeMessageListeners.push(fn) },
            sendMessage: async (msg) => {
              window.__sentRuntimeMessages.push(msg);
              return { success: true, overlayHidden: false, hudPosition: null };
            },
          },
        };
      `,
    });
    await page.addStyleTag({ content: css });
    await page.addScriptTag({ content: js });

    const dispatch = async (msg: Record<string, unknown>) =>
      page.evaluate((message) => {
        let lastRes: any = null;
        for (const listener of (window as any).__chromeMessageListeners) {
          listener(message, {}, (res: any) => { lastRes = res; });
        }
        return lastRes;
      }, msg);

    // 1. Alt+O is ignored when tab is NOT selected
    await page.keyboard.press('Alt+KeyO');
    const unselectedState = await dispatch({ action: 'getOverlayState' });
    assert.equal(unselectedState.overlayHidden, false, 'Alt+O must not toggle on unselected tab');

    // 2. snapshotElements never leaks password / sensitive autocomplete values, includes position:fixed,
    //    excludes display:none & visibility:hidden, clears stale data-cc-id, and ignores page spoof root
    const snap = await dispatch({ action: 'snapshotElements', showOverlay: true });
    assert.equal(snap.success, true);
    const snapJson = JSON.stringify(snap.elements);
    assert.doesNotMatch(snapJson, /super-secret-pw|987654|432/, 'sensitive values must never appear in snapshots');
    assert.match(snapJson, /public-note/, 'non-sensitive input value remains visible');
    assert.match(snapJson, /Fixed Action/, 'position: fixed button must be included');
    assert.match(snapJson, /Spoof Wrapped Button/, 'spoofed overlay root must not hide page controls');
    assert.doesNotMatch(snapJson, /"Hidden"|"VisHidden"/);
    const staleStillPresent = await page.evaluate(() => document.querySelector('#stale-btn')?.getAttribute('data-cc-id'));
    assert.notEqual(staleStillPresent, '999', 'stale data-cc-id must be cleared before re-tagging');

    // 3. clickSelector never leaks password / sensitive value
    const clickPw = await dispatch({ action: 'clickSelector', selector: '#pw' });
    assert.equal(clickPw.success, true);
    assert.equal(clickPw.text, '');
    const clickOtp = await dispatch({ action: 'clickSelector', selector: '#otp' });
    assert.equal(clickOtp.text, '');

    // 4. fillSelector omits raw text from response and HUD log on password input
    const fillPw = await dispatch({ action: 'fillSelector', selector: '#pw', text: 'new-secret-pw' });
    assert.equal(fillPw.success, true);
    assert.equal(fillPw.redacted, true);
    assert.equal(fillPw.text, undefined);
    assert.doesNotMatch(JSON.stringify(fillPw), /new-secret-pw/);

    // 5. visualizeAction masks detail when password input is focused and does NOT force audio unmute
    await page.focus('#pw');
    await dispatch({ action: 'visualizeAction', type: 'insertText', detail: 'leaked-key', sound: true });
    const hudCheck = await page.evaluate(() => {
      const roots = document.querySelectorAll('#chrome-controller-overlay-root');
      const realRoot = Array.from(roots).find((el) => !el.hasAttribute('data-spoof'))!;
      return {
        feedText: realRoot.querySelector('.chrome-controller-feed')?.textContent || '',
        audioBtn: realRoot.querySelector('.chrome-controller-audio-btn')?.textContent || '',
      };
    });
    assert.doesNotMatch(hudCheck.feedText, /new-secret-pw|leaked-key/);
    assert.equal(hudCheck.audioBtn, '🔇', 'sound: true must not force audioMuted to false');

    // 6. Alt+O is ignored when focused in an editable input even when tab IS selected
    await dispatch({ action: 'setControllerState', selected: true, status: 'targeted', tab: { tabId: 1, title: 'T' } });
    await page.focus('#notes');
    await page.keyboard.press('Alt+KeyO');
    assert.equal((await dispatch({ action: 'getOverlayState' })).overlayHidden, false, 'Alt+O must not hijack editable inputs');

    // 7. findElement rejects CSS-injection elementId
    const badId = await dispatch({ action: 'clickSelector', elementId: '1"],#notes,div[x="' });
    assert.equal(badId.success, false);
    assert.match(String(badId.error), /Invalid elementId/);

    // 8. Drag cleanup on window blur
    const realHud = await page.evaluateHandle(() => {
      const roots = document.querySelectorAll('#chrome-controller-overlay-root');
      return Array.from(roots).find((el) => !el.hasAttribute('data-spoof'))!.querySelector('.chrome-controller-hud')!;
    });
    await realHud.asElement()!.hover();
    await page.waitForFunction(() => {
      const realRoot = Array.from(document.querySelectorAll('#chrome-controller-overlay-root')).find((el) => !el.hasAttribute('data-spoof'));
      const hud = realRoot?.querySelector('.chrome-controller-hud');
      return hud ? hud.getBoundingClientRect().width >= 300 : false;
    });
    const box = await page.evaluate(() => {
      const realRoot = Array.from(document.querySelectorAll('#chrome-controller-overlay-root')).find((el) => !el.hasAttribute('data-spoof'))!;
      const el = realRoot.querySelector('.chrome-controller-status')!;
      const r = el.getBoundingClientRect();
      return { x: r.left + r.width / 2, y: r.top + r.height / 2 };
    });
    await page.mouse.move(box.x, box.y);
    await page.mouse.down();
    await page.evaluate(() => window.dispatchEvent(new Event('blur')));
    const draggingAfterBlur = await page.evaluate(() => {
      const realRoot = Array.from(document.querySelectorAll('#chrome-controller-overlay-root')).find((el) => !el.hasAttribute('data-spoof'))!;
      return realRoot.classList.contains('chrome-controller-dragging');
    });
    assert.equal(draggingAfterBlur, false, 'window blur must exit dragging state and clean up listeners');

    // 9. Input switched dynamically from type="text" to el.type = "password" is still redacted
    await page.evaluate(() => {
      const inp = document.createElement('input');
      inp.id = 'dyn-pw';
      inp.setAttribute('type', 'text');
      inp.type = 'password';
      inp.value = 'dyn-secret-999';
      document.body.appendChild(inp);
    });
    const dynSnap = await dispatch({ action: 'snapshotElements', showOverlay: false });
    const dynEntry = (dynSnap.elements as Array<{ selector: string; text: string }>).find((e) => e.selector === 'input#dyn-pw');
    assert.ok(dynEntry, 'dynamic password input should be included in snapshot');
    assert.equal(dynEntry.text, '', 'dynamic password input value must be redacted in snapshotElements');
    const dynFill = await dispatch({ action: 'fillSelector', selector: '#dyn-pw', text: 'dyn-filled-secret' });
    assert.equal(dynFill.success, true);
    assert.equal(dynFill.redacted, true);
    assert.equal('text' in dynFill, false);

    // 10. Sensitive contenteditable element is redacted in snapshotElements
    await page.evaluate(() => {
      const ce = document.createElement('div');
      ce.id = 'otp-ce';
      ce.setAttribute('contenteditable', 'true');
      ce.setAttribute('autocomplete', 'one-time-code');
      ce.innerText = 'SECRET-OTP-482910';
      document.body.appendChild(ce);
    });
    const ceSnap = await dispatch({ action: 'snapshotElements', showOverlay: false });
    const ceEntry = (ceSnap.elements as Array<{ selector: string; text: string }>).find((e) => e.selector === 'div#otp-ce');
    assert.ok(ceEntry, 'sensitive contenteditable element should be listed');
    assert.equal(ceEntry.text, '', 'sensitive contenteditable innerText must be redacted');

    // 11. Shadow DOM inputs prevent Alt+O hijack and mask visualizeAction typing logs
    const shadowCheck = await page.evaluate(() => {
      const host = document.createElement('div');
      host.id = 'shadow-input-host';
      document.body.appendChild(host);
      const sr = host.attachShadow({ mode: 'open' });
      const inp = document.createElement('input');
      inp.type = 'password';
      inp.id = 'shadow-pw';
      sr.appendChild(inp);
      inp.focus();
      const ev = new KeyboardEvent('keydown', { key: 'o', code: 'KeyO', altKey: true, bubbles: true, composed: true, cancelable: true });
      inp.dispatchEvent(ev);
      return { defaultPrevented: ev.defaultPrevented };
    });
    assert.equal(shadowCheck.defaultPrevented, false, 'Alt+O inside open Shadow DOM input must not be hijacked');

    await dispatch({ action: 'visualizeAction', type: 'insertText', detail: 'ShadowLeakXYZ', sound: false });
    const shadowHudText = await page.evaluate(() => {
      const realRoot = Array.from(document.querySelectorAll('#chrome-controller-overlay-root')).find((el) => !el.hasAttribute('data-spoof'))!;
      return realRoot.textContent || '';
    });
    assert.doesNotMatch(shadowHudText, /ShadowLeakXYZ/);
  } finally {
    await browser.close();
  }
});

test('content overlay hydration never overwrites explicit controller state or drag position', async () => {
  const browser = await launchBrowser();
  const cssPath = path.join(extensionDir, 'content.css');
  const jsPath = path.join(extensionDir, 'content.js');
  try {
    const context = await browser.newContext({ viewport: { width: 1280, height: 800 } });
    const page = await context.newPage();
    await page.setContent('<!doctype html><html><body><p>Hydration race test</p></body></html>');
    await page.addStyleTag({ path: cssPath });
    await page.evaluate(`(() => {
      let resolveHydration = null;
      window.__resolveHydration = (v) => resolveHydration?.(v);
      window.__contentListeners = [];
      window.chrome = {
        runtime: {
          onMessage: {
            addListener: (fn) => window.__contentListeners.push(fn),
          },
          sendMessage: (msg) => {
            if (msg.action === 'getOverlayState') {
              return new Promise((resolve) => { resolveHydration = resolve; });
            }
            return Promise.resolve({ success: true });
          },
        },
      };
    })()`);
    await page.addScriptTag({ path: jsPath });
    await page.evaluate(() => {
      const listener = (window as any).__contentListeners[0];
      listener({ action: 'setControllerState', selected: true, overlayHidden: true, reason: 'test' }, {}, () => {});
      listener({ action: 'setOverlayHidden', hidden: true }, {}, () => {});
      // Late stale hydration arrives with overlayHidden: false
      (window as any).__resolveHydration({
        success: true,
        overlayHidden: false,
        hudPosition: { left: '300px', top: '400px' },
      });
    });
    await page.waitForTimeout(25);
    const state = await page.evaluate(() => {
      const root = document.getElementById('chrome-controller-overlay-root');
      const hud = root?.querySelector('.chrome-controller-hud') as HTMLElement | null;
      return {
        hidden: root?.classList.contains('chrome-controller-hidden-overlay') ?? false,
        left: hud?.style.left ?? '',
        top: hud?.style.top ?? '',
      };
    });
    assert.equal(state.hidden, true, 'late stale hydration must not undo explicit overlayHidden: true');
    assert.equal(state.left, '300px', 'unset hudPosition should still hydrate cleanly');
    assert.equal(state.top, '400px');

    // Second page: verify explicit HUD drag before hydration beats stale stored hudPosition.
    const page2 = await context.newPage();
    await page2.setContent('<!doctype html><html><body><p>HUD drag hydration race</p></body></html>');
    await page2.addStyleTag({ path: cssPath });
    await page2.evaluate(`(() => {
      let resolveHydration = null;
      window.__resolveHydration = (v) => resolveHydration?.(v);
      window.__contentListeners = [];
      window.chrome = {
        runtime: {
          onMessage: {
            addListener: (fn) => window.__contentListeners.push(fn),
          },
          sendMessage: (msg) => {
            if (msg.action === 'getOverlayState') {
              return new Promise((resolve) => { resolveHydration = resolve; });
            }
            return Promise.resolve({ success: true });
          },
        },
      };
    })()`);
    await page2.addScriptTag({ path: jsPath });
    await page2.evaluate(() => {
      const listener = (window as any).__contentListeners[0];
      listener({ action: 'setControllerState', selected: true, reason: 'drag-test' }, {}, () => {});
    });
    await page2.hover('.chrome-controller-hud');
    await page2.waitForFunction(() => {
      const hud = document.querySelector('.chrome-controller-hud');
      return hud ? hud.getBoundingClientRect().width >= 300 : false;
    });
    const statusBox = await (await page2.$('.chrome-controller-status'))!.boundingBox();
    assert.ok(statusBox);
    await page2.mouse.move(statusBox.x + statusBox.width / 2, statusBox.y + statusBox.height / 2);
    await page2.mouse.down();
    await page2.mouse.move(120, 180);
    await page2.mouse.up();
    const draggedPos = await page2.evaluate(() => {
      const hud = document.querySelector('.chrome-controller-hud') as HTMLElement;
      return { left: hud.style.left, top: hud.style.top };
    });
    await page2.evaluate(() => {
      (window as any).__resolveHydration({
        success: true,
        overlayHidden: false,
        hudPosition: { left: '700px', top: '600px' },
      });
    });
    await page2.waitForTimeout(25);
    const afterHydratePos = await page2.evaluate(() => {
      const hud = document.querySelector('.chrome-controller-hud') as HTMLElement;
      return { left: hud.style.left, top: hud.style.top };
    });
    assert.deepEqual(afterHydratePos, draggedPos, 'stale hydration must not overwrite dragged HUD position');
  } finally {
    await browser.close();
  }
});
