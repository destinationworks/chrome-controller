# 2027-01-02 — The extension stays asleep after Chrome restarts, and after its worker dies while connected

- **Status:** Partial. Two causes are proven and repaired in 1.4.2. Two other symptoms are only partly explained.
- **Task/context:** Find out why Chrome Controller loses its connection so often that the owner has to open a page or switch the extension off and on.
- **Unexpected observation or failure:** `No native host is running` for minutes or hours while Chrome was open, and separately `Native host is healthy but Chrome did not answer`.
- **Evidence:** Session transcripts, macOS unified log (process start and exit of Chrome, WindowServer pings) and a separate Chrome for Testing 155 with its own profile, socket and key store.
  - 2026-12-26: Chrome quit at 05:46:16 and was opened without a page at 06:38:42. No host for 80 s. A page opened at 06:40:01 brought the host up within 7 s.
  - 2026-12-27: Chrome started at 07:15:04 after a forced kill, host up only at about 07:25. The Mac restarted at 10:31, Chrome started at 10:34:33, and there was still no host at 16:47. A page brought it back before 16:54.
  - Separate Chrome, extension installed as a packed CRX, restarted with a blank tab: no host for 62 s, none after a `chrome://` page, host up 1.9 s after an https page.
  - Separate Chrome, worker stopped or its renderer killed while connected: host gone at once, not back in 75 s, back about 1 s after an https page.
  - Separate Chrome, only the host killed: reconnected by itself after 71 s. Extension switched off and on: host up in 0.9 s. Extension updated: host up by itself.
- **Approaches tried:**
  - **Attempt:** Install the unpacked extension through CDP `Extensions.loadUnpacked` and restart Chrome.
    - **Outcome:** Did not work
    - **Why:** That install is not stored in the profile. The restarted Chrome had no extension at all, which looks exactly like the fault. Always confirm that a page wakes the host after the "no host" reading.
  - **Attempt:** Install a packed CRX through `<profile>/External Extensions/<id>.json` and enable it with `chrome.management.setEnabled` from `chrome://extensions`.
    - **Outcome:** Worked
    - **Why:** It survives restarts and behaves like a store install.
  - **Attempt:** Reproduce the 8 s silence with lowest-priority CPU load.
    - **Outcome:** Partial
    - **Why:** With the extension process at priority 4, as in the owner's Chrome, answers through the extension slowed from 28 ms to 73 ms (median) and from 37 ms to 377 ms (worst), while the host's own answers did not change. The real 8 s limit was not reached; that needs the load of 130 to 430 seen in most of those outages.
- **Root cause:**
  1. `background.js` had no `chrome.runtime.onStartup` listener. Chrome starts an installed extension's worker only for an event it listens to, so after a Chrome start without an http(s) page (whose content script sends a message) it slept until some other event it listens to, such as a closed tab.
  2. The worker cleared its `reconnect` alarm once the host answered. If the worker then died, its port died with it, `onDisconnect` never ran, and no alarm was left to wake the next worker.
  3. Silence of a live host has more than one cause. Chrome itself was frozen on 2026-12-27 (WindowServer reported the browser process as unresponsive from 04:40 until it was killed at 07:15); why it froze is unknown. Most other cases coincide with an overloaded Mac.
  4. The health advice named the extension toggle first, so people were asked for it even when a page or a short wait was enough.
- **Resolution:** The worker registers `chrome.runtime.onStartup`, sets the `reconnect` alarm at every start and never clears it, and the health advice names the toggle last. Two existing tests changed: one expected the alarm to be cleared after the handshake, one expected no alarm at all. A page does not help while the worker is alive without a host (only the host died): then the alarm reconnects within about a minute, so the advice says to wait as well.
- **Verification:** In the separate Chrome the repaired extension connected 2 s after a start without a page, and 58 s after its worker was stopped. The new tests fail without the repair and pass with it.
- **Prevention/follow-up:** Tests `a Chrome start with no web page open wakes the worker and connects it once`, `a worker that dies while connected leaves an alarm that reconnects the next one`, `a worker that dies before the host answers also leaves the reconnect alarm`, `health_advice_offers_the_cheap_remedy_before_the_extension_toggle`. Open: the cause of the Chrome freeze; the wedged host of 2026-12-27 09:20 (runnable, 0 % CPU, load 167); whether a worker death has happened in the owner's Chrome, since nothing logs it.
- **Reusable learning:** A Manifest V3 worker that must be running needs its own wake-up sources: `runtime.onStartup` for a browser start, and a repeating alarm that stays set while the connection is healthy. Cleanup in `onDisconnect` does not cover the worker's own death.
- **References:** `Chrome Extension/background.js`, `rust/mcp.rs`, `src/extension-background.test.ts`, `tests/mcp_tests.rs`, `docs/leanings/2026-09-23-wedged-native-host-swallows-sigterm-and-needs-external-liveness-probe.md`
