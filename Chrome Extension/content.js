const IS_TOP_FRAME = window === window.top;
const ROOT_ID = 'chrome-controller-overlay-root';
const BADGE_CONTAINER_ID = 'chrome-controller-badges-container';
const MAX_FEED_ITEMS = 5;
const TITLE_PREFIX = '🤖 ';
const PX_VALUE_RE = /^\d{1,5}px$/;
const SENSITIVE_AUTOCOMPLETE_TOKENS = new Set([
  'current-password',
  'new-password',
  'one-time-code',
  'cc-number',
  'cc-csc',
  'cc-exp',
  'cc-exp-month',
  'cc-exp-year',
]);
const NON_EDITABLE_INPUT_TYPES = new Set([
  'checkbox',
  'radio',
  'button',
  'submit',
  'reset',
  'image',
  'file',
  'range',
  'color',
]);

// Keep private isolated-world element references so page DOM clobbering
// (e.g., pre-inserting <div id="chrome-controller-overlay-root">) cannot hijack
// or conceal extension nodes.
let overlayRoot = null;
let badgeContainerEl = null;

function validHudPosition(pos) {
  if (!pos || typeof pos !== 'object' || Array.isArray(pos)) return null;
  if (typeof pos.left !== 'string' || typeof pos.top !== 'string') return null;
  if (!PX_VALUE_RE.test(pos.left) || !PX_VALUE_RE.test(pos.top)) return null;
  return { left: pos.left, top: pos.top };
}

function sendExtensionMessage(message) {
  try {
    if (typeof chrome !== 'undefined' && chrome?.runtime?.sendMessage) {
      const result = chrome.runtime.sendMessage(message);
      if (result && typeof result.then === 'function') {
        return result.catch(() => null);
      }
      return Promise.resolve(result ?? null);
    }
  } catch {
    // Ignore messaging errors when context is invalidated
  }
  return Promise.resolve(null);
}

function applyHudPosition(root, pos) {
  const valid = validHudPosition(pos);
  if (!valid || !root) return;
  const hudEl = root.querySelector('.chrome-controller-hud');
  if (!hudEl) return;
  hudEl.style.left = valid.left;
  hudEl.style.top = valid.top;
  hudEl.style.right = 'auto';
  hudEl.style.bottom = 'auto';
}

function setStoredHudPosition(left, top) {
  const valid = validHudPosition({ left, top });
  if (!valid) return;
  hudPositionExplicitlySet = true;
  state.hudPosition = valid;
  void sendExtensionMessage({ action: 'setHudPosition', left: valid.left, top: valid.top });
}

function deepActiveElement(root = document) {
  let active = root?.activeElement || null;
  while (active && active.shadowRoot && active.shadowRoot.activeElement) {
    active = active.shadowRoot.activeElement;
  }
  return active;
}

function isSensitiveInput(el) {
  if (!el || el.nodeType !== 1) return false;
  const tag = String(el.tagName || '').toUpperCase();
  const propType = String(el.type || '').trim().toLowerCase();
  const attrType = String(el.getAttribute?.('type') || '').trim().toLowerCase();
  if (tag === 'INPUT' && (propType === 'password' || attrType === 'password')) return true;
  const autocomplete = String(el.getAttribute?.('autocomplete') || '').trim().toLowerCase();
  if (autocomplete) {
    const tokens = autocomplete.split(/\s+/);
    if (tokens.some((token) => SENSITIVE_AUTOCOMPLETE_TOKENS.has(token))) return true;
  }
  return false;
}

function isEditableTarget(target) {
  if (!target || target.nodeType !== 1) return false;
  const tag = String(target.tagName || '').toUpperCase();
  if (tag === 'TEXTAREA' || tag === 'SELECT') return true;
  if (tag === 'INPUT') {
    const type = String(target.type || target.getAttribute?.('type') || 'text').toLowerCase();
    return !NON_EDITABLE_INPUT_TYPES.has(type);
  }
  if (target.isContentEditable) return true;
  return Boolean(
    target.closest?.('[contenteditable=""], [contenteditable="true"], [contenteditable="plaintext-only"]')
  );
}

const state = {
  cursor: { x: null, y: null },
  selected: false,
  typingTimer: null,
  originalTitle: null,
  originalFavicons: null,
  audioContext: null,
  audioMuted: true,
  lastSoundAt: 0,
  sparkleTimer: null,
  overlayHidden: false,
  hudPosition: null,
};

// ── Continuous Error Logging Ring Buffer ────────────────────────────────────
// NOTE: This content script runs in MV3's ISOLATED world, where monkey-patching
// `console.error` cannot observe page-world console calls. Only `window` error
// and unhandledrejection events cross worlds; use CDP `getConsoleLogs`
// (`Runtime.consoleAPICalled`) to capture page-world console output.
const capturedErrors = [];
const MAX_CAPTURED_ERRORS = 50;

function recordError(type, message, source, lineno, colno, stack) {
  capturedErrors.push({
    type,
    message: String(message || ''),
    source: source || location.href,
    lineno: lineno || 0,
    colno: colno || 0,
    stack: stack ? String(stack).slice(0, 1000) : null,
    timestamp: Date.now(),
  });
  if (capturedErrors.length > MAX_CAPTURED_ERRORS) {
    capturedErrors.shift();
  }
}

if (IS_TOP_FRAME) {
  window.addEventListener('error', (event) => {
    recordError('error', event.message, event.filename, event.lineno, event.colno, event.error?.stack);
  });

  window.addEventListener('unhandledrejection', (event) => {
    recordError('unhandledrejection', event.reason?.message || event.reason, location.href, 0, 0, event.reason?.stack);
  });
}

// ── Helper Utilities ────────────────────────────────────────────────────────
function truncate(value, length) {
  const text = String(value || '');
  return text.length > length ? `${text.slice(0, length - 1)}...` : text;
}

function ensureOverlay() {
  if (overlayRoot && overlayRoot.isConnected) return overlayRoot;

  const root = document.createElement('div');
  root.id = ROOT_ID;
  root.className = 'chrome-controller-overlay-root';
  root.innerHTML = `
    <div class="chrome-controller-frame"></div>
    <div class="chrome-controller-sparkles" aria-hidden="true"></div>
    <div class="chrome-controller-cursor" aria-hidden="true">
      <span class="chrome-controller-cursor-core"></span>
      <span class="chrome-controller-cursor-ring"></span>
    </div>
    <section class="chrome-controller-hud" aria-live="polite">
      <div class="chrome-controller-status-row">
        <span class="chrome-controller-status-dot"></span>
        <span class="chrome-controller-status-glyph" aria-hidden="true">🤖</span>
        <button class="chrome-controller-audio-btn" aria-label="Unmute typing sounds" title="Unmute typing sounds">🔇</button>
        <span class="chrome-controller-status">Controller idle</span>
      </div>
      <div class="chrome-controller-settings">
        <label class="chrome-controller-settings-item" title="Toggle overlay visibility (Alt+O)">
          <input type="checkbox" class="chrome-controller-hide-toggle" />
          <span>Hide overlay</span>
          <kbd class="chrome-controller-kbd">Alt+O</kbd>
        </label>
      </div>
      <div class="chrome-controller-tab">No controlled tab</div>
      <div class="chrome-controller-coords">x -, y -</div>
      <div class="chrome-controller-typing" hidden></div>
      <ol class="chrome-controller-feed"></ol>
    </section>
  `;

  const mount = document.body || document.documentElement;
  mount.appendChild(root);
  overlayRoot = root;

  applyHudPosition(root, state.hudPosition);

  if (state.overlayHidden) {
    root.classList.add('chrome-controller-hidden-overlay');
  }
  wireOverlayControls(root);
  return root;
}

function wireOverlayControls(root) {
  if (root.dataset.chromeControllerControlsWired === 'true') return;
  root.dataset.chromeControllerControlsWired = 'true';

  const hud = root.querySelector('.chrome-controller-hud');
  if (hud) {
    hud.addEventListener('click', (e) => e.stopPropagation());
    hud.addEventListener('mousedown', (e) => e.stopPropagation());
  }

  const statusRow = root.querySelector('.chrome-controller-status-row');
  if (statusRow && hud) {
    statusRow.title = 'Drag to reposition HUD';
    statusRow.addEventListener('mousedown', (e) => {
      if (e.target.closest('button') || e.target.closest('input')) return;
      root.classList.add('chrome-controller-dragging');
      const rect = hud.getBoundingClientRect();
      const startX = e.clientX;
      const startY = e.clientY;
      const startLeft = rect.left;
      const startTop = rect.top;
      hud.style.left = `${Math.round(startLeft)}px`;
      hud.style.top = `${Math.round(startTop)}px`;
      hud.style.right = 'auto';
      hud.style.bottom = 'auto';
      statusRow.style.cursor = 'grabbing';
      e.preventDefault();
      e.stopPropagation();

      const onMouseMove = (moveEvent) => {
        const dx = moveEvent.clientX - startX;
        const dy = moveEvent.clientY - startY;
        const maxLeft = Math.max(0, window.innerWidth - rect.width);
        const maxTop = Math.max(0, window.innerHeight - rect.height);
        const newLeft = Math.max(0, Math.min(maxLeft, startLeft + dx));
        const newTop = Math.max(0, Math.min(maxTop, startTop + dy));
        hud.style.left = `${Math.round(newLeft)}px`;
        hud.style.top = `${Math.round(newTop)}px`;
        hud.style.right = 'auto';
        hud.style.bottom = 'auto';
      };

      const finishDrag = () => {
        root.classList.remove('chrome-controller-dragging');
        statusRow.style.cursor = 'grab';
        window.removeEventListener('mousemove', onMouseMove, true);
        window.removeEventListener('mouseup', onMouseUp, true);
        window.removeEventListener('blur', finishDrag);
      };

      const onMouseUp = () => {
        finishDrag();
        setStoredHudPosition(hud.style.left, hud.style.top);
      };

      window.addEventListener('mousemove', onMouseMove, true);
      window.addEventListener('mouseup', onMouseUp, true);
      window.addEventListener('blur', finishDrag);
    });
  }

  const audioBtn = root.querySelector('.chrome-controller-audio-btn');
  if (audioBtn) {
    audioBtn.addEventListener('click', (e) => {
      e.stopPropagation();
      setAudioMuted(!state.audioMuted);
    });
  }

  const hideToggle = root.querySelector('.chrome-controller-hide-toggle');
  if (hideToggle) {
    hideToggle.checked = Boolean(state.overlayHidden);
    hideToggle.addEventListener('change', (e) => {
      e.stopPropagation();
      setOverlayHidden(e.target.checked);
    });
  }
}

function setRootClass(name, enabled) {
  ensureOverlay().classList.toggle(name, Boolean(enabled));
}

function setStatus(status, detail) {
  const root = ensureOverlay();
  const statusEl = root.querySelector('.chrome-controller-status');
  const label = detail ? `${status} - ${truncate(detail, 36)}` : status;
  statusEl.textContent = label;
  root.dataset.status = status.toLowerCase();
}

function logAction(label, detail) {
  const feed = ensureOverlay().querySelector('.chrome-controller-feed');
  const item = document.createElement('li');
  const labelSpan = document.createElement('span');
  labelSpan.textContent = String(label || '');
  item.appendChild(labelSpan);
  if (detail) {
    const detailBold = document.createElement('b');
    detailBold.textContent = truncate(detail, 42);
    item.appendChild(detailBold);
  }
  feed.prepend(item);
  while (feed.children.length > MAX_FEED_ITEMS) {
    feed.lastElementChild.remove();
  }
}

function updateTab(tab) {
  const tabEl = ensureOverlay().querySelector('.chrome-controller-tab');
  if (!tab) {
    tabEl.textContent = 'No controlled tab';
    return;
  }
  const title = tab.title || tab.url || `Tab ${tab.tabId}`;
  tabEl.textContent = `Tab ${tab.tabId}: ${truncate(title, 54)}`;
  tabEl.title = tab.url || title;
}

function setTitleMarker(enabled) {
  if (enabled) {
    if (state.originalTitle == null) {
      state.originalTitle = document.title.startsWith(TITLE_PREFIX)
        ? document.title.slice(TITLE_PREFIX.length)
        : document.title;
    }
    if (!document.title.startsWith(TITLE_PREFIX)) {
      document.title = `${TITLE_PREFIX}${document.title}`;
    }
    return;
  }

  if (state.originalTitle != null) {
    document.title = state.originalTitle;
    state.originalTitle = null;
  } else if (document.title.startsWith(TITLE_PREFIX)) {
    document.title = document.title.slice(TITLE_PREFIX.length);
  }
}

function updateCursor(x, y, label) {
  if (x == null || y == null) return;
  state.cursor = { x, y };

  const root = ensureOverlay();
  setRootClass('chrome-controller-has-cursor', true);
  const cursor = root.querySelector('.chrome-controller-cursor');
  cursor.style.transform = `translate3d(${x}px, ${y}px, 0)`;

  const coords = root.querySelector('.chrome-controller-coords');
  coords.textContent = `x ${Math.round(x)}, y ${Math.round(y)}`;
  if (label) setStatus(label);
}

function spawnRipple(x, y, kind = 'click') {
  if (state.overlayHidden || x == null || y == null) return;
  const root = ensureOverlay();
  const ripple = document.createElement('div');
  ripple.className = `chrome-controller-ripple chrome-controller-ripple-${kind}`;
  ripple.style.left = `${x}px`;
  ripple.style.top = `${y}px`;
  root.appendChild(ripple);
  setTimeout(() => ripple.remove(), 700);
}

function setAudioMuted(muted) {
  state.audioMuted = muted;
  const btn = ensureOverlay().querySelector('.chrome-controller-audio-btn');
  if (btn) {
    btn.textContent = muted ? '🔇' : '🔊';
    btn.setAttribute('aria-label', muted ? 'Unmute typing sounds' : 'Mute typing sounds');
  }
}

let overlayHiddenExplicitlySet = false;
let hudPositionExplicitlySet = false;

function setOverlayHidden(hidden, options = {}) {
  const persist = options.persist !== false;
  overlayHiddenExplicitlySet = true;
  state.overlayHidden = Boolean(hidden);
  setRootClass('chrome-controller-hidden-overlay', state.overlayHidden);

  if (overlayRoot && overlayRoot.isConnected) {
    const toggle = overlayRoot.querySelector('.chrome-controller-hide-toggle');
    if (toggle && toggle.checked !== state.overlayHidden) {
      toggle.checked = state.overlayHidden;
    }
  }

  if (badgeContainerEl && badgeContainerEl.isConnected) {
    badgeContainerEl.style.display = state.overlayHidden ? 'none' : '';
  }

  if (persist) {
    void sendExtensionMessage({ action: 'setOverlayHidden', hidden: state.overlayHidden });
  }
}

function flashSelectedTab() {
  const root = ensureOverlay();
  root.classList.remove('chrome-controller-flash');
  void root.offsetWidth;
  root.classList.add('chrome-controller-flash');
}

// ── Element Snapshotting & Ref Tagging ─────────────────────────────────────

function snapshotElements(options = {}) {
  const showOverlay = options.showOverlay !== false && !state.overlayHidden;

  // Clear existing extension-owned badge overlay container if present
  if (badgeContainerEl) {
    badgeContainerEl.remove();
    badgeContainerEl = null;
  }

  // Clear stale data-cc-id attributes before re-tagging
  for (const prev of document.querySelectorAll('[data-cc-id]')) {
    prev.removeAttribute('data-cc-id');
  }

  let badgeContainer = null;
  if (showOverlay) {
    badgeContainer = document.createElement('div');
    badgeContainer.id = BADGE_CONTAINER_ID;
    badgeContainer.style.position = 'absolute';
    badgeContainer.style.top = '0';
    badgeContainer.style.left = '0';
    badgeContainer.style.width = '100%';
    badgeContainer.style.height = '100%';
    badgeContainer.style.pointerEvents = 'none';
    badgeContainer.style.zIndex = '2147483640';
    const mount = document.body || document.documentElement;
    mount.appendChild(badgeContainer);
    badgeContainerEl = badgeContainer;
  }

  const selectors = [
    'button', 'a[href]', 'input', 'textarea', 'select', 'summary',
    '[role="button"]', '[role="link"]', '[role="checkbox"]', '[role="menuitem"]',
    '[role="tab"]', '[role="option"]', '[role="switch"]', '[role="combobox"]', '[role="treeitem"]',
    '[onclick]', '[contenteditable="true"]'
  ].join(',');

  const rawElements = Array.from(document.querySelectorAll(selectors));
  const items = [];
  let idCounter = 1;

  for (const el of rawElements) {
    if ((overlayRoot && overlayRoot.contains(el)) || (badgeContainerEl && badgeContainerEl.contains(el))) {
      continue;
    }

    const rect = el.getBoundingClientRect();
    if (rect.width === 0 || rect.height === 0) continue;
    const style = window.getComputedStyle(el);
    if (style.display === 'none' || style.visibility === 'hidden' || style.visibility === 'collapse') {
      continue;
    }

    const id = idCounter++;
    el.setAttribute('data-cc-id', String(id));

    const tag = el.tagName.toUpperCase();
    const type = el.getAttribute('type') || '';
    const sensitive = isSensitiveInput(el);
    const text = (
      (sensitive ? '' : el.innerText) ||
      el.ariaLabel ||
      el.placeholder ||
      (sensitive ? '' : el.value) ||
      el.title ||
      ''
    ).trim().slice(0, 100);

    let selector = tag.toLowerCase();
    if (el.id) {
      selector += `#${CSS.escape(el.id)}`;
    } else if (el.className && typeof el.className === 'string') {
      const cls = el.className.split(/\s+/).filter(Boolean)[0];
      if (cls) selector += `.${CSS.escape(cls)}`;
    }

    items.push({
      id,
      tag,
      type,
      text,
      selector,
      bbox: {
        x: Math.round(rect.left + window.scrollX),
        y: Math.round(rect.top + window.scrollY),
        width: Math.round(rect.width),
        height: Math.round(rect.height),
      },
    });

    if (showOverlay && badgeContainer) {
      const badge = document.createElement('div');
      badge.textContent = String(id);
      badge.style.position = 'absolute';
      badge.style.left = `${rect.left + window.scrollX}px`;
      badge.style.top = `${rect.top + window.scrollY}px`;
      badge.style.background = '#06b6d4';
      badge.style.color = '#0f172a';
      badge.style.fontSize = '11px';
      badge.style.fontWeight = 'bold';
      badge.style.padding = '1px 5px';
      badge.style.borderRadius = '4px';
      badge.style.boxShadow = '0 2px 4px rgba(0,0,0,0.4)';
      badge.style.pointerEvents = 'none';
      badgeContainer.appendChild(badge);
    }
  }

  logAction('Snapshot', `Tagged ${items.length} interactive elements`);
  return { elements: items, count: items.length };
}

function findElement(selector, elementId) {
  if (elementId != null) {
    const idNum = Number(elementId);
    if (!Number.isSafeInteger(idNum) || idNum <= 0) {
      throw new Error(`Invalid elementId: "${String(elementId)}"`);
    }
    const el = document.querySelector(`[data-cc-id="${CSS.escape(String(idNum))}"]`);
    if (el) return el;
  }
  if (typeof selector === 'string' && selector.length > 0) {
    const el = document.querySelector(selector);
    if (el) return el;
  }
  throw new Error(`Element not found for selector="${selector}" elementId="${elementId}"`);
}

function clickSelector(options = {}) {
  const el = findElement(options.selector, options.elementId);
  el.scrollIntoView({ behavior: 'smooth', block: 'center' });
  const rect = el.getBoundingClientRect();
  const cx = rect.left + rect.width / 2;
  const cy = rect.top + rect.height / 2;

  updateCursor(cx, cy, 'Clicking');
  spawnRipple(cx, cy, 'click');

  el.focus();
  el.click();
  const sensitive = isSensitiveInput(el);
  logAction('Click selector', options.selector || `[${options.elementId}]`);
  return { success: true, text: sensitive ? '' : (el.innerText || el.value || '').trim() };
}

function fillSelector(options = {}) {
  const el = findElement(options.selector, options.elementId);
  el.scrollIntoView({ behavior: 'smooth', block: 'center' });
  const rect = el.getBoundingClientRect();

  updateCursor(rect.left + 10, rect.top + rect.height / 2, 'Filling text');

  el.focus();
  const text = options.text || '';
  if ('value' in el) {
    const proto = Object.getPrototypeOf(el);
    const descriptor = Object.getOwnPropertyDescriptor(proto, 'value');
    if (descriptor && descriptor.set) {
      descriptor.set.call(el, text);
    } else {
      el.value = text;
    }
  } else {
    el.textContent = text;
  }

  el.dispatchEvent(new Event('input', { bubbles: true }));
  el.dispatchEvent(new Event('change', { bubbles: true }));

  const sensitive = isSensitiveInput(el);
  logAction('Fill selector', sensitive ? '[redacted]' : text);
  return sensitive ? { success: true, redacted: true } : { success: true, text };
}

function selectOption(options = {}) {
  const el = findElement(options.selector, options.elementId);
  if (el.tagName !== 'SELECT') {
    throw new Error(`Target element is not a <select>, got <${el.tagName}>`);
  }
  el.focus();
  el.value = options.value;
  el.dispatchEvent(new Event('change', { bubbles: true }));
  logAction('Select option', options.value);
  return { success: true, value: options.value };
}

// ── Message Listener ────────────────────────────────────────────────────────

function handleControllerState(request) {
  if (typeof request.overlayHidden === 'boolean') {
    setOverlayHidden(request.overlayHidden, { persist: false });
  }
  state.selected = Boolean(request.selected);
  setRootClass('chrome-controller-selected', state.selected);
  setTitleMarker(state.selected);

  if (state.selected) {
    updateTab(request.tab);
    setStatus(request.status === 'released' ? 'Released' : 'Selected', request.reason);
    logAction('Selected tab', request.reason);
    flashSelectedTab();
  } else {
    setStatus('Released', request.reason);
    logAction('Released tab', request.reason);
  }
}

function handleVisualAction(request) {
  const type = request.type || 'action';

  if (type === 'move') {
    updateCursor(request.x, request.y, 'Moving');
    logAction('Move', `x ${Math.round(request.x)}, y ${Math.round(request.y)}`);
    return;
  }

  if (type === 'press') {
    updateCursor(request.x, request.y, 'Mouse down');
    setRootClass('chrome-controller-pressing', true);
    spawnRipple(request.x, request.y, 'press');
    logAction('Mouse down', request.button || request.detail);
    return;
  }

  if (type === 'release' || type === 'click') {
    updateCursor(request.x, request.y, type === 'click' ? 'Click' : 'Mouse up');
    setRootClass('chrome-controller-pressing', false);
    spawnRipple(request.x, request.y, 'click');
    logAction(type === 'click' ? 'Click' : 'Mouse up', request.button || request.detail);
    return;
  }

  if (type === 'typing' || type === 'insertText') {
    const masked = isSensitiveInput(deepActiveElement());
    logAction(type === 'insertText' ? 'Insert text' : 'Type', masked ? '[redacted]' : request.detail);
    return;
  }

  setStatus('Action', request.detail || type);
  logAction('Action', request.detail || type);
}

if (IS_TOP_FRAME) {
  chrome.runtime.onMessage.addListener((request, sender, sendResponse) => {
    try {
      if (request.action === 'setControllerState') {
        handleControllerState(request);
        sendResponse({ success: true });
      } else if (request.action === 'visualizeAction') {
        handleVisualAction(request);
        sendResponse({ success: true });
      } else if (request.action === 'snapshotElements') {
        const res = snapshotElements(request);
        sendResponse({ success: true, ...res });
      } else if (request.action === 'clickSelector') {
        const res = clickSelector(request);
        sendResponse({ success: true, ...res });
      } else if (request.action === 'fillSelector') {
        const res = fillSelector(request);
        sendResponse({ success: true, ...res });
      } else if (request.action === 'selectOption') {
        const res = selectOption(request);
        sendResponse({ success: true, ...res });
      } else if (request.action === 'getPageErrors') {
        sendResponse({ success: true, errors: capturedErrors, count: capturedErrors.length });
      } else if (request.action === 'setOverlayHidden') {
        setOverlayHidden(Boolean(request.hidden), { persist: false });
        sendResponse({ success: true, hidden: state.overlayHidden });
      } else if (request.action === 'getOverlayState') {
        sendResponse({
          success: true,
          overlayHidden: state.overlayHidden,
          hudPosition: state.hudPosition,
          selected: state.selected,
        });
      } else {
        sendResponse({ success: false, error: `Unknown content action: ${request.action}` });
      }
    } catch (err) {
      sendResponse({ success: false, error: err.toString() });
    }
    return true;
  });
}

// ── Global Keyboard Shortcuts ───────────────────────────────────────────────

let shortcutsWired = false;
function wireKeyboardShortcuts() {
  if (!IS_TOP_FRAME || shortcutsWired) return;
  shortcutsWired = true;
  window.addEventListener(
    'keydown',
    (e) => {
      if (!state.selected) return;
      const composedTarget = typeof e.composedPath === 'function' ? e.composedPath()[0] : null;
      if (isEditableTarget(composedTarget) || isEditableTarget(e.target) || isEditableTarget(deepActiveElement())) return;
      // Alt+O (or Option+O on macOS) toggles overlay visibility on controlled tabs
      if (e.altKey && !e.ctrlKey && !e.metaKey && (e.key === 'o' || e.key === 'O' || e.code === 'KeyO')) {
        e.preventDefault();
        e.stopPropagation();
        setOverlayHidden(!state.overlayHidden);
      }
    },
    true
  );
}

function hydrateOverlayStateFromExtension() {
  if (!IS_TOP_FRAME) return;
  void sendExtensionMessage({ action: 'getOverlayState' }).then((res) => {
    if (!res || typeof res !== 'object' || res.success !== true) return;
    if (!overlayHiddenExplicitlySet && typeof res.overlayHidden === 'boolean') {
      state.overlayHidden = res.overlayHidden;
      if (overlayRoot && overlayRoot.isConnected) {
        setOverlayHidden(res.overlayHidden, { persist: false });
      }
    }
    const validPos = validHudPosition(res.hudPosition);
    if (!hudPositionExplicitlySet && validPos) {
      state.hudPosition = validPos;
      if (overlayRoot && overlayRoot.isConnected) {
        applyHudPosition(overlayRoot, validPos);
      }
    }
  });
}

wireKeyboardShortcuts();
hydrateOverlayStateFromExtension();

