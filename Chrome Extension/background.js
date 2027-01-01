const NATIVE_HOST_NAME = 'com.dst.chrome_controller';
const CONTROLLED_GROUP_TITLE = 'AI Tool';
const CONTROLLED_GROUP_COLOR = 'cyan';
const RECONNECT_ALARM = 'reconnect';
const RECONNECT_INTERVAL_MIN = 1;
const KEEPALIVE_ALARM = 'keepalive';
const KEEPALIVE_INTERVAL_MIN = 1;
const RELAY_CONFIG_STORAGE_KEY = 'chromeControllerRelayConfig';
const PROTECTED_TAB_GUARDS_STORAGE_KEY = 'chromeControllerProtectedTabGuards';
const PROTECTED_TAB_ALARM_PREFIX = 'protected-tab:';
const PROFILE_ID_STORAGE_KEY = 'chromeControllerProfileId';
const OVERLAY_HIDDEN_STORAGE_KEY = 'chromeControllerOverlayHidden';
const HUD_POSITION_STORAGE_KEY = 'chromeControllerHudPosition';
const PX_VALUE_RE = /^\d{1,5}px$/;
const MAX_GUARD_TTL_SECONDS = 24 * 60 * 60;
const MIN_RELAY_KEY_BYTES = 32;
// No timer started on a caller's input may outlast the host's longest wait for Chrome
// (MAX_CHROME_WAIT_MS in rust/chrome_wait.rs, which must stay equal).
const MAX_TIMER_MS = 120000;
// Must match MAX_BATCH_ACTIONS in rust/constants.rs.
const MAX_BATCH = 50;
const MAX_VIDEO_FPS = 30;
const MAX_VIDEO_DURATION_S = 60;
const MAX_VIDEO_FRAMES = 300;
const MAX_CONSOLE_LOGS = 1000;
const MAX_CONSOLE_LOG_BYTES = 1024 * 1024;
const FATAL_CDP_ERROR_RE = /detached|no tab|cannot access|not attached|target closed|crashed|destroyed|session.*closed/i;
// Privacy-sensitive or destructive CDP methods blocked on top-level sendCommand.
// Must match DISALLOWED_CDP_METHODS in rust/constants.rs.
const DISALLOWED_CDP_METHODS = new Set([
  'Network.getAllCookies',
  'Network.getCookies',
  'Network.setCookie',
  'Network.setCookies',
  'Network.deleteCookies',
  'Network.clearBrowserCookies',
  'Storage.getCookies',
  'Storage.setCookies',
  'Storage.clearCookies',
  'DOM.setFileInputFiles',
  'Browser.close',
  'Browser.crash',
]);

let socket = null;
let sensitiveActionDepth = 0;
// Bumped whenever a guarded action starts. A request that saw another value on
// entry overlapped a guard, even one that has since expired or been released.
let outputLockEpoch = 0;
let protectedTabGuards = new Map();
let protectedTabStateUnavailable = false;
let persistGuardsQueue = Promise.resolve();
let relayConfig = null;
let relayConfigGeneration = 0;
let nativePort = null;
let nativeHandshakeConfirmed = false;
let profileId = null;
let controlledTabId = null;
const controlledTabIds = new Set();
const tabControlGeneration = new Map();
const controlledGroupIdsByWindow = new Map();
const groupQueueByWindow = new Map();
const debuggerQueueByTab = new Map();
const runtimeEnableRefsByTab = new Map();
let overlayHidden = false;
let hudPosition = null;
let overlayHiddenDirty = false;
let hudPositionDirty = false;
const protectedTabGuardsReady = restoreProtectedTabGuards();
const relayConfigReady = restoreRelayConfig();
const profileIdReady = initProfileId();
const overlayPrefsReady = restoreOverlayPrefs();

function validHudPosition(pos) {
  if (!pos || typeof pos !== 'object' || Array.isArray(pos)) return null;
  if (typeof pos.left !== 'string' || typeof pos.top !== 'string') return null;
  if (!PX_VALUE_RE.test(pos.left) || !PX_VALUE_RE.test(pos.top)) return null;
  return { left: pos.left, top: pos.top };
}

async function restoreOverlayPrefs() {
  try {
    const stored = await chrome.storage.session.get([
      OVERLAY_HIDDEN_STORAGE_KEY,
      HUD_POSITION_STORAGE_KEY,
    ]);
    if (!overlayHiddenDirty && typeof stored?.[OVERLAY_HIDDEN_STORAGE_KEY] === 'boolean') {
      overlayHidden = stored[OVERLAY_HIDDEN_STORAGE_KEY];
    }
    const valid = validHudPosition(stored?.[HUD_POSITION_STORAGE_KEY]);
    if (!hudPositionDirty && valid) hudPosition = valid;
  } catch {
    // Overlay preferences are non-security UX state; keep defaults on error.
  }
}

function persistOverlayPrefs() {
  try {
    const payload = { [OVERLAY_HIDDEN_STORAGE_KEY]: overlayHidden };
    if (hudPosition) payload[HUD_POSITION_STORAGE_KEY] = hudPosition;
    const promise = chrome.storage.session.set(payload);
    if (promise && typeof promise.catch === 'function') promise.catch(() => {});
  } catch {
    // Ignore storage errors for non-security UX preferences.
  }
}

function closeWs() {
  const oldSocket = socket;
  socket = null;
  if (oldSocket) {
    oldSocket.onopen = null;
    oldSocket.onmessage = null;
    oldSocket.onclose = null;
    oldSocket.onerror = null;
    try { oldSocket.close(); } catch (_) {}
  }
}

function getNativeState() {
  if (!nativePort) return 'disconnected';
  return nativeHandshakeConfirmed ? 'connected' : 'connecting';
}

function bumpTabControlGeneration(tabId) {
  if (!Number.isSafeInteger(tabId) || tabId <= 0) return;
  tabControlGeneration.set(tabId, (tabControlGeneration.get(tabId) ?? 0) + 1);
}

function assertOutputAllowed(context) {
  if (!context || context.sensitive) return;
  const lock = browserOutputLock(context.epoch);
  if (lock) throw new Error(lock);
}

function generateProfileId() {
  if (typeof globalThis.crypto?.getRandomValues === 'function') {
    const bytes = new Uint8Array(6);
    globalThis.crypto.getRandomValues(bytes);
    return `prof_${Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('')}`;
  }
  const part = () => Math.floor(Math.random() * 0xffffffff).toString(16).padStart(8, '0');
  return `prof_${(part() + part()).slice(0, 12)}`;
}

async function initProfileId() {
  const local = chrome.storage?.local;
  if (local && typeof local.get === 'function') {
    try {
      const stored = await local.get(PROFILE_ID_STORAGE_KEY);
      const candidate = stored?.[PROFILE_ID_STORAGE_KEY];
      if (typeof candidate === 'string' && /^[A-Za-z0-9._-]{1,64}$/.test(candidate)) {
        profileId = candidate;
        return profileId;
      }
      profileId = generateProfileId();
      if (typeof local.set === 'function') {
        await local.set({ [PROFILE_ID_STORAGE_KEY]: profileId });
      }
      return profileId;
    } catch {
      // Fall back to an ephemeral profile ID when storage.local is unavailable.
    }
  }
  profileId = generateProfileId();
  return profileId;
}

function validRelayConfig(value) {
  return Boolean(
    value &&
    Number.isSafeInteger(value.wsPort) &&
    value.wsPort >= 1 &&
    value.wsPort <= 65535 &&
    typeof value.apiKey === 'string' &&
    new TextEncoder().encode(value.apiKey).length >= MIN_RELAY_KEY_BYTES
  );
}

async function restoreRelayConfig() {
  try {
    const stored = await chrome.storage.session.get(RELAY_CONFIG_STORAGE_KEY);
    const candidate = stored[RELAY_CONFIG_STORAGE_KEY];
    relayConfig = validRelayConfig(candidate) ? candidate : null;
    if (candidate && !relayConfig) await chrome.storage.session.remove(RELAY_CONFIG_STORAGE_KEY);
  } catch {
    relayConfig = null;
    console.error('Relay configuration could not be restored; relay fallback remains disabled');
  }
}

async function configureRelay(value) {
  await relayConfigReady;
  const nextConfig = validRelayConfig(value)
    ? {
        instance: typeof value.instance === 'string' ? value.instance : 'default',
        wsPort: value.wsPort,
        apiKey: value.apiKey,
        pid: value.pid,
        startedAt: value.startedAt,
      }
    : null;
  const changed = !relayConfig || !nextConfig ||
    relayConfig.wsPort !== nextConfig.wsPort ||
    relayConfig.apiKey !== nextConfig.apiKey ||
    relayConfig.instance !== nextConfig.instance;

  if (changed) {
    relayConfigGeneration += 1;
    closeWs();
  }

  relayConfig = nextConfig;
  if (!nextConfig) {
    await chrome.storage.session.remove(RELAY_CONFIG_STORAGE_KEY);
    return;
  }
  await chrome.storage.session.set({ [RELAY_CONFIG_STORAGE_KEY]: relayConfig });
}

async function restoreProtectedTabGuards() {
  try {
    const stored = await chrome.storage.session.get(PROTECTED_TAB_GUARDS_STORAGE_KEY);
    const entries = stored[PROTECTED_TAB_GUARDS_STORAGE_KEY];
    const now = Date.now();
    const restored = new Map();
    if (entries && typeof entries === 'object' && !Array.isArray(entries)) {
      for (const [tabIdText, expiresAt] of Object.entries(entries)) {
        const tabId = Number(tabIdText);
        if (Number.isSafeInteger(tabId) && tabId > 0 && Number.isFinite(expiresAt) && expiresAt > now) {
          restored.set(tabId, expiresAt);
        }
      }
    }
    protectedTabGuards = restored;
    protectedTabStateUnavailable = false;
    await persistProtectedTabGuards();
  } catch {
    protectedTabStateUnavailable = true;
    console.error('Protected-tab state could not be restored; browser output remains locked');
  }
}

function persistProtectedTabGuards() {
  const task = persistGuardsQueue
    .catch(() => {})
    .then(async () => {
      const entries = Object.create(null);
      for (const [tabId, expiresAt] of protectedTabGuards) {
        entries[String(tabId)] = expiresAt;
      }
      await chrome.storage.session.set({ [PROTECTED_TAB_GUARDS_STORAGE_KEY]: entries });
    });
  persistGuardsQueue = task;
  return task;
}

function guardTtlSeconds(value) {
  const ttl = value === undefined ? 300 : value;
  if (!Number.isSafeInteger(ttl) || ttl < 1 || ttl > MAX_GUARD_TTL_SECONDS) {
    throw new Error(`Protected-tab TTL must be an integer from 1 to ${MAX_GUARD_TTL_SECONDS} seconds`);
  }
  return ttl;
}

async function reserveProtectedTab(tabIdValue, ttlValue) {
  await protectedTabGuardsReady;
  if (protectedTabStateUnavailable) throw new Error('Protected-tab state is unavailable');
  const tabId = Number(tabIdValue);
  if (!Number.isSafeInteger(tabId) || tabId <= 0) throw new Error('Protected-tab guard requires a valid tabId');
  const ttlSeconds = guardTtlSeconds(ttlValue);
  const priorExpiresAt = protectedTabGuards.get(tabId) ?? 0;
  const reservationExpiresAt = Math.max(
    priorExpiresAt,
    Date.now() + MAX_GUARD_TTL_SECONDS * 1000,
  );
  protectedTabGuards.set(tabId, reservationExpiresAt);
  await persistProtectedTabGuards();
  await chrome.alarms.create(`${PROTECTED_TAB_ALARM_PREFIX}${tabId}`, { when: reservationExpiresAt });
  return { tabId, ttlSeconds, priorExpiresAt, reservationExpiresAt };
}

async function finalizeProtectedTab(reservation) {
  if (!reservation) return;
  await protectedTabGuardsReady;
  if (protectedTabStateUnavailable) throw new Error('Protected-tab state is unavailable');
  if (protectedTabGuards.get(reservation.tabId) !== reservation.reservationExpiresAt) return;
  const expiresAt = Math.max(
    reservation.priorExpiresAt,
    Date.now() + reservation.ttlSeconds * 1000,
  );
  protectedTabGuards.set(reservation.tabId, expiresAt);
  await persistProtectedTabGuards();
  await chrome.alarms.create(`${PROTECTED_TAB_ALARM_PREFIX}${reservation.tabId}`, { when: expiresAt });
}

async function unprotectTab(tabIdValue) {
  await protectedTabGuardsReady;
  const tabId = Number(tabIdValue);
  if (!Number.isSafeInteger(tabId) || tabId <= 0) return;
  protectedTabGuards.delete(tabId);
  await persistProtectedTabGuards();
  await chrome.alarms.clear(`${PROTECTED_TAB_ALARM_PREFIX}${tabId}`);
}

chrome.runtime.onMessage.addListener((request, sender, sendResponse) => {
  if (request.action === 'setOverlayHidden') {
    overlayHiddenDirty = true;
    overlayHidden = Boolean(request.hidden);
    void (async () => {
      await overlayPrefsReady;
      persistOverlayPrefs();
      sendResponse({ success: true, hidden: overlayHidden });
    })();
    return true;
  } else if (request.action === 'setHudPosition') {
    const valid = validHudPosition({ left: request.left, top: request.top });
    if (!valid) {
      sendResponse({ success: false, error: 'Invalid HUD position' });
      return;
    }
    hudPositionDirty = true;
    hudPosition = valid;
    void (async () => {
      await overlayPrefsReady;
      persistOverlayPrefs();
      sendResponse({ success: true, hudPosition });
    })();
    return true;
  } else if (request.action === 'getOverlayState') {
    void (async () => {
      await overlayPrefsReady;
      sendResponse({
        success: true,
        overlayHidden,
        hudPosition,
        controlledTabId,
        controlledTabIds: Array.from(controlledTabIds),
        profileId,
      });
    })();
    return true;
  } else if (request.action === 'getConnectionState') {
    const nativeState = getNativeState();
    sendResponse({
      success: true,
      nativeConnected: nativeState === 'connected',
      nativeState,
      wsConnected: Boolean(socket && socket.readyState === WebSocket.OPEN),
      relayPaired: Boolean(relayConfig),
      extensionId: chrome.runtime.id,
      profileId,
      controlledTabId,
      controlledTabIds: Array.from(controlledTabIds),
    });
  }
});


// ── Native Messaging ─────────────────────────────────────────────────────────

function connectNative() {
  if (nativePort) return;

  try {
    console.log('Connecting to Native Messaging host:', NATIVE_HOST_NAME);
    const connectedPort = chrome.runtime.connectNative(NATIVE_HOST_NAME);
    nativePort = connectedPort;
    nativeHandshakeConfirmed = false;

    connectedPort.onMessage.addListener(async (msg) => {
      if (nativePort !== connectedPort) return;
      nativeHandshakeConfirmed = true;
      try {
        if (msg?.event === 'relayConfig') {
          closeWs();
          await configureRelay(msg.relay);
          return;
        }
        if (msg?.event === 'relayConfigUnavailable') {
          closeWs();
          await configureRelay(null);
          return;
        }
        await handleNativeMessage(msg, connectedPort);
      } catch (e) {
        console.error('Error handling native message:', e);
      }
    });

    connectedPort.onDisconnect.addListener(() => {
      if (nativePort !== connectedPort) return;
      console.log('Native Messaging host disconnected:', chrome.runtime.lastError?.message);
      nativePort = null;
      nativeHandshakeConfirmed = false;
      scheduleReconnect();
      // Fallback to WebSocket if native host is unavailable
      void connectWs();
    });

    try {
      connectedPort.postMessage({ action: 'getRelayConfig' });
    } catch (err) {
      console.warn('Native messaging initial postMessage failed, falling back to WS:', err);
      if (nativePort === connectedPort) {
        nativePort = null;
        nativeHandshakeConfirmed = false;
      }
      scheduleReconnect();
      void connectWs();
      return;
    }

    void profileIdReady.then((resolvedProfileId) => {
      if (nativePort !== connectedPort) return;
      const manifestVersion = typeof chrome.runtime?.getManifest === 'function'
        ? chrome.runtime.getManifest()?.version ?? null
        : null;
      try {
        connectedPort.postMessage({
          action: 'hello',
          profileId: resolvedProfileId,
          extensionId: chrome.runtime?.id ?? null,
          version: manifestVersion,
        });
      } catch (err) {
        console.warn('Native messaging hello failed, falling back to WS:', err);
        if (nativePort === connectedPort) {
          nativePort = null;
          nativeHandshakeConfirmed = false;
          scheduleReconnect();
          void connectWs();
        }
      }
    });
  } catch (err) {
    console.warn('Native messaging connect failed, falling back to WS:', err);
    nativePort = null;
    nativeHandshakeConfirmed = false;
    scheduleReconnect();
    void connectWs();
  }
}

function sendNativeResponse(id, payload, port = nativePort) {
  if (port && port === nativePort && id) {
    try {
      port.postMessage({ id, ...payload });
    } catch (err) {
      console.error('Failed to send native response:', err);
    }
  }
}

async function handleNativeMessage(message, port = nativePort) {
  await protectedTabGuardsReady;
  if (port && port !== nativePort) return;
  if (!message || typeof message !== 'object' || Array.isArray(message)) return;
  const { id, action, ...params } = message;
  const sensitive = params.sensitive === true;
  const recoveryClose = sensitive && action === 'removeTab';
  if (protectedTabStateUnavailable && !recoveryClose) {
    sendNativeResponse(id, { error: 'Browser output is locked because protected-tab state is unavailable' }, port);
    return;
  }
  const epoch = outputLockEpoch;
  // Internal metadata-only admission: never reserve a guard or touch page data.
  // Existing protected tabs may coexist, but a concurrent secret action invalidates
  // admission and must not let a stale completion acknowledge another target.
  if (sensitive && action === 'preflightSecretTarget') {
    try {
      if (!Number.isSafeInteger(params.targetTabId) || params.targetTabId <= 0 || sensitiveActionDepth > 0) {
        throw new Error('Invalid target admission');
      }
      const tab = await chrome.tabs.get(params.targetTabId);
      // A guarded action starting during the await bumps outputLockEpoch, so the epoch
      // check covers it; protected-state loss can flip without a bump, so it is checked too.
      if (tab.id !== params.targetTabId || protectedTabStateUnavailable || epoch !== outputLockEpoch) {
        throw new Error('Stale target admission');
      }
      sendNativeResponse(id, { result: { tabId: tab.id } }, port);
    } catch {
      sendNativeResponse(id, { error: 'Guarded target admission failed' }, port);
    }
    return;
  }
  const entryLock = sensitive ? null : browserOutputLock(epoch);
  if (entryLock) {
    sendNativeResponse(id, { error: entryLock }, port);
    return;
  }
  if (sensitive && !recoveryClose && sensitiveActionDepth > 0) {
    sendNativeResponse(id, { error: 'Sensitive browser action failed; details suppressed' }, port);
    return;
  }
  const tracksSensitiveAction = sensitive && !recoveryClose;
  if (tracksSensitiveAction) {
    sensitiveActionDepth += 1;
    outputLockEpoch += 1;
  }
  let reservation = null;
  try {
    if (sensitive && !recoveryClose && Number.isInteger(Number(params.tabId))) {
      const ttlSeconds = params.guardTtlSeconds ?? params.ttlSeconds ?? 300;
      try {
        reservation = await reserveProtectedTab(params.tabId, ttlSeconds);
      } catch {
        protectedTabStateUnavailable = true;
        throw new Error('Protected-tab reservation failed');
      }
    }
    const result = await executeRequest(action, params, { epoch, sensitive });
    if (reservation) {
      try {
        await finalizeProtectedTab(reservation);
      } catch {
        protectedTabStateUnavailable = true;
        throw new Error('Protected-tab finalization failed');
      }
    }
    const lock = sensitive ? null : browserOutputLock(epoch);
    sendNativeResponse(id, lock ? { error: lock } : { result }, port);
  } catch (err) {
    if (reservation && !protectedTabStateUnavailable) {
      try {
        await finalizeProtectedTab(reservation);
      } catch {
        protectedTabStateUnavailable = true;
      }
    }
    if (sensitive) {
      console.error('Sensitive native action %s failed; details suppressed', action);
      sendNativeResponse(id, { error: 'Sensitive browser action failed; details suppressed' }, port);
    } else {
      console.error('Error executing native action %s:', action, err);
      sendNativeResponse(id, { error: browserOutputLock(epoch) ?? err.toString() }, port);
    }
  } finally {
    if (tracksSensitiveAction) sensitiveActionDepth -= 1;
  }
}

// ── WebSocket Fallback ────────────────────────────────────────────────────────

async function connectWs() {
  await relayConfigReady;
  if (!relayConfig) {
    console.warn('Relay fallback is not paired; waiting for Native Messaging configuration');
    scheduleReconnect();
    return;
  }
  if (socket && (socket.readyState === WebSocket.CONNECTING || socket.readyState === WebSocket.OPEN)) {
    return;
  }
  if (socket) {
    try { socket.onclose = null; socket.close(); } catch (_) {}
  }

  console.log('Attempting paired loopback WebSocket connection');
  const wsUrl = `ws://127.0.0.1:${relayConfig.wsPort}/?key=${encodeURIComponent(relayConfig.apiKey)}`;
  const generation = relayConfigGeneration;
  const candidateSocket = new WebSocket(wsUrl);
  socket = candidateSocket;

  candidateSocket.onopen = () => {
    if (socket !== candidateSocket || generation !== relayConfigGeneration) return;
    console.log('Connected to local WebSocket server');
    // Keep RECONNECT_ALARM active while on WS fallback so we keep probing native host.
    scheduleKeepaliveAlarm();
  };

  candidateSocket.onmessage = async (event) => {
    if (socket !== candidateSocket || generation !== relayConfigGeneration) return;
    try {
      const data = JSON.parse(event.data);
      await handleWsMessage(data, candidateSocket, generation);
    } catch (e) {
      console.error('Error parsing message:', e);
    }
  };

  candidateSocket.onclose = () => {
    if (socket !== candidateSocket || generation !== relayConfigGeneration) return;
    console.log('Disconnected from local WebSocket server');
    socket = null;
    if (!nativePort) scheduleReconnect();
  };

  candidateSocket.onerror = (error) => {
    if (socket !== candidateSocket || generation !== relayConfigGeneration) return;
    console.error('WebSocket error:', error);
    candidateSocket.close();
  };
}

function scheduleReconnect() {
  try {
    chrome.alarms.create(RECONNECT_ALARM, { periodInMinutes: RECONNECT_INTERVAL_MIN });
  } catch (_) {}
}

function scheduleKeepaliveAlarm() {
  try {
    chrome.alarms.create(KEEPALIVE_ALARM, { periodInMinutes: KEEPALIVE_INTERVAL_MIN });
  } catch (_) {}
}

chrome.alarms.onAlarm.addListener(async (alarm) => {
  if (alarm.name === KEEPALIVE_ALARM) {
    scheduleKeepaliveAlarm();
    if (socket && socket.readyState === WebSocket.OPEN) {
      try {
        socket.send(JSON.stringify({ event: 'ping' }));
      } catch (_) {}
    }
  } else if (alarm.name === RECONNECT_ALARM) {
    if (!nativePort) {
      connectNative();
    }
  } else if (alarm.name.startsWith(PROTECTED_TAB_ALARM_PREFIX)) {
    try {
      await protectedTabGuardsReady;
      const tabId = Number(alarm.name.slice(PROTECTED_TAB_ALARM_PREFIX.length));
      if (!Number.isSafeInteger(tabId) || tabId <= 0) return;
      const expiresAt = protectedTabGuards.get(tabId);
      if (!expiresAt) return;
      if (expiresAt > Date.now()) {
        await chrome.alarms.create(alarm.name, { when: expiresAt });
        return;
      }
      await unprotectTab(tabId);
    } catch (err) {
      protectedTabStateUnavailable = true;
      console.error('Failed to process protected-tab alarm; browser output remains locked:', err);
    }
  }
});

function sendSocketResponse(id, payload, targetSocket = socket, generation = relayConfigGeneration) {
  if (
    targetSocket &&
    targetSocket === socket &&
    generation === relayConfigGeneration &&
    targetSocket.readyState === WebSocket.OPEN &&
    id
  ) {
    try {
      targetSocket.send(JSON.stringify({ id, ...payload }));
    } catch (err) {
      console.error('Failed to send WebSocket response:', err);
    }
  }
}

async function sendTabMessage(tabId, message, options = { frameId: 0 }) {
  if (!tabId) return null;
  try {
    return await chrome.tabs.sendMessage(tabId, message, options);
  } catch {
    return null;
  }
}

const REQUIRED_CONTENT_ACTIONS = new Set([
  'clickSelector', 'fillSelector', 'selectOption', 'snapshotElements', 'getPageErrors',
]);

function assertContentActionTarget(action, params) {
  if (REQUIRED_CONTENT_ACTIONS.has(action) &&
      (!Number.isSafeInteger(params.tabId) || params.tabId <= 0)) {
    throw new Error(`Content action ${action} requires a positive integer tabId`);
  }
}

async function sendRequiredTabMessage(tabId, message) {
  const result = await sendTabMessage(tabId, message);
  if (!result || typeof result !== 'object' || Array.isArray(result) || result.success !== true) {
    // Content errors can contain page data. Never forward an unsuccessful payload.
    throw new Error(`Content action ${message.action} failed: no successful content-script acknowledgement`);
  }
  return result;
}

async function getTabInfo(tabId) {
  try {
    const tab = await chrome.tabs.get(tabId);
    return {
      tabId: tab.id,
      title: tab.title || '',
      url: tab.url || '',
      active: tab.active,
      windowId: tab.windowId,
    };
  } catch {
    return { tabId };
  }
}

async function getControlledGroupId(windowId) {
  const cachedGroupId = controlledGroupIdsByWindow.get(windowId);
  if (typeof cachedGroupId === 'number') {
    try {
      const group = await chrome.tabGroups.get(cachedGroupId);
      if (group && group.windowId === windowId) {
        return cachedGroupId;
      }
    } catch {
      controlledGroupIdsByWindow.delete(windowId);
    }
  }

  const groups = await chrome.tabGroups.query({ windowId, title: CONTROLLED_GROUP_TITLE });
  if (groups.length > 0) {
    controlledGroupIdsByWindow.set(windowId, groups[0].id);
    return groups[0].id;
  }

  return null;
}

function lastControlledTabId() {
  let last = null;
  for (const id of controlledTabIds) last = id;
  return last;
}

async function ensureControlledTabGroup(tabId, prefetchedTab = null) {
  let tab = prefetchedTab;
  if (!tab) {
    try {
      tab = await chrome.tabs.get(tabId);
    } catch (err) {
      console.warn('Could not group controlled tab:', err);
      return null;
    }
  }
  if (!tab || tab.windowId == null) return null;

  const windowId = tab.windowId;
  const previous = groupQueueByWindow.get(windowId) || Promise.resolve();
  const task = previous.catch(() => {}).then(async () => {
    try {
      const freshTab = await chrome.tabs.get(tabId);
      if (!freshTab || freshTab.windowId == null) return null;
      const existingGroupId = await getControlledGroupId(freshTab.windowId);
      if (existingGroupId != null && freshTab.groupId === existingGroupId) {
        return existingGroupId;
      }
      const groupId = await chrome.tabs.group(
        existingGroupId == null
          ? { tabIds: tabId }
          : { tabIds: tabId, groupId: existingGroupId }
      );
      controlledGroupIdsByWindow.set(freshTab.windowId, groupId);
      await chrome.tabGroups.update(groupId, {
        title: CONTROLLED_GROUP_TITLE,
        color: CONTROLLED_GROUP_COLOR,
        collapsed: false,
      });
      return groupId;
    } catch (err) {
      console.warn('Could not group controlled tab:', err);
      return null;
    }
  });
  groupQueueByWindow.set(windowId, task);
  try {
    return await task;
  } finally {
    if (groupQueueByWindow.get(windowId) === task) {
      groupQueueByWindow.delete(windowId);
    }
  }
}

async function releaseControlledTab(tabId, reason = 'released') {
  if (!tabId) return { success: true };
  bumpTabControlGeneration(tabId);
  controlledTabIds.delete(tabId);
  if (controlledTabId === tabId) {
    controlledTabId = lastControlledTabId();
  }
  await sendTabMessage(tabId, {
    action: 'setControllerState',
    selected: false,
    status: 'released',
    reason,
    overlayHidden,
  });
  return { success: true, tabId };
}

async function cleanupManagedTabs(options = {}, context = null) {
  if (options.windowId !== undefined && (!Number.isSafeInteger(options.windowId) || options.windowId < 0)) {
    throw new Error(`Invalid windowId: ${options.windowId}`);
  }
  const windowFilter = options.windowId !== undefined ? { windowId: options.windowId } : {};
  const groups = await chrome.tabGroups.query({ title: CONTROLLED_GROUP_TITLE, ...windowFilter });
  assertOutputAllowed(context);
  const groupIds = groups.map((group) => group.id);
  const tabs = groupIds.length > 0
    ? await chrome.tabs.query(windowFilter)
    : [];
  assertOutputAllowed(context);
  const managedTabs = tabs.filter((tab) => groupIds.includes(tab.groupId));
  const tabIds = managedTabs.map((tab) => tab.id).filter((tabId) => typeof tabId === 'number');

  if (options.closeTabs === true && tabIds.length > 0) {
    assertOutputAllowed(context);
    await chrome.tabs.remove(tabIds);
    for (const id of tabIds) {
      bumpTabControlGeneration(id);
      controlledTabIds.delete(id);
    }
    if (tabIds.includes(controlledTabId)) {
      controlledTabId = lastControlledTabId();
    }
  } else {
    await Promise.all(tabIds.map((tabId) => releaseControlledTab(tabId, 'cleanup')));
  }

  return {
    success: true,
    groupCount: groups.length,
    tabCount: tabIds.length,
    closedTabs: options.closeTabs === true ? tabIds : [],
    releasedTabs: options.closeTabs === true ? [] : tabIds,
  };
}

async function setControlledTab(tabId, reason = 'targeted', context = null) {
  if (!Number.isSafeInteger(tabId) || tabId <= 0) return;

  const startGen = tabControlGeneration.get(tabId) ?? 0;
  let tab;
  try {
    tab = await chrome.tabs.get(tabId);
  } catch (err) {
    throw new Error(`Controlled tab ${tabId} is unavailable: ${err?.message || err}`);
  }
  if (!tab || tab.id !== tabId) {
    throw new Error(`Controlled tab ${tabId} was not found`);
  }
  if ((tabControlGeneration.get(tabId) ?? 0) !== startGen) return;
  assertOutputAllowed(context);

  controlledTabIds.add(tabId);
  controlledTabId = tabId;

  await ensureControlledTabGroup(tabId, tab);
  if (!controlledTabIds.has(tabId) || (tabControlGeneration.get(tabId) ?? 0) !== startGen) return;
  assertOutputAllowed(context);
  if (context?.sensitive) return;

  const tabInfo = {
    tabId: tab.id,
    title: tab.title || '',
    url: tab.url || '',
    active: tab.active,
    windowId: tab.windowId,
  };
  await sendTabMessage(tabId, {
    action: 'setControllerState',
    selected: true,
    status: 'targeted',
    reason,
    overlayHidden,
    tab: tabInfo,
  });
}

function enqueueDebuggerOp(tabId, op) {
  const previous = debuggerQueueByTab.get(tabId) || Promise.resolve();
  const task = previous.catch(() => {}).then(op);
  debuggerQueueByTab.set(tabId, task);
  return task.finally(() => {
    if (debuggerQueueByTab.get(tabId) === task) {
      debuggerQueueByTab.delete(tabId);
    }
  });
}

async function ensureDebuggerAttached(tabId, requiredVersion = '1.3') {
  return enqueueDebuggerOp(tabId, async () => {
    try {
      await chrome.debugger.attach({ tabId }, requiredVersion);
    } catch (err) {
      if (!/already attached/i.test(err.toString())) throw err;
    }
  });
}

function visualizeAction(tabId, actionType, detail = '', options = {}) {
  if (!tabId) return;
  return sendTabMessage(tabId, {
    action: 'visualizeAction',
    type: actionType,
    detail,
    sound: options.sound !== false,
  });
}

function mouseEventTypeToVisualType(type) {
  if (type === 'mouseMoved') return 'move';
  if (type === 'mousePressed') return 'press';
  if (type === 'mouseReleased') return 'release';
  return 'action';
}

async function visualizeCdpCommand(tabId, method, commandParams = {}) {
  if (!tabId) return;

  if (method === 'Input.dispatchMouseEvent') {
    await sendTabMessage(tabId, {
      action: 'visualizeAction',
      type: mouseEventTypeToVisualType(commandParams.type),
      x: commandParams.x,
      y: commandParams.y,
      button: commandParams.button,
      detail: commandParams.type,
    });
    return;
  }

  if (method === 'Input.dispatchKeyEvent') {
    await sendTabMessage(tabId, {
      action: 'visualizeAction',
      type: 'typing',
      // Never forward raw key/text characters into the light-DOM HUD.
      detail: commandParams.type || 'key event',
    });
    return;
  }

  if (method === 'Input.insertText') {
    await sendTabMessage(tabId, {
      action: 'visualizeAction',
      type: 'insertText',
      // Never forward raw inserted text into the light-DOM HUD.
      detail: '[redacted]',
    });
  }
}

function sleep(ms) {
  // NaN and negative delays fire at once in browsers; larger ones are capped.
  const delayMs = ms > 0 ? (ms > MAX_TIMER_MS ? MAX_TIMER_MS : ms) : 0;
  return new Promise((resolve) => setTimeout(resolve, delayMs));
}

function createCancellableSleep(ms) {
  const delayMs = ms > 0 ? (ms > MAX_TIMER_MS ? MAX_TIMER_MS : ms) : 0;
  let timerId = null;
  let resolveFn = null;
  const promise = new Promise((resolve) => {
    resolveFn = resolve;
    timerId = setTimeout(() => {
      timerId = null;
      resolve();
    }, delayMs);
  });
  return {
    promise,
    cancel() {
      if (timerId !== null) {
        clearTimeout(timerId);
        timerId = null;
      }
      resolveFn?.();
    },
  };
}

async function sendAnimatedInsertText(tabId, commandParams = {}, context = null) {
  const text = String(commandParams.text || '');
  const delayMs = Math.max(12, Math.min(Number(commandParams.typingDelayMs || 65), 240));
  const rawJitter = commandParams.typingJitterMs === 0 ? 0 : (commandParams.typingJitterMs || 24);
  const jitterMs = Math.max(0, Math.min(Number(rawJitter), 80));
  let lastResult = {};

  for (const char of Array.from(text)) {
    assertOutputAllowed(context);
    lastResult = await chrome.debugger.sendCommand(
      { tabId },
      'Input.insertText',
      { text: char }
    );
    assertOutputAllowed(context);
    if (!context?.sensitive) {
      await visualizeAction(tabId, 'insertText', '•', { sound: commandParams.sound !== false });
      assertOutputAllowed(context);
    }
    await sleep(delayMs + Math.round(Math.random() * jitterMs));
    assertOutputAllowed(context);
    if (char === ' ' || char === '\n' || /[.,!?;:]/.test(char)) {
      await sleep(Math.round(delayMs * 0.65));
      assertOutputAllowed(context);
    }
  }

  return lastResult;
}

function scriptBodyToRuntimeExpression(funcBody) {
  return `(() => { ${funcBody || ''} })()`;
}

const ALLOWED_BATCH_ACTIONS = new Set([
  'createTab',
  'queryTabs',
  'selectTab',
  'removeTab',
  'updateTab',
  'executeScript',
  'clickSelector',
  'fillSelector',
  'selectOption',
  'snapshotElements',
  'getPageErrors',
  'captureScreenshot',
  'captureVideo',
  'releaseTab',
  'ensureDebugger',
  'attachDebugger',
  'detachDebugger',
  'visualizeAction',
  'evaluateOnPage',
  'getConsoleLogs',
  'cleanupManagedTabs',
  'setOverlayHidden',
  'getOverlayState',
  'sendCommand',
]);

// Raw CDP stays out of batches except the input methods chrome_type_text and
// chrome_mouse send. Keep in step with BATCH_CDP_METHODS in rust/constants.rs.
const BATCH_CDP_METHODS = new Set(['Input.insertText', 'Input.dispatchMouseEvent']);

// Same rule as batch_items_of in rust/relay_server.rs and rust/native_host.rs. A body is a batch when its
// action is "batch", or when it names no action and carries actions or
// commands. Its items come from exactly one of those keys, which must hold the
// array. Any other action carrying either key is refused.
function batchItemsOf(action, params) {
  const hasActions = params.actions !== undefined;
  const hasCommands = params.commands !== undefined;
  if (action !== undefined && action !== 'batch') {
    if (hasActions || hasCommands) throw new Error('Only a batch can carry actions or commands');
    return undefined;
  }
  if (!hasActions && !hasCommands) {
    if (action === 'batch') throw new Error('Batch payload must include an actions array');
    return undefined;
  }
  if (hasActions && hasCommands) {
    throw new Error('Batch payload must use either actions or commands, not both');
  }
  const items = hasActions ? params.actions : params.commands;
  if (!Array.isArray(items)) {
    throw new Error('Batch payload must include an actions array');
  }
  if (items.length > MAX_BATCH) {
    throw new Error(`Batch payload exceeds maximum of ${MAX_BATCH} actions (got ${items.length})`);
  }
  return items;
}

async function runBatch(actions, options = {}, context = null) {
  const epoch = context?.epoch ?? outputLockEpoch;
  const sensitive = context?.sensitive === true;
  const batchContext = { epoch, sensitive };
  if (actions.length === 0) {
    throw new Error('Batch payload must include at least one action');
  }
  const mode = options.mode === 'sequential' ? 'sequential' : 'parallel';
  const stopOnError = options.stopOnError !== false;
  const normalized = actions.map((item, index) => {
    if (!item || typeof item !== 'object' || Array.isArray(item) || typeof item.action !== 'string') {
      throw new Error(`Batch item ${index} is missing action`);
    }
    if (item.action === 'batch') {
      throw new Error(`Batch item ${index} cannot be a nested batch`);
    }
    if (!ALLOWED_BATCH_ACTIONS.has(item.action)) {
      throw new Error(`Batch item ${index} specifies disallowed action "${item.action}"`);
    }
    if (item.action === 'sendCommand' && !BATCH_CDP_METHODS.has(item.method)) {
      // Only a string is named: String() throws on some JSON objects.
      const method = typeof item.method === 'string' ? item.method : `<${typeof item.method}>`;
      throw new Error(`Batch item ${index} sends CDP method "${method}", which batches do not allow`);
    }
    const { action, ...params } = item;
    assertContentActionTarget(action, params);
    return { action, params };
  });

  if (mode === 'sequential') {
    const results = [];
    for (let index = 0; index < normalized.length; index += 1) {
      // A guard can appear while an earlier item awaits: the host has stopped
      // tracking a native request once it times out. Stop the whole batch, whatever
      // stopOnError says; its caller gets the lock error only.
      if (!sensitive) {
        const lock = browserOutputLock(epoch);
        if (lock) throw new Error(lock);
      }
      const { action, params } = normalized[index];
      try {
        const result = await executeAction(action, params, batchContext);
        results.push({ index, action, success: true, result });
      } catch (err) {
        if (!sensitive) {
          const lock = browserOutputLock(epoch);
          if (lock) throw new Error(lock);
        }
        results.push({ index, action, success: false, error: err.toString() });
        if (stopOnError) break;
      }
    }
    return { mode, results, success: results.every((item) => item.success) };
  }

  const settled = await Promise.allSettled(
    normalized.map(({ action, params }) => executeAction(action, params, batchContext))
  );
  const results = settled.map((item, index) => ({
    index,
    action: normalized[index].action,
    success: item.status === 'fulfilled',
    ...(item.status === 'fulfilled'
      ? { result: item.value }
      : { error: item.reason?.toString() || String(item.reason) }),
  }));

  return { mode, results, success: results.every((item) => item.success) };
}

// One worker per profile. Claim the entire ordinary request synchronously, including
// later batch items. Never queue input that could run after its caller times out.
const busyTabs = new Map();
const debuggerActions = new Set(['attachDebugger', 'ensureDebugger', 'detachDebugger']);
let cleaningTabs = false;

async function executeRequest(action, params, context) {
  // Protected operations have their own admission, epoch and recovery protocol.
  if (context.sensitive) return executeAction(action, params, context);
  const items = batchItemsOf(action, params) ?? [{ action, tabId: params.tabId }];
  const targets = new Map();
  let cleanup = false;
  for (const item of items) {
    if (item?.action === 'cleanupManagedTabs') cleanup = true;
    // Keep routing, explicit cancellation and shared console listeners available.
    if (!Number.isSafeInteger(item?.tabId) || ['hasTab', 'releaseTab', 'getConsoleLogs'].includes(item.action)) continue;
    // Only debugger lifecycle calls may share their existing per-tab queue.
    const debuggerOnly = debuggerActions.has(item.action) && targets.get(item.tabId) !== false;
    targets.set(item.tabId, debuggerOnly);
  }
  if ((cleanup && (cleaningTabs || busyTabs.size)) || (targets.size && cleaningTabs)) {
    throw new Error('Not started: tab is busy with another request');
  }
  for (const [id, debuggerOnly] of targets) {
    const owner = busyTabs.get(id);
    if (owner && !(debuggerOnly && owner.debuggerOnly)) {
      throw new Error('Not started: tab is busy with another request');
    }
  }
  if (cleanup) cleaningTabs = true;
  for (const [id, debuggerOnly] of targets) {
    const owner = busyTabs.get(id) ?? { debuggerOnly, count: 0 };
    owner.count++;
    busyTabs.set(id, owner);
  }
  try {
    return await executeAction(action, params, context);
  } finally {
    for (const id of targets.keys()) {
      if (--busyTabs.get(id).count === 0) busyTabs.delete(id);
    }
    if (cleanup) cleaningTabs = false;
  }
}

async function executeAction(action, params = {}, context = { epoch: outputLockEpoch, sensitive: false }) {
  assertContentActionTarget(action, params);
  const batchItems = batchItemsOf(action, params);
  if (batchItems) return runBatch(batchItems, params, context);

  let result = null;

  if (action === 'createTab') {
    const createOpts = { url: params.url, active: params.active !== false };
    if (Number.isSafeInteger(params.windowId) && params.windowId >= 0) {
      createOpts.windowId = params.windowId;
    }
    try {
      result = await chrome.tabs.create(createOpts);
    } catch (err) {
      const msg = err?.message || String(err);
      if (/no current window/i.test(msg) && typeof chrome.windows?.create === 'function') {
        const win = await chrome.windows.create({
          url: params.url,
          focused: params.active !== false,
        });
        result = win?.tabs?.[0] || win;
      } else {
        throw err;
      }
    }
    assertOutputAllowed(context);
    if (result?.id) {
      await setControlledTab(result.id, 'createTab', context);
    }
  } else if (action === 'queryTabs') {
    result = await chrome.tabs.query(params.queryInfo || {});
    assertOutputAllowed(context);
  } else if (action === 'hasTab') {
    const tabId = Number(params.tabId);
    if (!Number.isSafeInteger(tabId) || tabId <= 0) {
      result = { exists: false };
    } else {
      try {
        const tab = await chrome.tabs.get(tabId);
        result = tab && tab.id === tabId
          ? { exists: true, tabId: tab.id, windowId: tab.windowId, profileId }
          : { exists: false };
      } catch {
        result = { exists: false };
      }
    }
    assertOutputAllowed(context);
  } else if (action === 'hasWindow') {
    const windowId = params.windowId;
    if (typeof windowId !== 'number' || !Number.isSafeInteger(windowId) || windowId < 0) {
      result = { exists: false };
    } else {
      try {
        const win = await chrome.windows.get(windowId);
        result = win && win.id === windowId
          ? { exists: true }
          : { exists: false };
      } catch {
        result = { exists: false };
      }
    }
    assertOutputAllowed(context);
  } else if (action === 'getProfileSummary') {
    await profileIdReady;
    assertOutputAllowed(context);
    const tabs = await chrome.tabs.query({});
    assertOutputAllowed(context);
    let windows = [];
    if (typeof chrome.windows?.getAll === 'function') {
      try {
        windows = await chrome.windows.getAll({});
      } catch {
        windows = [];
      }
    }
    assertOutputAllowed(context);
    const nonDevWindows = windows.filter((w) => w && w.type !== 'devtools');
    const windowIds = new Set(
      nonDevWindows.map((w) => w.id).filter((id) => typeof id === 'number')
    );
    if (windowIds.size === 0) {
      for (const tab of tabs) {
        if (typeof tab?.windowId === 'number') windowIds.add(tab.windowId);
      }
    }
    const hasFocusedWindow = nonDevWindows.length > 0
      ? nonDevWindows.some((w) => w.focused === true)
      : tabs.some((tab) => tab?.active === true);
    result = {
      profileId,
      extensionId: chrome.runtime?.id ?? null,
      windowCount: windowIds.size,
      hasFocusedWindow,
      tabCount: tabs.length,
      controlledTabIds: Array.from(controlledTabIds),
    };
  } else if (action === 'removeTab') {
    await chrome.tabs.remove(params.tabId);
    bumpTabControlGeneration(params.tabId);
    controlledTabIds.delete(params.tabId);
    if (controlledTabId === params.tabId) {
      controlledTabId = lastControlledTabId();
    }
    result = { success: true };
  } else if (action === 'createWindow') {
    result = await chrome.windows.create({ url: params.url, incognito: params.incognito || false });
    assertOutputAllowed(context);
    if (result.tabs && result.tabs[0]) {
      await setControlledTab(result.tabs[0].id, 'createWindow', context);
    }
  } else if (action === 'updateTab') {
    result = await chrome.tabs.update(params.tabId, { url: params.url, active: params.active });
    assertOutputAllowed(context);
    await setControlledTab(params.tabId || result.id, 'updateTab', context);
  } else if (action === 'executeScript') {
    await setControlledTab(params.tabId, 'executeScript', context);
    assertOutputAllowed(context);
    await ensureDebuggerAttached(params.tabId, params.requiredVersion || '1.3');
    assertOutputAllowed(context);
    result = await chrome.debugger.sendCommand(
      { tabId: params.tabId },
      'Runtime.evaluate',
      {
        expression: scriptBodyToRuntimeExpression(params.funcBody),
        returnByValue: true,
        awaitPromise: true,
      }
    );
  } else if (action === 'clickSelector') {
    await setControlledTab(params.tabId, 'clickSelector', context);
    assertOutputAllowed(context);
    result = await sendRequiredTabMessage(params.tabId, {
      action: 'clickSelector',
      selector: params.selector,
      elementId: params.elementId,
    });
  } else if (action === 'fillSelector') {
    await setControlledTab(params.tabId, 'fillSelector', context);
    assertOutputAllowed(context);
    result = await sendRequiredTabMessage(params.tabId, {
      action: 'fillSelector',
      selector: params.selector,
      elementId: params.elementId,
      text: params.text,
    });
  } else if (action === 'selectOption') {
    await setControlledTab(params.tabId, 'selectOption', context);
    assertOutputAllowed(context);
    result = await sendRequiredTabMessage(params.tabId, {
      action: 'selectOption',
      selector: params.selector,
      elementId: params.elementId,
      value: params.value,
    });
  } else if (action === 'snapshotElements') {
    await setControlledTab(params.tabId, 'snapshotElements', context);
    assertOutputAllowed(context);
    result = await sendRequiredTabMessage(params.tabId, {
      action: 'snapshotElements',
      showOverlay: params.showOverlay !== false,
    });
  } else if (action === 'getPageErrors') {
    result = await sendRequiredTabMessage(params.tabId, { action: 'getPageErrors' });
  } else if (action === 'attachDebugger') {
    await enqueueDebuggerOp(params.tabId, () =>
      chrome.debugger.attach({ tabId: params.tabId }, params.requiredVersion || '1.3')
    );
    assertOutputAllowed(context);
    await setControlledTab(params.tabId, 'attachDebugger', context);
    result = { success: true };
  } else if (action === 'ensureDebugger') {
    await ensureDebuggerAttached(params.tabId, params.requiredVersion || '1.3');
    assertOutputAllowed(context);
    await setControlledTab(params.tabId, 'ensureDebugger', context);
    result = { success: true };
  } else if (action === 'detachDebugger') {
    await enqueueDebuggerOp(params.tabId, () =>
      chrome.debugger.detach({ tabId: params.tabId })
    );
    result = { success: true };
  } else if (action === 'sendCommand') {
    if (typeof params.method !== 'string' || params.method.length === 0) {
      throw new Error('sendCommand requires a non-empty string method');
    }
    if (DISALLOWED_CDP_METHODS.has(params.method)) {
      throw new Error(`CDP method "${params.method}" is not allowed`);
    }
    const commandParams = params.commandParams || {};
    if (params.method === 'Input.insertText' && commandParams.animateTyping === true) {
      result = await sendAnimatedInsertText(params.tabId, commandParams, context);
    } else {
      result = await chrome.debugger.sendCommand(
        { tabId: params.tabId },
        params.method,
        commandParams
      );
    }
    assertOutputAllowed(context);
    await setControlledTab(params.tabId, 'sendCommand', context);
    assertOutputAllowed(context);
    if (!context?.sensitive && !(params.method === 'Input.insertText' && commandParams.animateTyping === true)) {
      await visualizeCdpCommand(params.tabId, params.method, commandParams);
    }
  } else if (action === 'visualizeAction') {
    if (!params.tabId) throw new Error('tabId is required for visual actions');
    await setControlledTab(params.tabId, 'visualizeAction', context);
    assertOutputAllowed(context);
    result = await sendTabMessage(params.tabId, {
      action: 'visualizeAction',
      type: params.type,
      x: params.x,
      y: params.y,
      active: params.active,
      detail: params.detail,
      button: params.button,
    });
  } else if (action === 'selectTab') {
    await setControlledTab(params.tabId, 'selectTab', context);
    assertOutputAllowed(context);
    if (params.activate !== false) {
      result = await chrome.tabs.update(params.tabId, { active: true });
    } else {
      result = await getTabInfo(params.tabId);
    }
  } else if (action === 'releaseTab') {
    result = await releaseControlledTab(params.tabId, params.reason || 'releaseTab');
  } else if (action === 'captureScreenshot' || action === 'screenshot') {
    await setControlledTab(params.tabId, 'captureScreenshot', context);
    assertOutputAllowed(context);
    await ensureDebuggerAttached(params.tabId, params.requiredVersion || '1.3');
    assertOutputAllowed(context);
    const cmdResult = await chrome.debugger.sendCommand(
      { tabId: params.tabId },
      'Page.captureScreenshot',
      params.screenshotOptions || { format: 'png', quality: 100 }
    );
    result = { success: true, data: cmdResult, format: (params.screenshotOptions && params.screenshotOptions.format) || 'png' };
  } else if (action === 'captureVideo') {
    const rawFps = params.fps ?? 5;
    const rawDuration = params.duration ?? 3;
    const format = params.format ?? 'jpeg';
    const rawQuality = params.quality ?? 80;
    const fps = Number(rawFps);
    const duration = Number(rawDuration);
    const quality = Number(rawQuality);
    if (!Number.isFinite(fps) || fps <= 0 || fps > MAX_VIDEO_FPS) {
      throw new Error(`Invalid fps: must be a finite number in (0, ${MAX_VIDEO_FPS}]`);
    }
    if (!Number.isFinite(duration) || duration <= 0 || duration > MAX_VIDEO_DURATION_S) {
      throw new Error(`Invalid duration: must be a finite number in (0, ${MAX_VIDEO_DURATION_S}]`);
    }
    if (format !== 'jpeg' && format !== 'png') {
      throw new Error('Invalid format: must be "jpeg" or "png"');
    }
    if (!Number.isFinite(quality) || quality < 0 || quality > 100) {
      throw new Error('Invalid quality: must be a finite number in [0, 100]');
    }
    const totalFrames = Math.round(duration * fps);
    if (!Number.isFinite(totalFrames) || totalFrames < 1 || totalFrames > MAX_VIDEO_FRAMES) {
      throw new Error(`Invalid captureVideo frame count ${totalFrames}: must be between 1 and ${MAX_VIDEO_FRAMES}`);
    }
    const intervalMs = Math.round(1000 / fps);

    await setControlledTab(params.tabId, 'captureVideo', context);
    assertOutputAllowed(context);
    await ensureDebuggerAttached(params.tabId, params.requiredVersion || '1.3');
    assertOutputAllowed(context);

    const frames = [];
    let abortedReason = null;
    let activeSleep = null;
    const onDetach = (source) => {
      if (source?.tabId === params.tabId) {
        abortedReason = `Debugger detached from tab ${params.tabId}`;
        activeSleep?.cancel();
      }
    };
    const onRemoved = (tabId) => {
      if (tabId === params.tabId) {
        abortedReason = `Tab ${params.tabId} was closed during video capture`;
        activeSleep?.cancel();
      }
    };
    chrome.debugger?.onDetach?.addListener(onDetach);
    chrome.tabs?.onRemoved?.addListener(onRemoved);
    try {
      const screenshotParams = format === 'jpeg' ? { format, quality } : { format };
      for (let i = 0; i < totalFrames; i += 1) {
        assertOutputAllowed(context);
        if (abortedReason) throw new Error(abortedReason);
        let frame;
        try {
          frame = await chrome.debugger.sendCommand(
            { tabId: params.tabId },
            'Page.captureScreenshot',
            screenshotParams
          );
        } catch (err) {
          assertOutputAllowed(context);
          if (abortedReason) throw new Error(abortedReason);
          if (FATAL_CDP_ERROR_RE.test(err?.message || String(err))) throw err;
          frames.push({ index: i, timestamp: Date.now(), error: err.toString() });
          if (i < totalFrames - 1) {
            activeSleep = createCancellableSleep(intervalMs);
            await activeSleep.promise;
            activeSleep = null;
          }
          continue;
        }
        assertOutputAllowed(context);
        if (abortedReason) throw new Error(abortedReason);
        frames.push({ index: i, timestamp: Date.now(), data: frame });
        if (i < totalFrames - 1) {
          activeSleep = createCancellableSleep(intervalMs);
          await activeSleep.promise;
          activeSleep = null;
          assertOutputAllowed(context);
          if (abortedReason) throw new Error(abortedReason);
        }
      }
    } finally {
      activeSleep?.cancel();
      chrome.debugger?.onDetach?.removeListener(onDetach);
      chrome.tabs?.onRemoved?.removeListener(onRemoved);
    }

    result = { frames, count: frames.length, fps, duration, format };
  } else if (action === 'evaluateOnPage') {
    await setControlledTab(params.tabId, 'evaluateOnPage', context);
    assertOutputAllowed(context);
    await ensureDebuggerAttached(params.tabId, params.requiredVersion || '1.3');
    assertOutputAllowed(context);
    result = await chrome.debugger.sendCommand(
      { tabId: params.tabId },
      'Runtime.evaluate',
      {
        expression: params.expression,
        returnByValue: params.returnByValue !== false,
        awaitPromise: params.awaitPromise !== false,
      }
    );
  } else if (action === 'getConsoleLogs') {
    const rawTimeout = params.timeoutMs ?? 2000;
    if (typeof rawTimeout === 'string' && rawTimeout.trim() === '') {
      throw new Error(`Invalid timeoutMs: must be a finite number in [0, ${MAX_TIMER_MS}]`);
    }
    const timeout = Number(rawTimeout);
    if (!Number.isFinite(timeout) || timeout < 0 || timeout > MAX_TIMER_MS) {
      throw new Error(`Invalid timeoutMs: must be a finite number in [0, ${MAX_TIMER_MS}]`);
    }
    await setControlledTab(params.tabId, 'getConsoleLogs', context);
    assertOutputAllowed(context);
    await ensureDebuggerAttached(params.tabId, params.requiredVersion || '1.3');
    assertOutputAllowed(context);

    let runtimeEnabled = false;
    let detachedOrClosed = false;
    let truncated = false;
    const logs = [];
    let totalBytes = 0;
    const encoder = new TextEncoder();
    let settled = false;
    let earlyError = null;
    let activeSleep = null;
    let resolveDone = null;
    let rejectDone = null;
    const onEvent = (source, method, eventParams) => {
      if (!context?.sensitive) {
        const lock = browserOutputLock(context?.epoch);
        if (lock) {
          finish(new Error(lock));
          return;
        }
      }
      if (source?.tabId === params.tabId && method === 'Runtime.consoleAPICalled') {
        if (logs.length >= MAX_CONSOLE_LOGS) {
          truncated = true;
          return;
        }
        const entry = {
          type: eventParams?.type || 'log',
          arguments: (eventParams?.args || []).map((arg) =>
            arg && arg.value !== undefined ? arg.value : (arg?.description ?? '')
          ),
          timestamp: Date.now(),
        };
        let entryBytes = 0;
        try {
          entryBytes = encoder.encode(JSON.stringify(entry)).length;
        } catch {
          entryBytes = MAX_CONSOLE_LOG_BYTES + 1;
        }
        if (totalBytes + entryBytes > MAX_CONSOLE_LOG_BYTES) {
          truncated = true;
          return;
        }
        totalBytes += entryBytes;
        logs.push(entry);
      }
    };
    const onDetach = (source) => {
      if (source?.tabId === params.tabId) {
        detachedOrClosed = true;
        runtimeEnableRefsByTab.delete(params.tabId);
        finish();
      }
    };
    const onRemoved = (tabId) => {
      if (tabId === params.tabId) {
        detachedOrClosed = true;
        runtimeEnableRefsByTab.delete(params.tabId);
        finish();
      }
    };
    const finish = (err) => {
      if (settled) return;
      settled = true;
      activeSleep?.cancel();
      chrome.debugger.onEvent.removeListener(onEvent);
      chrome.debugger?.onDetach?.removeListener(onDetach);
      chrome.tabs?.onRemoved?.removeListener(onRemoved);
      if (err) {
        if (rejectDone) rejectDone(err);
        else earlyError = err;
      } else if (resolveDone) {
        resolveDone(logs);
      }
    };
    let collected;
    // Register listeners BEFORE Runtime.enable so buffered console logs flushed
    // during enable are captured instead of dropped.
    chrome.debugger.onEvent.addListener(onEvent);
    chrome.debugger?.onDetach?.addListener(onDetach);
    chrome.tabs?.onRemoved?.addListener(onRemoved);
    try {
      await enqueueDebuggerOp(params.tabId, async () => {
        await chrome.debugger.sendCommand({ tabId: params.tabId }, 'Runtime.enable');
        if (!detachedOrClosed) {
          runtimeEnabled = true;
          runtimeEnableRefsByTab.set(params.tabId, (runtimeEnableRefsByTab.get(params.tabId) ?? 0) + 1);
        }
      });
      if (earlyError) throw earlyError;
      assertOutputAllowed(context);
      if (detachedOrClosed || settled) {
        collected = logs;
      } else {
        collected = await new Promise((resolve, reject) => {
          resolveDone = resolve;
          rejectDone = reject;
          activeSleep = createCancellableSleep(timeout);
          void activeSleep.promise.then(() => {
            if (settled) return;
            if (!context?.sensitive) {
              const lock = browserOutputLock(context?.epoch);
              if (lock) {
                finish(new Error(lock));
                return;
              }
            }
            finish();
          });
        });
      }
    } finally {
      finish();
      if (runtimeEnabled) {
        await enqueueDebuggerOp(params.tabId, async () => {
          const remaining = Math.max(0, (runtimeEnableRefsByTab.get(params.tabId) ?? 1) - 1);
          if (remaining === 0) {
            runtimeEnableRefsByTab.delete(params.tabId);
            if (!detachedOrClosed && (context?.sensitive || !browserOutputLock(context?.epoch))) {
              try {
                await chrome.debugger.sendCommand({ tabId: params.tabId }, 'Runtime.disable');
              } catch (_) {}
            }
          } else {
            runtimeEnableRefsByTab.set(params.tabId, remaining);
          }
        });
      }
    }
    assertOutputAllowed(context);
    result = truncated
      ? { logs: collected, count: collected.length, truncated: true }
      : { logs: collected, count: collected.length };
  } else if (action === 'cleanupManagedTabs') {
    result = await cleanupManagedTabs(params, context);
  } else if (action === 'setOverlayHidden') {
    overlayHiddenDirty = true;
    overlayHidden = Boolean(params.hidden);
    await overlayPrefsReady;
    persistOverlayPrefs();
    await Promise.all(
      Array.from(controlledTabIds, (id) =>
        sendTabMessage(id, {
          action: 'setOverlayHidden',
          hidden: overlayHidden,
        })
      )
    );
    result = { success: true, hidden: overlayHidden };
  } else if (action === 'getOverlayState') {
    await overlayPrefsReady;
    result = {
      success: true,
      overlayHidden,
      hudPosition,
      controlledTabId,
      controlledTabIds: Array.from(controlledTabIds),
      profileId,
    };
  } else {
    throw new Error(`Unknown action: ${action}`);
  }

  return result;
}

async function handleWsMessage(message, targetSocket = socket, generation = relayConfigGeneration) {
  await protectedTabGuardsReady;
  if (targetSocket !== socket || generation !== relayConfigGeneration) return;
  if (!message || typeof message !== 'object' || Array.isArray(message)) return;
  const { id, action, ...params } = message;
  const epoch = outputLockEpoch;
  const entryLock = browserOutputLock(epoch);
  if (entryLock) {
    sendSocketResponse(id, { error: entryLock }, targetSocket, generation);
    return;
  }
  let payload;
  try {
    payload = { result: await executeRequest(action, params, { epoch, sensitive: false }) };
  } catch (err) {
    console.error('Error executing action %s:', action, err);
    payload = { error: err.toString() };
  }
  const lock = browserOutputLock(epoch);
  sendSocketResponse(id, lock ? { error: lock } : payload, targetSocket, generation);
}

chrome.debugger.onEvent.addListener(async (source, method, params) => {
  const epoch = outputLockEpoch;
  await protectedTabGuardsReady;
  if (browserOutputLock(epoch)) return;
  const eventObj = { event: 'debuggerEvent', source, method, params };
  const port = nativePort;
  if (port) {
    try {
      port.postMessage(eventObj);
    } catch (_) {}
  }
  const targetSocket = socket;
  if (targetSocket && targetSocket.readyState === WebSocket.OPEN) {
    try {
      targetSocket.send(JSON.stringify(eventObj));
    } catch (_) {}
  }
});

chrome.debugger?.onDetach?.addListener((source) => {
  if (source?.tabId !== undefined) {
    runtimeEnableRefsByTab.delete(source.tabId);
  }
});

chrome.tabs.onRemoved.addListener(async (tabId) => {
  bumpTabControlGeneration(tabId);
  controlledTabIds.delete(tabId);
  runtimeEnableRefsByTab.delete(tabId);
  if (controlledTabId === tabId) {
    controlledTabId = lastControlledTabId();
  }
  try { await unprotectTab(tabId); } catch { protectedTabStateUnavailable = true; }
});

function isProtectedTab(tabId) {
  if (!Number.isInteger(Number(tabId))) return false;
  const id = Number(tabId);
  const expiresAt = protectedTabGuards.get(id);
  if (!expiresAt) return false;
  if (expiresAt <= Date.now()) {
    protectedTabGuards.delete(id);
    void persistProtectedTabGuards().catch(() => { protectedTabStateUnavailable = true; });
    return false;
  }
  return true;
}

// Why output of a non-sensitive request that started at `sinceEpoch` is withheld,
// or null when it may flow. Checked on entry, between batch items, and again before
// any result or error is sent: whatever a request read while a guarded action ran
// stays withheld, even after that guard expires or its tab closes.
function browserOutputLock(sinceEpoch) {
  if (protectedTabStateUnavailable) return 'Browser output is locked because protected-tab state is unavailable';
  if (hasActiveProtectedTabs()) return 'Browser output is locked while a protected secret tab is active';
  if (sensitiveActionDepth > 0) return 'Browser output is locked during guarded extraction';
  if (sinceEpoch !== outputLockEpoch) return 'Browser output is locked because a guarded action ran during this request';
  return null;
}

function hasActiveProtectedTabs() {
  for (const tabId of protectedTabGuards.keys()) {
    if (isProtectedTab(tabId)) return true;
  }
  return false;
}

chrome.tabGroups.onRemoved.addListener((group) => {
  if (group.title === CONTROLLED_GROUP_TITLE) {
    controlledGroupIdsByWindow.delete(group.windowId);
  }
});

// Chrome starts this worker with the browser only if it listens to onStartup.
chrome.runtime.onStartup.addListener(() => connectNative());
// Stays set while connected: a worker that dies takes its port along without onDisconnect,
// and without another event only an alarm already set wakes the next one.
scheduleReconnect();
// Try connecting via Native Messaging host first
connectNative();
