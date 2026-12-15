/**
 * Shared batch action and CDP method allowlists.
 *
 * Kept dependency-free so lightweight entrypoints (such as the MCP server)
 * can validate and advertise schemas without loading the WebSocket relay.
 */

export const ALLOWED_BATCH_ACTIONS = new Set([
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

/** Raw CDP stays out of batches except the input methods chrome_type_text and
 *  chrome_mouse send. Keep in step with BATCH_CDP_METHODS in the extension. */
export const BATCH_CDP_METHODS = new Set(['Input.insertText', 'Input.dispatchMouseEvent']);
