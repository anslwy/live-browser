<script lang="ts">
  import { onMount, onDestroy } from 'svelte';
  import Icon from './Icon.svelte';
  import { readViewportFrames, pullViewportFrames } from './viewport-stream';
  import { InputQueue, type InputEvent } from './input-queue';

  type Handover = { active: boolean; message: string; claimed?: boolean; requested_at?: string };
  type Cursor = { x: number; y: number; kind: string; by?: string; at: number };
  type Viewport = { width: number; height: number; dpr?: number; mobile?: boolean };
  type Status = { ok: boolean; url: string; title: string; handover: Handover; zoom?: number; viewport?: Viewport; cursor?: Cursor; locked?: boolean };
  type SnapOpt = { value: string; text: string; selected: boolean };
  type SnapEl = { ref: number; tag: string; type: string; name: string; href: string; placeholder: string; value: string; options?: SnapOpt[] };
  type LogEntry = { at: string; action: string; detail: string };

  let status: Status | null = null;
  let connected = false;
  let shotUrl = '/api/screenshot';
  // Hash of the frame currently shown. Sent as `?have=` so the server can
  // reply `304 Not Modified` (headers only) instead of re-sending the JPEG.
  let lastShotHash: string | null = null;
  let openUrl = '';
  // Address-bar browse history (typed navigations), persisted in localStorage.
  const HIST_KEY = 'lb-history';
  const HIST_MAX = 100;
  function loadHistory(): string[] {
    try {
      const raw = localStorage.getItem(HIST_KEY);
      if (!raw) return [];
      const arr = JSON.parse(raw);
      if (Array.isArray(arr)) return arr.filter((x) => typeof x === 'string').slice(0, HIST_MAX);
    } catch {}
    return [];
  }
  let history: string[] = typeof localStorage !== 'undefined' ? loadHistory() : [];
  let histOpen = false;
  let histActive = -1;
  function saveHistory() {
    try {
      localStorage.setItem(HIST_KEY, JSON.stringify(history.slice(0, HIST_MAX)));
    } catch {}
  }
  function pushHistory(url: string) {
    const u = url.trim();
    if (!u) return;
    history = [u, ...history.filter((h) => h !== u)].slice(0, HIST_MAX);
    saveHistory();
  }
  function deleteHistoryItem(url: string) {
    history = history.filter((h) => h !== url);
    saveHistory();
    histActive = -1;
  }
  // Dropdown suggestions: substring match on the current input (most recent
  // first); empty input shows the most recent entries.
  $: histItems = (() => {
    const q = openUrl.trim().toLowerCase();
    const list = q ? history.filter((h) => h.toLowerCase().includes(q)) : history;
    return list.slice(0, 8);
  })();
  async function pickHistory(url: string) {
    openUrl = url;
    histOpen = false;
    histActive = -1;
    await doOpen();
  }
  let snapshot: SnapEl[] = [];
  let snapHint = '';
  let snapLoading = false;
  let log: LogEntry[] = [];
  let busy = '';
  let error = '';
  let viewW = 0; // viewport CSS width, for mapping screenshot clicks → page coords
  let viewH = 0;
  let typingRef: number | null = null;
  let typeText = '';
  let typeErr = '';
  let keysOn = true;
  // Low data: smaller, slower frames for slow links (per browser, opt-in).
  let lowData = false;
  try { lowData = localStorage.getItem('lb-low-data') === '1'; } catch {}
  function setLowData(on: boolean) {
    lowData = on;
    try { on ? localStorage.setItem('lb-low-data', '1') : localStorage.removeItem('lb-low-data'); } catch {}
    lastShotHash = null;
  }
  // Keys and wheel go out as ordered batches; clicks/drags are barriers.
  const input = new InputQueue({
    async batch(tab, events) {
      const r = await apiFetch('/api/input-batch', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ tab, events })
      });
      // Older daemons answer without JSON (unknown route): nothing ran.
      if (!(r.headers.get('content-type') ?? '').includes('application/json')) return 'unsupported';
      return 'ok';
    },
    async single(tab, event) {
      const { type, ...fields } = event;
      await apiFetch(type === 'key' ? '/api/key' : '/api/wheel', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ ...fields, tab })
      });
    },
    sent(events) { afterInput(events); }
  });
  let clipMsg = '';
  let clipBusy = '';

  // Optional daemon passcode (set via `lb web --passcode` / LB_PASSCODE).
  // Persisted locally so a reload doesn't lock the UI out again.
  let passcode: string =
    typeof localStorage !== 'undefined' ? localStorage.getItem('lb-passcode') ?? '' : '';
  let needAuth = false;
  let authInput = '';
  let authErr = '';

  function authHeaders(): Record<string, string> {
    // `x-lb-client: ui` marks the user's own clicks/keys: the server's user
    // lock blocks agents but never this UI.
    const h: Record<string, string> = { 'x-lb-client': 'ui' };
    if (passcode) h['x-lb-passcode'] = passcode;
    return h;
  }

  function screenshotFetchUrl(): string {
    // No `t=` cache-buster: the server replies `304` when `have` matches,
    // so identical frames cost a tiny header instead of ~47kB of JPEG.
    const params = new URLSearchParams();
    if (passcode) params.set('passcode', passcode);
    if (viewId != null) params.set('tab', String(viewId));
    if (lastShotHash) params.set('have', lastShotHash);
    if (lowData) params.set('low', 'true');
    const qs = params.toString();
    return qs ? `/api/screenshot?${qs}` : '/api/screenshot';
  }

  async function apiFetch(url: string, opts: RequestInit = {}): Promise<Response> {
    const headers = { ...(opts.headers as Record<string, string> | undefined), ...authHeaders() };
    const r = await fetch(url, { ...opts, headers });
    if (r.status === 401) {
      needAuth = true;
      authErr = authErr || 'Wrong or missing passcode.';
      throw new Error('unauthorized');
    }
    return r;
  }

  async function savePasscode() {
    passcode = authInput.trim();
    try {
      if (passcode) localStorage.setItem('lb-passcode', passcode);
      else localStorage.removeItem('lb-passcode');
    } catch {}
    authInput = '';
    authErr = '';
    needAuth = false;
    // Re-probe: a wrong code flips needAuth back on via apiFetch.
    try {
      await refreshAll();
      await handleTabLinkParam();
    } catch {}
    if (!needAuth) {
      lastShotHash = null;
      requestShot();
    }
  }

  function clearPasscode() {
    passcode = '';
    authInput = '';
    authErr = '';
    try {
      localStorage.removeItem('lb-passcode');
    } catch {}
    needAuth = false;
    refreshAll().catch(() => {});
  }

  async function fetchMetrics() {
    try {
      const r = await apiFetch(viewId != null ? `/api/metrics?tab=${viewId}` : '/api/metrics');
      const j = await r.json();
      if (j.ok && j.metrics) {
        viewW = j.metrics.w ?? 0;
        viewH = j.metrics.h ?? 0;
      }
    } catch {}
  }

  function imgToPage(clientX: number, clientY: number, img: HTMLImageElement) {
    // Maps a point on the <img> to page CSS pixels, accounting for
    // letterboxing: the image box may be taller/wider than the frame
    // when max-height caps it, so fit the frame inside the content box first.
    // Use the displayed frame's actual aspect ratio (naturalWidth/naturalHeight)
    // when available: Chrome's screencast frames can be shorter than viewH
    // (e.g. 1280x727 inside a 1280x900 window), so object-fit: contain centers
    // that frame rather than viewW x viewH.
    const rect = img.getBoundingClientRect();
    const cw = img.clientWidth || rect.width;
    const ch = img.clientHeight || rect.height;
    if (!cw || !ch || !viewW) return null;
    const vw = viewW;
    const vh =
      img.naturalWidth > 0 && img.naturalHeight > 0
        ? (vw * img.naturalHeight) / img.naturalWidth
        : viewH || vw * 0.75;
    const scale = Math.min(cw / vw, ch / vh);
    if (!isFinite(scale) || scale <= 0) return null;
    const fw = vw * scale;
    const fh = vh * scale;
    const ox = rect.left + img.clientLeft + (cw - fw) / 2;
    const oy = rect.top + img.clientTop + (ch - fh) / 2;
    const x = ((clientX - ox) / fw) * vw;
    const y = ((clientY - oy) / fh) * vh;
    if (x < 0 || y < 0 || x > vw || y > vh) return null; // clicked a letterbox bar
    return { x, y };
  }

  async function clickAtPoint(p: { x: number; y: number }) {
    busy = 'shotclick';
    try {
      const tab = viewId ?? null;
      await input.barrier(() => apiFetch('/api/click-at', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ x: p.x, y: p.y, by: 'human', tab })
      }));
    } catch {
      // The viewer may disconnect after it has already received the result frame.
    } finally {
      busy = '';
      // Screenshot first (starts preloading ASAP), metadata in parallel,
      // then a second frame once the DOM has settled.
      requestShot();
      await Promise.all([fetchStatus(), loadSnapshot()]);
      requestShot();
    }
  }

  async function shotClick(e: MouseEvent) {
    const img = e.currentTarget as HTMLImageElement;
    const p = imgToPage(e.clientX, e.clientY, img);
    if (!p) return;
    await clickAtPoint(p);
  }

  let dragStart: { x: number; y: number } | null = null;
  let shotDragging = false;
  let dragIsTouch = false;
  let lastHoverSent = 0;
  let lastHoverPos = { x: -1e9, y: -1e9 };
  let lastWheelShot = 0;

  function maybeHover(e: PointerEvent, img: HTMLImageElement) {
    // Plain mouse motion (no buttons) drives :hover states, tooltips, menus.
    // Throttled + distance-gated so it can't flood the daemon.
    if (e.buttons !== 0) return;
    const p = imgToPage(e.clientX, e.clientY, img);
    if (!p) return;
    const now = Date.now();
    if (now - lastHoverSent < 120) return;
    if (Math.hypot(p.x - lastHoverPos.x, p.y - lastHoverPos.y) < 4) return;
    lastHoverSent = now;
    lastHoverPos = p;
    apiFetch('/api/hover', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ x: p.x, y: p.y, tab: viewId ?? null })
    }).catch(() => {});
    // Chrome pushes hover changes while the viewport stream is connected.
  }

  function onShotPointerDown(e: PointerEvent) {
    const img = e.currentTarget as HTMLImageElement;
    const p = imgToPage(e.clientX, e.clientY, img);
    if (!p) return;
    dragStart = p;
    shotDragging = false;
    dragIsTouch = e.pointerType === 'touch';
    try {
      img.setPointerCapture(e.pointerId);
    } catch {}
  }

  function onShotPointerMove(e: PointerEvent) {
    const img = e.currentTarget as HTMLImageElement;
    if (!dragStart) {
      maybeHover(e, img);
      return;
    }
    const p = imgToPage(e.clientX, e.clientY, img);
    if (!p) return;
    if (Math.hypot(p.x - dragStart.x, p.y - dragStart.y) > 8) shotDragging = true;
  }

  async function onShotPointerUp(e: PointerEvent) {
    const img = e.currentTarget as HTMLImageElement;
    const p = imgToPage(e.clientX, e.clientY, img);
    const start = dragStart;
    const wasTouch = dragIsTouch;
    dragStart = null;
    dragIsTouch = false;
    if (!p || !start) return;
    if (!shotDragging) {
      await clickAtPoint(p);
      return;
    }
    shotDragging = false;
    if (wasTouch) {
      // Touch drag = scroll the container under the finger (natural direction:
      // content follows the finger). Mouse drags keep mouse-drag semantics.
      busy = 'shotscroll';
      try {
        const tab = viewId ?? null;
        await input.barrier(() => apiFetch('/api/wheel', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ x: start.x, y: start.y, dx: start.x - p.x, dy: start.y - p.y, tab })
        }));
      } finally {
        busy = '';
        requestShot();
        await fetchStatus();
        requestShot();
      }
      return;
    }
    busy = 'shotdrag';
    try {
      const tab = viewId ?? null;
      await input.barrier(() => apiFetch('/api/drag', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ x1: start.x, y1: start.y, x2: p.x, y2: p.y, by: 'human', tab })
      }));
    } finally {
      busy = '';
      requestShot();
      await Promise.all([fetchStatus(), loadSnapshot()]);
      requestShot();
    }
  }

  function onShotWheel(e: WheelEvent) {
    e.preventDefault();
    const img = e.currentTarget as HTMLImageElement;
    const p = imgToPage(e.clientX, e.clientY, img);
    if (!p) return;
    // deltaMode 1 = lines → px approximation
    const scale = e.deltaMode === 1 ? 16 : 1;
    // Queued: ticks arriving while a request is in flight merge into one.
    input.push(viewId ?? null, { type: 'wheel', x: p.x, y: p.y, dx: e.deltaX * scale, dy: e.deltaY * scale });
  }

  function afterInput(events: InputEvent[]) {
    if (events.some(e => e.type === 'key' && e.event === 'up')) requestShot();
    if (events.some(e => e.type === 'key' && e.event === 'up' && (e.key === 'Enter' || e.key === 'Tab'))) {
      fetchStatus();
      loadSnapshot();
    }
    // Throttled: screenshots serialize on one CDP session, so a frame per
    // wheel batch would queue up behind scrolling.
    const now = Date.now();
    if (events.some(e => e.type === 'wheel') && now - lastWheelShot > 500) {
      lastWheelShot = now;
      requestShot();
    }
  }

  async function zoomPage(action: 'in' | 'out' | 'reset') {
    busy = 'zoom';
    try {
      await input.barrier(() => apiFetch('/api/zoom', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ action, tab: viewId ?? null })
      }));
    } finally {
      busy = '';
      requestShot();
      await Promise.all([fetchStatus(), loadSnapshot()]);
      requestShot();
    }
  }

  async function elSelect(ref: number, value: string) {
    busy = `select${ref}`;
    try {
      const r = await apiFetch('/api/select', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ target: String(ref), value, tab: viewId ?? null })
      });
      const j = await r.json();
      if (!j.ok) typeErr = j.error ?? 'select failed';
    } catch {
      typeErr = 'daemon unreachable';
    } finally {
      busy = '';
    }
    requestShot();
    await fetchStatus();
    await loadSnapshot();
  }

  async function elClick(ref: number) {
    busy = `click${ref}`;
    await apiFetch('/api/click', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ target: String(ref), by: 'human', tab: viewId ?? null })
    });
    busy = '';
    requestShot();
    await Promise.all([fetchStatus(), loadSnapshot()]);
    requestShot();
  }

  async function elType(ref: number, submit: boolean) {
    if (!typeText && !submit) return;
    busy = `type${ref}`;
    typeErr = '';
    try {
      const r = await apiFetch('/api/type', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ target: String(ref), text: typeText, submit, tab: viewId ?? null })
      });
      const j = await r.json();
      if (!j.ok) {
        typeErr = j.error ?? 'type failed';
        return;
      }
    } catch (e) {
      typeErr = 'daemon unreachable';
      return;
    } finally {
      busy = '';
    }
    typeText = '';
    typingRef = null;
    requestShot();
    await loadSnapshot();
  }

  function keyTargetOk(): boolean {
    if (!keysOn) return false;
    const t = document.activeElement as HTMLElement | null;
    if (t && (t.tagName === 'INPUT' || t.tagName === 'TEXTAREA' || t.tagName === 'SELECT' || t.isContentEditable)) {
      return false; // typing in the monitor UI itself — don't hijack
    }
    return true;
  }

  // Ctrl/Cmd chords the host browser keeps (close/new tab or window, quit,
  // reload, address bar, tab switching); every other chord reaches the page.
  const HOST_CHORDS = new Set(['w', 't', 'n', 'q', 'r', 'l', 'tab', '1', '2', '3', '4', '5', '6', '7', '8', '9']);

  function forwardKey(e: KeyboardEvent, up: boolean) {
    if (!keyTargetOk()) return;
    if (e.key === 'Unidentified' || e.keyCode === 229) return; // IME / dead keys
    const altGr = e.getModifierState?.('AltGraph') ?? false;
    const chord = (e.ctrlKey || e.metaKey) && !altGr;
    if (chord && HOST_CHORDS.has(e.key.toLowerCase())) return; // tab/window keys stay with the host browser
    if (chord && !up && !e.altKey && !e.shiftKey) {
      // copy/paste go through the clipboard bridge so they use YOUR clipboard
      const k = e.key.toLowerCase();
      if (k === 'c' || k === 'v') {
        e.preventDefault();
        void (k === 'c' ? doCopy() : doPaste());
        return;
      }
    }
    e.preventDefault();
    const modifiers = altGr
      ? (e.shiftKey ? 8 : 0)
      : (e.altKey ? 1 : 0) | (e.ctrlKey ? 2 : 0) | (e.metaKey ? 4 : 0) | (e.shiftKey ? 8 : 0);
    // Queued in order; keys typed while a request is in flight go out
    // together in the next batch.
    input.push(viewId ?? null, {
      type: 'key',
      event: up ? 'up' : 'down',
      key: e.key,
      code: e.code,
      key_code: e.keyCode || 0,
      text: !up && !chord && e.key.length === 1 ? e.key : '',
      repeat: e.repeat,
      modifiers
    });
  }

  function onKeyDown(e: KeyboardEvent) { forwardKey(e, false); }
  function onKeyUp(e: KeyboardEvent) { forwardKey(e, true); }

  const COPY_JS = `(() => {
    try {
      const ae = document.activeElement;
      if (ae && (ae.tagName === 'INPUT' || ae.tagName === 'TEXTAREA')) {
        const s = ae.selectionStart ?? 0;
        const e = ae.selectionEnd ?? ae.value.length;
        if (e > s) return ae.value.substring(s, e);
        return ae.value || '';
      }
      if (ae && ae.isContentEditable) {
        const sel = window.getSelection ? window.getSelection().toString() : '';
        if (sel) return sel;
        return ae.innerText || '';
      }
      const sel = window.getSelection ? window.getSelection().toString() : '';
      return sel || '';
    } catch { return ''; }
  })()`;

  // Direct clipboard access needs a secure context (localhost/https) plus
  // permission. Remote origins (tailscale/LAN URLs) can never use it — and a
  // prompt() fallback is unreliable there (browsers can suppress repeat
  // prompts, which reads as "paste does not work"). So clipboard failures
  // open an in-UI dialog instead: it always works, everywhere.
  let pasteOpen = false;
  let pasteText = '';
  let copyOpen = false;
  let copyText = '';

  function clipboardReadable(): boolean {
    try {
      return window.isSecureContext && typeof navigator.clipboard?.readText === 'function';
    } catch {
      return false;
    }
  }

  function clipboardWritable(): boolean {
    try {
      return window.isSecureContext && typeof navigator.clipboard?.writeText === 'function';
    } catch {
      return false;
    }
  }

  async function doCopy() {
    clipBusy = 'copy';
    clipMsg = '';
    try {
      const r = await apiFetch('/api/eval', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ js: COPY_JS, tab: viewId ?? null })
      });
      const j = await r.json();
      const text = j.ok ? String(j.result ?? '') : '';
      if (!text) {
        clipMsg = 'nothing selected';
        return;
      }
      if (clipboardWritable()) {
        try {
          await navigator.clipboard.writeText(text);
          clipMsg = `copied ${text.length} chars`;
          return;
        } catch {
          // Denied — fall through to the manual dialog.
        }
      }
      copyText = text;
      copyOpen = true;
      requestAnimationFrame(() => {
        const el = document.getElementById('copy-area') as HTMLTextAreaElement | null;
        el?.focus();
        el?.select();
      });
    } catch {
      clipMsg = 'copy failed — daemon unreachable?';
    } finally {
      clipBusy = '';
      setTimeout(() => (clipMsg = ''), 4000);
    }
  }

  async function insertText(text: string) {
    clipBusy = 'paste';
    clipMsg = '';
    try {
      const r = await apiFetch('/api/insert', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ text, tab: viewId ?? null })
      });
      const j = await r.json();
      if (!j.ok) {
        clipMsg = j.error ?? 'paste failed';
        return;
      }
      clipMsg = `pasted ${text.length} chars`;
      requestShot();
      await Promise.all([fetchStatus(), loadSnapshot()]);
      requestShot();
    } catch {
      clipMsg = 'paste failed — daemon unreachable?';
    } finally {
      clipBusy = '';
      setTimeout(() => (clipMsg = ''), 4000);
    }
  }

  async function doPaste() {
    clipBusy = 'paste';
    clipMsg = '';
    try {
      if (clipboardReadable()) {
        try {
          const text = await navigator.clipboard.readText();
          if (text) {
            await insertText(text);
            return;
          }
          clipMsg = 'clipboard empty';
          return;
        } catch {
          // Denied/unfocused — fall through to the manual dialog.
        }
      }
      pasteText = '';
      pasteOpen = true;
      requestAnimationFrame(() => document.getElementById('paste-area')?.focus());
    } finally {
      clipBusy = '';
    }
  }

  async function submitPasteDialog() {
    const text = pasteText;
    if (!text) return;
    pasteOpen = false;
    pasteText = '';
    await insertText(text);
  }

  function attachShotWheel() {
    // Non-passive so we can preventDefault: the wheel scrolls the page under
    // the cursor, never the monitor UI itself.
    const img = document.getElementById('live-shot');
    img?.addEventListener('wheel', onShotWheel as EventListener, { passive: false });
  }

  type TabInfo = { id: number; active: boolean; title: string; url: string; handover: boolean; last_action?: string; last_action_at?: string | null; owner?: string | null };
  let tabs: TabInfo[] = [];

  // What the human is looking at. Pinned locally — the daemon's `active`
  // (the agent's working tab) may move on its own (new tabs, `lb open`,
  // adopted popups) but the live view never follows it automatically.
  // Only an explicit click in the tab strip (viewTab) or a ?tabId= deep
  // link changes viewId. All status/screenshot/snapshot fetches and all
  // UI-initiated actions target viewId explicitly.
  let viewId: number | null = null;

  function isRecent(t: TabInfo): boolean {
    if (t.id === viewId || !t.last_action_at) return false;
    const ts = Date.parse(t.last_action_at);
    if (!isFinite(ts)) return false;
    return Date.now() - ts < 12000;
  }

  // Deep link: `/?tabId=N` (from `lb web link N`) focuses that tab on load.
  // View-only: it pins the live view, it does NOT change the daemon's
  // active (agent) tab.
  let tabLinkErr = '';
  let tabLinkDone = false;

  async function handleTabLinkParam() {
    if (tabLinkDone) return;
    let raw: string | null = null;
    try {
      const params = new URLSearchParams(window.location.search);
      raw = params.get('tabId') ?? params.get('tab');
    } catch {
      return;
    }
    if (raw === null || raw.trim() === '') return;
    raw = raw.trim();
    const id = Number(raw);
    if (!Number.isInteger(id) || id <= 0) {
      tabLinkErr = `invalid tab id: ${raw} — expected a positive number (e.g. ?tabId=2)`;
      tabLinkDone = true;
      return;
    }
    // Tabs are already fetched on mount — pin the view if the tab exists.
    if (!tabs.some((t) => t.id === id)) {
      try {
        await fetchTabs();
      } catch {}
      if (needAuth) return;
    }
    if (tabs.some((t) => t.id === id)) {
      tabLinkErr = '';
      if (viewId !== id) {
        viewId = id;
        lastShotHash = null;
        await refreshAll();
      }
    } else {
      tabLinkErr = `tab ${id} does not exist — see the tab strip below`;
    }
    tabLinkDone = true;
  }

  async function fetchTabs() {
    try {
      const r = await apiFetch('/api/tabs');
      const j = await r.json();
      if (j.ok) {
        const list: TabInfo[] = j.tabs ?? [];
        tabs = list;
        if (list.length === 0) {
          viewId = null;
          return;
        }
        // Pin the view: never follow the daemon's active tab automatically.
        // Only initialize (first load) or recover (viewed tab was closed).
        if (viewId == null || !list.some((t) => t.id === viewId)) {
          const active = list.find((t) => t.active);
          const next = active?.id ?? list[list.length - 1].id;
          if (viewId !== next) lastShotHash = null;
          viewId = next;
        }
      }
    } catch {}
  }

  // Explicit user action: pin the live view to this tab. Deliberately does
  // NOT POST /api/activate — viewing must not hijack the agent's default
  // tab. Agent work on other tabs shows only as the blue activity pulse.
  async function viewTab(id: number) {
    if (viewId === id) return;
    viewId = id;
    lastShotHash = null;
    busy = `tab${id}`;
    try {
      await Promise.all([fetchStatus(), fetchMetrics(), loadSnapshot()]);
      requestShot();
    } finally {
      busy = '';
    }
  }

  async function closeTab(id: number) {
    busy = `closetab${id}`;
    try {
      await input.barrier(() => apiFetch('/api/close', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ tab: id })
      }));
    } finally {
      busy = '';
      // refreshAll → fetchTabs recovers viewId if we just closed the viewed tab.
      await refreshAll();
    }
  }

  async function newTab() {
    busy = 'newtab';
    try {
      // Always a New Tab page (Chrome behavior) — the address bar holds the
      // current URL now, so it can't double as the new-tab source.
      // New tabs become the daemon's active tab; since this is an explicit
      // human action, pin the view there too.
      const r = await input.barrier(() => apiFetch('/api/open', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ url: 'chrome://new-tab-page/', new_tab: true })
      }));
      try {
        const j = await r.json();
        if (j.ok && typeof j.tab === 'number') {
          viewId = j.tab;
          lastShotHash = null;
        }
      } catch {}
    } finally {
      busy = '';
      await refreshAll();
    }
  }

  async function refreshAll() {
    // Tabs first: it pins/recovers viewId, so the per-view fetches below
    // target the right tab. Screenshot preload starts first either way.
    requestShot();
    await fetchTabs();
    await Promise.all([fetchStatus(), fetchMetrics(), loadSnapshot(), fetchLog()]);
    requestShot();
  }

  let timer: ReturnType<typeof setInterval>;

  // User lock: blocks agents server-side while you drive by hand. State
  // lives on the server (status.locked), so every open UI window follows it
  // on its next 2s status poll.
  $: locked = status?.locked === true;
  let lockBusy = false;
  async function toggleLock() {
    lockBusy = true;
    try {
      const r = await input.barrier(() => apiFetch('/api/lock', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ locked: !locked }),
      }));
      const j = await r.json();
      if (j.ok && status) status = { ...status, locked: j.locked };
      else if (!j.ok) error = j.error ?? 'lock failed';
    } catch {
    } finally {
      lockBusy = false;
    }
  }

  async function fetchStatus(retry = true) {
    try {
      const r = await apiFetch(viewId != null ? `/api/status?tab=${viewId}` : '/api/status');
      status = await r.json();
      if ((status as unknown as { ok?: boolean }).ok === false) {
        // The viewed tab may have been closed between fetchTabs and this
        // call — recover by re-pinning, don't mistake it for an auth error.
        const msg = (status as unknown as { error?: string }).error ?? '';
        if (retry && msg.includes('no such tab')) {
          await fetchTabs();
          await fetchStatus(false);
          return;
        }
        // Wrong passcode surfaced as JSON (should already be 401-caught).
        needAuth = true;
        connected = false;
        return;
      }
      connected = true;
      needAuth = false;
      error = '';
      if (status?.viewport?.width && status?.viewport?.height) {
        viewW = status.viewport.width;
        viewH = status.viewport.height;
      }
      // Mirror the current URL into the address bar — unless the user is
      // actively typing in it.
      const ae = document.activeElement as HTMLElement | null;
      if (status?.url && ae?.id !== 'addr-bar') openUrl = status.url;
    } catch (e) {
      if (needAuth) {
        connected = false;
      } else {
        connected = false;
        error = 'daemon unreachable — is `lb web` running?';
      }
    }
  }

  async function fetchLog() {
    try {
      const r = await apiFetch('/api/log');
      const j = await r.json();
      if (j.ok) log = j.entries ?? [];
    } catch {}
  }

  let shotLoading = false;
  let shotPending = false;
  let mounted = false;
  let streamHealthy = false;
  let viewportConnection: AbortController | null = null;
  let viewportRetry: ReturnType<typeof setTimeout> | undefined;
  let shotImg: HTMLImageElement | null = null;
  let imgBox = { w: 0, h: 0, nw: 0, nh: 0 };
  // Measured height of the handover banner (below the view); the CSS shrinks
  // the live view by this much so the banner stays above the fold.
  let handoverH = 0;

  function measureShot() {
    if (!shotImg) return;
    const r = shotImg.getBoundingClientRect();
    imgBox = {
      w: shotImg.clientWidth || r.width,
      h: shotImg.clientHeight || r.height,
      nw: shotImg.naturalWidth,
      nh: shotImg.naturalHeight,
    };
  }

  // Fake cursor position as % of the <img> box (mirrors imgToPage's fit math).
  // Null when there is no recent pointer action.
  $: cursorPct = (() => {
    const c = status?.cursor;
    if (!c || !c.at || c.by === 'human' || !imgBox.w || !imgBox.h || !viewW) return null;
    if (Date.now() - c.at > 8000) return null;
    const vw = viewW;
    const vh =
      imgBox.nw > 0 && imgBox.nh > 0
        ? (vw * imgBox.nh) / imgBox.nw
        : viewH || vw * 0.75;
    const scale = Math.min(imgBox.w / vw, imgBox.h / vh);
    if (!isFinite(scale) || scale <= 0) return null;
    const fw = vw * scale;
    const fh = vh * scale;
    const ox = (imgBox.w - fw) / 2;
    const oy = (imgBox.h - fh) / 2;
    return {
      x: ((ox + c.x * scale) / imgBox.w) * 100,
      y: ((oy + c.y * scale) / imgBox.h) * 100,
      kind: c.kind || 'click',
      key: c.at
    };
  })();

  // Screenshots keep the view usable while Chrome cannot push frames.
  function requestShot() {
    if (!mounted || streamHealthy) return;
    shotPending = true;
    void pumpShot();
  }

  function refreshShot() {
    shotPending = true;
    void pumpShot(true);
  }

  function stopViewportStream() {
    const previous = viewportConnection;
    viewportConnection = null;
    previous?.abort();
    clearTimeout(viewportRetry);
    streamHealthy = false;
  }

  // Cleared when the daemon predates /api/viewport-frame.
  let framePullSupported = true;

  function startViewportStream(tab: number | null, code: string, low: boolean) {
    stopViewportStream();
    if (tab == null) return;
    lastShotHash = null;
    const connection = new AbortController();
    viewportConnection = connection;
    const current = () => viewportConnection === connection && viewId === tab && passcode === code && lowData === low;
    let watchdog: ReturnType<typeof setTimeout> | undefined;
    const resetWatchdog = () => {
      clearTimeout(watchdog);
      // A quiet frame pull answers within ~10s; the push stream beats every 5s.
      watchdog = setTimeout(() => connection.abort(), 15000);
    };
    resetWatchdog();
    let latest: Blob | null = null;
    let drawing = false;
    async function draw() {
      if (drawing) return;
      drawing = true;
      try {
        while (latest && current() && !connection.signal.aborted) {
          const frame = latest;
          latest = null;
          await showFrame(frame, () => {
            if (!current() || connection.signal.aborted) return false;
            streamHealthy = true;
            lastShotHash = null;
            shotFails = 0;
            browserDead = false;
            return true;
          });
        }
      } finally {
        drawing = false;
      }
    }
    void (async () => {
      try {
        const onFrame = (frame: Blob) => {
          latest = frame;
          void draw();
        };
        if (framePullSupported) {
          const result = await pullViewportFrames(
            (url, signal) => apiFetch(url, { signal }), tab, low, connection.signal, onFrame, resetWatchdog);
          if (result === 'ended') return;
          framePullSupported = false; // Older daemon: use the push stream.
        }
        const res = await apiFetch(`/api/viewport-stream?tab=${tab}`, { signal: connection.signal });
        if (!res.ok || !res.body || res.headers.get('content-type') !== 'application/x-lb-frames') return;
        await readViewportFrames(res.body, frame => onFrame(new Blob([frame], { type: 'image/jpeg' })), resetWatchdog);
      } catch {
        // A disconnected stream falls back to screenshots during reconnect.
      } finally {
        clearTimeout(watchdog);
        if (current()) {
          viewportConnection = null;
          streamHealthy = false;
          requestShot();
          if (!needAuth) viewportRetry = setTimeout(() => startViewportStream(tab, code, low), 5000);
        }
      }
    })();
  }

  $: if (mounted) startViewportStream(viewId, passcode, lowData);

  async function showFrame(blob: Blob, accept: () => boolean) {
    const objUrl = URL.createObjectURL(blob);
    const pre = new Image();
    pre.src = objUrl;
    try {
      await pre.decode();
      if (accept()) {
        if (shotUrl.startsWith('blob:')) URL.revokeObjectURL(shotUrl);
        shotUrl = objUrl;
        return;
      }
    } catch {
      // Keep the last good frame when an image fails to decode.
    }
    URL.revokeObjectURL(objUrl);
  }

  // Sleep/wake resilience: after macOS lid-close the browser's CDP
  // connection can wedge (screenshot → 502/503 forever). Count consecutive
  // screenshot failures and confirm via /api/health before showing the
  // one-click recovery banner (transient blips must not flash it).
  let browserDead = false;
  let browserHint = '';
  let shotFails = 0;
  let recovering = false;

  async function checkBrowserHealth() {
    try {
      const r = await apiFetch('/api/health');
      const j = await r.json();
      if (j.ok && (j.probe === 'dead' || j.browser_alive === false)) {
        browserDead = true;
        browserHint = j.hint ?? '';
      } else if (j.ok) {
        browserDead = false;
        browserHint = '';
        shotFails = 0;
      }
    } catch {}
  }

  async function recoverBrowser() {
    recovering = true;
    try {
      const r = await input.barrier(() => apiFetch('/api/recover', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: '{}'
      }));
      const j = await r.json();
      if (j.ok) {
        browserDead = false;
        browserHint = '';
        shotFails = 0;
        lastShotHash = null;
        await refreshAll();
      } else {
        // surface the failure in the banner — a silent no-op here is
        // indistinguishable from a broken button (hit live, twice)
        browserDead = true;
        browserHint = typeof j.error === 'string' && j.error ? j.error : 'Recover failed — see daemon log';
      }
    } catch {
      browserDead = true;
      browserHint = 'Recover request failed (daemon unreachable?)';
    } finally {
      recovering = false;
    }
  }

  async function pumpShot(force = false) {
    if (shotLoading || !shotPending || !mounted || (streamHealthy && !force)) return;
    shotPending = false;
    shotLoading = true;
    const tab = viewId;
    const code = passcode;
    const shown = shotUrl;
    const current = () => mounted && viewId === tab && passcode === code
      && (!streamHealthy || (force && shotUrl === shown));
    try {
      // Passcode travels as a header (primary) and query param (fallback);
      // `have` carries the hash of the frame we already show.
      const res = await fetch(screenshotFetchUrl(), { headers: authHeaders() });
      if (!current()) return;
      if (res.status === 304) {
        // Identical frame — keep current image, no decode cost.
        shotFails = 0;
      } else if (res.ok) {
        const etag = res.headers.get('ETag') ?? res.headers.get('X-Image-Hash') ?? '';
        const hash = etag.replace(/^W\//, '').replace(/"/g, '').trim() || null;
        const blob = await res.blob();
        await showFrame(blob, () => {
          if (!current()) return false;
          lastShotHash = hash;
          shotFails = 0;
          browserDead = false;
          return true;
        });
      } else if (res.status === 401) {
        needAuth = true;
      } else if (res.status === 502 || res.status === 503 || res.status === 504 || res.status === 500) {
        // Possible dead browser (post-sleep) — confirm via health probe
        // after 3 consecutive frame failures to avoid flashing on blips.
        shotFails += 1;
        if (shotFails >= 3) await checkBrowserHealth();
      }
      // Other errors: keep old frame, retry on next tick.
    } catch {
      // Daemon unreachable — liveness tick retries; keep old frame.
    } finally {
      shotLoading = false;
      measureShot();
      if (shotPending) void pumpShot();
    }
  }

  // Theme (persisted): applied pre-paint by index.html, mirrored here.
  let theme: 'dark' | 'light' =
    typeof document !== 'undefined' && document.documentElement.dataset.theme === 'light'
      ? 'light'
      : 'dark';

  const kurisu = document.documentElement.dataset.skin === 'kurisu';

  function setTheme(t: 'dark' | 'light') {
    theme = t;
    document.documentElement.dataset.theme = t;
    if (kurisu) document.querySelector('meta[name="theme-color"]')?.setAttribute('content', t === 'light' ? '#fffaf6' : '#240c0e');
    try {
      localStorage.setItem('lb-theme', t);
    } catch {}
  }

  // Settings popup (gear button): appearance + browser manager.
  let settingsOpen = false;
  type CloakDl = { phase: string; version: string; received: number; total: number | null; message: string };
  type BrowsersInfo = {
    ok: boolean;
    current: { kind: string; path: string | null; version: string | null };
    system: { path: string | null; version: string | null };
    cloak: { version: string; path: string }[];
    latest_free: string | null;
    fallback_free: string;
    download: CloakDl;
  };
  let browsers: BrowsersInfo | null = null;
  let browsersLoading = false;
  let browsersErr = '';
  let settingsTimer: ReturnType<typeof setInterval> | null = null;

  function fmtMB(n: number): string {
    return `${(n / 1048576).toFixed(1)} MB`;
  }
  function dlPct(d: CloakDl): number | null {
    if (d.total && d.total > 0) return Math.min(100, Math.round((Math.min(d.received, d.total) * 100) / d.total));
    return null;
  }
  function cloakTargetVersion(): string {
    return browsers?.latest_free || browsers?.fallback_free || '';
  }

  async function loadBrowsers() {
    browsersLoading = true;
    try {
      const r = await apiFetch('/api/browsers');
      const j = await r.json();
      if (j.ok) {
        browsers = j;
        browsersErr = '';
      } else browsersErr = j.error ?? 'failed to list browsers';
    } catch {
      browsersErr = 'daemon unreachable';
    } finally {
      browsersLoading = false;
    }
  }
  async function pollDownload() {
    try {
      const r = await apiFetch('/api/browsers/download');
      const j = await r.json();
      if (!j.ok) return;
      // Reload the list only when a download actually finishes — polling the
      // steady-state `idle` phase must not flash the Refresh button.
      const wasActive = ['downloading', 'verifying', 'extracting'].includes(browsers?.download.phase ?? '');
      if (browsers) browsers = { ...browsers, download: j.download };
      const now = j.download?.phase;
      if ((now === 'done' || now === 'error') && wasActive) await loadBrowsers();
    } catch {}
  }
  function stopSettingsTimer() {
    if (settingsTimer) {
      clearInterval(settingsTimer);
      settingsTimer = null;
    }
  }
  function toggleSettings() {
    settingsOpen = !settingsOpen;
    if (settingsOpen) {
      void loadBrowsers();
      if (!settingsTimer) settingsTimer = setInterval(() => { if (settingsOpen) void pollDownload(); }, 1500);
    } else stopSettingsTimer();
  }
  function settingsOutside(e: MouseEvent) {
    if (!settingsOpen) return;
    const t = e.target as HTMLElement;
    if (!t.closest('.settingspop') && !t.closest('.gearbtn')) {
      settingsOpen = false;
      stopSettingsTimer();
    }
  }
  async function startCloakDownload() {
    browsersErr = '';
    busy = 'cloakdl';
    try {
      const r = await apiFetch('/api/browsers/download', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: '{}'
      });
      const j = await r.json();
      if (!j.ok) browsersErr = j.error ?? 'download failed to start';
    } catch {
      browsersErr = 'daemon unreachable';
    } finally {
      busy = '';
      await loadBrowsers();
    }
  }
  async function switchBrowser(kind: string, version?: string) {
    browsersErr = '';
    busy = 'browserswitch';
    try {
      const r = await apiFetch('/api/browsers/use', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ kind, version: version ?? null })
      });
      const j = await r.json();
      if (!j.ok) browsersErr = j.error ?? 'switch failed';
      else await refreshAll();
    } catch {
      browsersErr = 'daemon unreachable';
    } finally {
      busy = '';
      await loadBrowsers();
    }
  }

  // Navigation in flight (address bar / back-forward-reload): dim the live
  // view as a loading indication until the new page settles.
  $: pageLoading = busy === 'open' || busy === 'back' || busy === 'forward' || busy === 'reload';

  // Address-bar select-all: Safari places the caret on mouseup, which runs
  // *after* focus and clobbers select() (Chrome keeps the selection).
  // Defer the selection a tick and swallow the mouseup of a fresh focus.
  let addrJustFocused = false;
  function addrFocus(e: FocusEvent) {
    const el = e.currentTarget as HTMLInputElement;
    addrJustFocused = true;
    requestAnimationFrame(() => el.select());
    setTimeout(() => {
      if (document.activeElement === el && addrJustFocused) el.select();
    }, 0);
    histActive = -1;
    histOpen = true;
  }
  function addrMouseUp(e: MouseEvent) {
    if (addrJustFocused) {
      e.preventDefault();
      addrJustFocused = false;
    }
  }
  function addrBlur() {
    addrJustFocused = false;
    // Deferred so a mousedown on a suggestion (which precedes blur) still
    // lands; the dropdown's own mousedown preventDefault covers the rest.
    setTimeout(() => {
      histOpen = false;
      histActive = -1;
    }, 120);
  }
  function addrKeydown(e: KeyboardEvent) {
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      if (histOpen && histItems.length > 0) {
        e.preventDefault();
        const d = e.key === 'ArrowDown' ? 1 : -1;
        histActive = (histActive + d + histItems.length) % histItems.length;
      } else if (e.key === 'ArrowDown') {
        histOpen = true;
      }
      return;
    }
    if (e.key === 'Escape') {
      histOpen = false;
      histActive = -1;
      (e.currentTarget as HTMLInputElement).blur();
      return;
    }
    if (e.key === 'Enter') {
      if (histOpen && histActive >= 0 && histActive < histItems.length) {
        e.preventDefault();
        void pickHistory(histItems[histActive]);
      } else {
        histOpen = false;
        histActive = -1;
        void doOpen();
      }
    }
  }

  async function doOpen() {
    if (!openUrl.trim()) return;
    histOpen = false;
    histActive = -1;
    const submitted = openUrl.trim();
    busy = 'open';
    // Navigate the VIEWED tab (Chrome behavior). `lb open` without --tab
    // still opens a new tab — that's the explicit CLI path.
    await input.barrier(() => apiFetch('/api/open', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ url: submitted, tab: viewId ?? null })
    }));
    pushHistory(submitted);
    busy = '';
    await refreshAll();
  }

  async function loadSnapshot() {
    snapLoading = true;
    const tab = viewId;
    try {
      const r = await apiFetch(tab != null ? `/api/snapshot?tab=${tab}` : '/api/snapshot');
      const j = await r.json();
      if (j.ok && viewId === tab) {
        snapshot = j.elements ?? [];
        snapHint = j.hint ?? '';
      }
    } catch {
      // A viewer can leave while the background metadata refresh is running.
    } finally {
      snapLoading = false;
    }
  }

  async function nav(action: string) {
    busy = action;
    await input.barrier(() => apiFetch('/api/nav', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ action, tab: viewId ?? null })
    }));
    busy = '';
    await refreshAll();
  }

  async function handoverDone() {
    busy = 'done';
    const qs = viewId != null ? `?tab=${viewId}` : '';
    await input.barrier(() => apiFetch(`/api/handover/done${qs}`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: '{}' }));
    busy = '';
    await refreshAll();
  }

  // Embedded use (e.g. Vicuna's iframe): desktop webviews don't implement
  // new windows, so target=_blank links would die silently. When framed,
  // http(s) links post out to the embedder instead (see README "Embedding
  // the UI"); standalone use keeps the native behavior.
  function externalLinkBridge(e: MouseEvent) {
    if (window.parent === window) return;
    const el = e.target as HTMLElement | null;
    const a = el?.closest?.('a[target="_blank"]') as HTMLAnchorElement | null;
    if (!a) return;
    const href = a.getAttribute('href') ?? '';
    if (!href.startsWith('http://') && !href.startsWith('https://')) return;
    e.preventDefault();
    e.stopPropagation();
    window.parent.postMessage({ type: 'live-browser:open-external', url: href }, '*');
  }

  // Embedded use (e.g. Vicuna's iframe): live theme updates from the host
  // without reloading the frame. Accepts `{ type: 'live-browser:theme',
  // theme?: 'light'|'dark', vars?: Record<string, string | null> }`.
  const THEME_VARS = new Set([
    '--bg', '--fg', '--card', '--border', '--input-bg', '--input-border',
    '--ghost-bg', '--ghost-fg', '--link', '--danger', '--marker',
    '--accent', '--accent-fg', '--live',
  ]);
  const SAFE_COLOR = /^(#([0-9a-f]{3,4}|[0-9a-f]{6}|[0-9a-f]{8})|(rgb|rgba|hsl|hsla)\([0-9 .,%/deg]+\)|inherit)$/i;
  function onHostMessage(e: MessageEvent) {
    if (window.parent === window || e.source !== window.parent) return;
    const d = e.data;
    if (!d || typeof d !== 'object' || d.type !== 'live-browser:theme') return;
    if (d.theme === 'light' || d.theme === 'dark') {
      theme = d.theme;
      document.documentElement.dataset.theme = d.theme;
      if (kurisu) {
        document.querySelector('meta[name="theme-color"]')?.setAttribute('content', d.theme === 'light' ? '#fffaf6' : '#240c0e');
      }
    }
    if (d.vars && typeof d.vars === 'object') {
      const style = document.documentElement.style;
      for (const [k, v] of Object.entries(d.vars as Record<string, unknown>)) {
        if (!THEME_VARS.has(k)) continue;
        if (v === null || v === '') {
          style.removeProperty(k);
        } else if (typeof v === 'string' && SAFE_COLOR.test(v.trim())) {
          style.setProperty(k, v.trim());
        }
      }
    }
  }

  onMount(() => {
    mounted = true;
    (async () => {
      // Tabs first so viewId is pinned before any per-tab fetch runs.
      await fetchTabs();
      await handleTabLinkParam();
      await Promise.all([fetchStatus(), fetchLog(), fetchMetrics(), loadSnapshot()]);
      requestShot();
    })().catch(() => {});
    window.addEventListener('keydown', onKeyDown);
    window.addEventListener('keyup', onKeyUp);
    window.addEventListener('resize', measureShot);
    window.addEventListener('click', settingsOutside);
    window.addEventListener('click', externalLinkBridge, true);
    window.addEventListener('message', onHostMessage);
    attachShotWheel();
    // Poll metadata independently of live frame delivery.
    // Tabs first (it may recover viewId after a close), then per-view fetches.
    timer = setInterval(async () => {
      requestShot(); // Fallback only. Active screencasts never poll for frames.
      await fetchTabs();
      await Promise.all([fetchStatus(), fetchLog()]);
      measureShot();
    }, 2000);
  });

  onDestroy(() => {
    mounted = false;
    stopViewportStream();
    if (shotUrl.startsWith('blob:')) URL.revokeObjectURL(shotUrl);
    clearInterval(timer);
    stopSettingsTimer();
    window.removeEventListener('keydown', onKeyDown);
    window.removeEventListener('keyup', onKeyUp);
    window.removeEventListener('resize', measureShot);
    window.removeEventListener('click', settingsOutside);
    window.removeEventListener('click', externalLinkBridge, true);
    window.removeEventListener('message', onHostMessage);
  });
</script>

<div class="wrap">
  {#if kurisu}
  <header class="topbar constrain">
    <span class="brand">
      <svg class="mark" viewBox="0 0 512 512" aria-hidden="true">
        <rect width="512" height="512" rx="112" fill="#6b1116" />
        <circle cx="186" cy="216" r="56" fill="#fff" />
        <circle cx="326" cy="216" r="56" fill="#fff" opacity=".75" />
        <circle cx="256" cy="330" r="56" fill="#f4ebe5" />
        <path d="M186 216 L256 330 L326 216" stroke="#fff" stroke-width="18" fill="none" stroke-linecap="round" opacity=".6" />
      </svg>
      <h1>Kurisu</h1>
    </span>
    <span class="sub">Live Browser</span>
    {#if passcode && !needAuth}
      <button class="ghost mini" on:click={clearPasscode} title="Forget the saved passcode in this browser">Sign out</button>
    {/if}
    {#if locked}
      <span class="lockpill" title="You locked the browser: agents are blocked until you click Unlock"><Icon name="lock" /> LOCKED · agents blocked</span>
    {/if}
    <span class="livepill" class:locked title="Streaming screenshots"><span class="livedot"></span>LIVE</span>
  </header>
  {/if}

  {#if needAuth}
    <div class="card constrain">
      <strong><Icon name="warn" /> This server needs its passcode</strong>
      <p class="muted">Started with <span class="mono">--passcode</span> / <span class="mono">LB_PASSCODE</span>. Enter it once — it stays in this browser.</p>
      <div class="row">
        <input
          type="password"
          placeholder="passcode…"
          bind:value={authInput}
          on:keydown={(e) => e.key === 'Enter' && savePasscode()} />
        <button on:click={savePasscode}>Unlock</button>
      </div>
      {#if authErr}<p class="mono" style="color:var(--danger);margin:8px 0 0">{authErr}</p>{/if}
    </div>
  {/if}

  {#if error}
    <div class="card constrain">{error}</div>
  {/if}

  {#if tabLinkErr}
    <div class="card constrain" role="alert"><strong><Icon name="warn" /> {tabLinkErr}</strong></div>
  {/if}

  {#if tabs.length > 0}
    <div class="tabstrip constrain" role="tablist" aria-label="Browser tabs">
      {#each tabs as t}
        <button
          role="tab"
          aria-selected={t.id === viewId}
          class="tabpill"
          class:active={t.id === viewId}
          class:needs-human={t.handover}
          class:is-recent={isRecent(t) && busy !== 'newtab'}
          title={`${t.title || t.url || `Tab ${t.id}`}${t.owner ? ` — owned by agent session ${t.owner}` : ''}${isRecent(t) ? ` — agent ${t.last_action || 'activity'} just now` : ''}`}
          on:click={() => t.id !== viewId && viewTab(t.id)}
          on:mousedown={(e) => {
            if (e.button === 1) {
              e.preventDefault();
              closeTab(t.id);
            }
          }}>
          {#if isRecent(t) && busy !== 'newtab'}<span class="activitydot" title={`Agent ${t.last_action || 'worked'} here just now`} aria-hidden="true"></span>{/if}
          {#if t.owner}<span class="tabowner" title={`Agent session ${t.owner}`}>{t.owner}</span>{/if}
          <span class="tabtitle">{t.title || t.url || `Tab ${t.id}`}</span>
          {#if t.handover}<span class="tabflag" title="Needs human">!</span>{/if}
          <span
            class="tabclose"
            role="button"
            aria-label="Close tab {t.id}"
            title="Close tab (agents lose control of it)"
            on:click|stopPropagation={() => closeTab(t.id)}
            on:mousedown|stopPropagation={() => {}}>×</span>
        </button>
      {/each}
      <button class="tabnew" on:click={newTab} disabled={busy === 'newtab'} title="New tab" aria-label="New tab"><Icon name="plus" /></button>
    </div>
  {/if}

  {#if browserDead}
    <div class="banner constrain" role="alert" style="border-color:var(--danger)">
      <strong><Icon name="warn" /> Browser disconnected</strong>
      <p>{browserHint || 'The browser stopped answering (common after macOS sleep / lid-close). Screenshots fail until it is relaunched.'}</p>
      <p class="muted mono">One click relaunches the same engine in place — no need to switch System ↔ Cloak back and forth. Open tabs reset.</p>
      <div class="row">
        <button on:click={recoverBrowser} disabled={recovering}>
          {recovering ? 'Relaunching…' : 'Restart browser'}
        </button>
        <button class="ghost" on:click={checkBrowserHealth}>Recheck</button>
      </div>
    </div>
  {/if}

  <div class="card constrain">
    <div class="row browserbar">
      <button class="iconplain" on:click={() => nav('back')} title="Back"><Icon name="arrow-left" /></button>
      <button class="iconplain" on:click={() => nav('reload')} title="Reload"><Icon name="reload" /></button>
      <button class="iconplain" on:click={() => nav('forward')} title="Forward"><Icon name="arrow-right" /></button>
      {#if status?.url && !status.url.startsWith('about:') && !status.url.startsWith('chrome:') && !status.url.startsWith('chrome-error')}
        <a class="iconplain" href={status.url} target="_blank" rel="noreferrer" title="Open this page in your own browser">
          <Icon name="external" />
        </a>
      {:else}
        <span class="iconplain is-disabled" title="Nothing to open — this tab is blank">
          <Icon name="external" />
        </span>
      {/if}
      <div class="omniboxwrap">
        <input
          id="addr-bar"
          class="omnibox"
          type="text"
          placeholder="Type a URL or search…"
          bind:value={openUrl}
          disabled={busy === 'open'}
          on:focus={addrFocus}
          on:mouseup={addrMouseUp}
          on:blur={addrBlur}
          on:input={() => {
            histOpen = true;
            histActive = -1;
          }}
          on:keydown={addrKeydown}
          role="combobox"
          aria-expanded={histOpen && histItems.length > 0}
          aria-controls="addr-hist"
          aria-autocomplete="list"
          autocomplete="off"
          autocorrect="off"
          autocapitalize="off"
          spellcheck="false" />
        {#if histOpen && histItems.length > 0}
          <ul id="addr-hist" class="histdrop" role="listbox" aria-label="Browse history">
            {#each histItems as h, i}
              <li role="option" aria-selected={i === histActive} class:active={i === histActive}>
                <button
                  class="histitem"
                  title={h}
                  on:mousedown={(e) => e.preventDefault()}
                  on:click={() => pickHistory(h)}>
                  <span class="histurl">{h}</span>
                </button>
                <button
                  class="histdel"
                  title="Remove from history"
                  aria-label="Remove {h} from history"
                  on:mousedown={(e) => {
                    e.preventDefault();
                    e.stopPropagation();
                  }}
                  on:click|stopPropagation={() => deleteHistoryItem(h)}>×</button>
              </li>
            {/each}
          </ul>
        {/if}
      </div>
      <button class="iconplain gearbtn" on:click={toggleSettings} title="Settings — appearance and browser" aria-label="Settings" aria-expanded={settingsOpen}>
        <Icon name="gear" />
      </button>
      {#if settingsOpen}
        <div class="settingspop" role="dialog" aria-label="Settings">
          <div class="setsect">
            <div class="sethead">Appearance</div>
            <div class="row">
              <button class="ghost seg" aria-pressed={theme === 'dark'} on:click={() => setTheme('dark')}>Dark</button>
              <button class="ghost seg" aria-pressed={theme === 'light'} on:click={() => setTheme('light')}>Light</button>
            </div>
          </div>
          <div class="setsect">
            <div class="sethead row" style="justify-content:space-between">
              <span>Browser</span>
              <button class="ghost mini" on:click={loadBrowsers} disabled={browsersLoading} title="Refresh browser list">{browsersLoading ? '…' : 'Refresh'}</button>
            </div>
            {#if browsers}
              <p class="muted mono setcurrent">In use: {browsers.current.kind === 'cloak' ? 'CloakBrowser' : 'System Chrome'} — {browsers.current.version ?? browsers.current.path ?? 'unknown'}</p>
              <div class="browrow">
                <div>
                  <strong>System Chrome</strong>
                  <div class="muted mono">{browsers.system.version ?? browsers.system.path ?? 'not found'}</div>
                </div>
                <button
                  class="mini"
                  disabled={busy === 'browserswitch' || !browsers.system.path || browsers.current.path === browsers.system.path}
                  on:click={() => switchBrowser('system')}>
                  {browsers.current.path === browsers.system.path ? 'Active' : busy === 'browserswitch' ? 'Switching…' : 'Switch'}
                </button>
              </div>
              {#each browsers.cloak as c}
                <div class="browrow">
                  <div>
                    <strong>CloakBrowser {c.version}</strong>
                    <div class="muted mono">stealth Chromium (free build)</div>
                  </div>
                  <button
                    class="mini"
                    disabled={busy === 'browserswitch' || browsers.current.path === c.path}
                    on:click={() => switchBrowser('cloak', c.version)}>
                    {browsers.current.path === c.path ? 'Active' : busy === 'browserswitch' ? 'Switching…' : 'Switch'}
                  </button>
                </div>
              {/each}
              {#if !browsers.cloak.some((c) => c.version === cloakTargetVersion()) && cloakTargetVersion()}
                <div class="browrow">
                  <div>
                    <strong>CloakBrowser {cloakTargetVersion()}</strong>
                    <div class="muted mono">stealth Chromium (free build) — not downloaded</div>
                  </div>
                  {#if ['downloading', 'verifying', 'extracting'].includes(browsers.download.phase)}
                    <div class="dlwrap">
                      <div class="dlbar">
                        <div
                          class="dlfill"
                          style={dlPct(browsers.download) !== null ? `width:${dlPct(browsers.download)}%` : 'width:30%'}>
                        </div>
                      </div>
                      <div class="muted mono">
                        {#if dlPct(browsers.download) !== null}{dlPct(browsers.download)}% · {/if}{fmtMB(browsers.download.received)}{#if browsers.download.total} / {fmtMB(browsers.download.total)}{/if} · {browsers.download.phase}…
                      </div>
                    </div>
                  {:else}
                    <button class="mini" disabled={busy === 'cloakdl'} on:click={startCloakDownload}>
                      <Icon name="download" /> {busy === 'cloakdl' ? 'Starting…' : 'Download'}
                    </button>
                  {/if}
                </div>
              {/if}
              {#if browsers.download.phase === 'error'}
                <p class="mono" style="color:var(--danger);margin:6px 0 0"><Icon name="warn" /> {browsers.download.message}</p>
              {/if}
              <p class="muted setnote">Switching relaunches the browser in place — open tabs reset, logins persist per browser (System Chrome and CloakBrowser keep separate profiles).</p>
            {:else if browsersErr}
              <p class="mono" style="color:var(--danger);margin:6px 0 0"><Icon name="warn" /> {browsersErr}</p>
            {:else}
              <p class="muted">Loading…</p>
            {/if}
            {#if browsersErr && browsers}<p class="mono" style="color:var(--danger);margin:6px 0 0"><Icon name="warn" /> {browsersErr}</p>{/if}
          </div>
        </div>
      {/if}
    </div>
  </div>

  <div class="card constrain">
    {#if !kurisu}
      <div class="row" style="justify-content:flex-end">
        {#if passcode && !needAuth}
          <button class="ghost" style="padding:2px 8px;font-size:12px" on:click={clearPasscode} title="Forget the saved passcode in this browser">Sign out</button>
        {/if}
        {#if locked}
          <span class="lockpill" title="You locked the browser: agents are blocked until you click Unlock"><Icon name="lock" /> LOCKED · agents blocked</span>
        {/if}
        <span class="livepill" class:locked title="Streaming screenshots"><span class="livedot"></span>LIVE</span>
      </div>
    {/if}
    <!-- Single persistent <img>: src swaps only after the new frame decodes. -->
        <div class="shotwrap" class:dim={pageLoading} class:handover-on={status?.handover?.active}
          style={status?.handover?.active ? `--handover-h:${handoverH}px` : undefined}>
          <img
            id="live-shot"
            bind:this={shotImg}
            class="shot actionable"
            src={shotUrl}
            alt="live page view"
            draggable="false"
            on:dragstart={(e) => e.preventDefault()}
            on:pointerdown={onShotPointerDown}
            on:pointermove={onShotPointerMove}
            on:pointerup={onShotPointerUp}
            on:load={measureShot} />
          {#if cursorPct}
            {#key cursorPct.key}
              <div class="cursorlayer" aria-hidden="true">
                <div class="fakecursor" style="left:{cursorPct.x}%;top:{cursorPct.y}%">
                  <svg viewBox="0 0 24 24" width="22" height="22"><path d="M5 3l14 7.5-6.2 1.8L9.5 18.5z" fill="#111" stroke="#fff" stroke-width="1.6" stroke-linejoin="round" /></svg>
                  <span class="ripple {cursorPct.kind === 'drag' ? 'drag' : 'click'}"></span>
                </div>
              </div>
            {/key}
          {/if}
        </div>
        <div class="row" style="margin-top:8px">
          <span class="zoomgroup" role="group" aria-label="Page zoom">
            <button class="ghost" on:click={() => zoomPage('out')} disabled={busy === 'zoom'} title="Zoom out (fit more)">−</button>
            <button class="ghost zoompct" on:click={() => zoomPage('reset')} disabled={busy === 'zoom'} title="Reset zoom to 100%">{Math.round((status?.zoom ?? 1) * 100)}%</button>
            <button class="ghost" on:click={() => zoomPage('in')} disabled={busy === 'zoom'} title="Zoom in">+</button>
          </span>
      <button class:ghost={!keysOn} on:click={() => (keysOn = !keysOn)} title={keysOn ? 'Keyboard capture is ON — your keystrokes go to the page. Click to turn off.' : 'Turn on keyboard capture to type into the page.'}>
        <Icon name="keyboard" /> {keysOn ? 'Keys: ON' : 'Keys: off'}
      </button>
      <button class:ghost={!lowData} on:click={() => setLowData(!lowData)} aria-pressed={lowData}
        title={lowData
          ? 'Low data is ON: smaller, slower frames for slow connections. The page itself is unchanged; other full-quality viewers of this tab keep the tab at full quality.'
          : 'Low data: smaller, slower frames for slow connections (the page and its size are unchanged).'}>
        {lowData ? 'Low data: ON' : 'Low data'}
      </button>
      <button
        class="lockbtn"
        class:ghost={!locked}
        class:locked
        on:click={toggleLock}
        disabled={lockBusy || !connected}
        aria-pressed={locked}
        title={locked ? 'Locked: agents cannot control the browser. Click to unlock and let agents act again.' : 'Lock the browser so agents cannot control it while you drive it by hand.'}>
        <Icon name={locked ? 'lock' : 'unlock'} /> {locked ? 'Locked — Unlock' : 'Lock'}
      </button>
      <button class="ghost" on:click={doCopy} disabled={clipBusy === 'copy'} title="Copy selected text from the page to your clipboard">
        <Icon name="copy" /> {clipBusy === 'copy' ? 'Copying…' : 'Copy'}
      </button>
      <button class="ghost" on:click={doPaste} disabled={clipBusy === 'paste'} title="Paste your clipboard into the page at the current focus">
        <Icon name="paste" /> {clipBusy === 'paste' ? 'Pasting…' : 'Paste'}
      </button>
      {#if clipMsg}<span class="mono muted">{clipMsg}</span>{/if}
    </div>
  </div>

  {#if status?.handover?.active}
    <!-- Below the live view so the page itself stays put when a handover starts. -->
    <div class="banner handover constrain" bind:offsetHeight={handoverH}>
      <div class="handover-text" role="status">
        {#if status.handover.claimed}
          <strong><Icon name="hand" /> You're in control</strong>
        {:else}
          <strong><Icon name="bell" /> Agent needs you — human takeover</strong>
        {/if}
        <span class="handover-msg">{status.handover.message}</span>
        <span class="muted mono handover-hint">Click / type in the view above, then return control.</span>
      </div>
      <div class="row handover-actions">
        <button on:click={handoverDone} disabled={busy === 'done'}>
          {busy === 'done' ? 'Returning…' : 'Done — return to agent'}
        </button>
        <button class="ghost" on:click={refreshShot}>Refresh view</button>
      </div>
    </div>
  {/if}

  {#if pasteOpen}
    <div class="card constrain" role="dialog" aria-label="Paste into page">
      <strong>Paste into the page</strong>
      <p class="muted">Direct clipboard read isn't available on this URL (it needs localhost or https) — paste (Ctrl+V) your text below instead.</p>
      <textarea
        id="paste-area"
        rows="4"
        placeholder="Paste your text here…"
        bind:value={pasteText}
        on:keydown={(e) => {
          if (e.key === 'Escape') pasteOpen = false;
          else if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) submitPasteDialog();
        }}></textarea>
      <div class="row" style="margin-top:8px">
        <button on:click={submitPasteDialog} disabled={!pasteText || clipBusy === 'paste'}>
          {clipBusy === 'paste' ? 'Pasting…' : 'Paste into page'}
        </button>
        <button class="ghost" on:click={() => (pasteOpen = false)}>Cancel</button>
        <span class="muted mono">Ctrl+Enter also submits</span>
      </div>
    </div>
  {/if}

  {#if copyOpen}
    <div class="card constrain" role="dialog" aria-label="Copy from page">
      <strong>Copy this text</strong>
      <p class="muted">Direct clipboard write isn't available on this URL — select all (Ctrl+A) and copy (Ctrl+C) below.</p>
      <textarea
        id="copy-area"
        rows="4"
        readonly
        value={copyText}
        on:focus={(e) => (e.currentTarget as HTMLTextAreaElement).select()}></textarea>
      <div class="row" style="margin-top:8px">
        <button class="ghost" on:click={() => (copyOpen = false)}>Done</button>
      </div>
    </div>
  {/if}

  <details class="card collapsible constrain">
    <summary>
      <strong>Snapshot (agent view)</strong>
      <span class="muted mono">{snapshot.length ? `${snapshot.length} elements` : ''}</span>
    </summary>
    <div class="row" style="justify-content:flex-end;margin-bottom:8px">
      <button class="ghost" on:click={loadSnapshot} disabled={snapLoading}>{snapLoading ? '…' : 'Refresh'}</button>
    </div>
    {#if snapshot.length === 0}
      <p class="muted">No elements yet — open a page, then refresh.</p>
    {:else}
      <table class="snap">
        <thead><tr><th>ref</th><th>element</th><th></th></tr></thead>
        <tbody>
          {#each snapshot.slice(0, 60) as el}
            <tr>
              <td class="mono">[{el.ref}]</td>
              <td>{el.tag} “{el.name}”</td>
                  <td class="mono" style="white-space:nowrap">
                    <button class="mini" on:click={() => elClick(el.ref)} disabled={busy === `click${el.ref}`}>click</button>
                    {#if ['input', 'textarea'].includes(el.tag)}
                      <button class="mini ghost" on:click={() => { typingRef = typingRef === el.ref ? null : el.ref; typeText = ''; }}>type</button>
                    {/if}
                    {#if el.tag === 'select' && el.options?.length}
                      <select
                        class="rowsel"
                        value={el.options.find((o) => o.selected)?.value ?? ''}
                        disabled={busy === `select${el.ref}`}
                        on:change={(e) => elSelect(el.ref, (e.target as HTMLSelectElement).value)}>
                        {#each el.options as o}
                          <option value={o.value} selected={o.selected}>{o.text || o.value}</option>
                        {/each}
                      </select>
                    {/if}
                  </td>
            </tr>
            {#if typingRef === el.ref}
              <tr>
                <td></td>
                <td colspan="2">
                  <div class="row">
                    <input
                      type="text"
                      placeholder="type into [{el.ref}]…"
                      bind:value={typeText}
                      on:keydown={(e) => { if (e.key === 'Enter') elType(el.ref, false); }} />
                  </div>
                  <div class="row" style="margin-top:6px">
                    <button class="mini" on:click={() => elType(el.ref, false)} disabled={busy === `type${el.ref}`}>Send</button>
                    <button class="mini ghost" on:click={() => elType(el.ref, true)} disabled={busy === `type${el.ref}`}>Send + Enter ⏎</button>
                  </div>
                      {#if typeErr}<p class="mono" style="color:var(--danger);margin:6px 0 0"><Icon name="warn" /> {typeErr}</p>{/if}
                </td>
              </tr>
            {/if}
          {/each}
        </tbody>
      </table>
      {#if snapshot.length > 60}<p class="muted">… +{snapshot.length - 60} more (CLI shows all)</p>{/if}
    {/if}
    {#if snapHint}<p class="muted mono">{snapHint}</p>{/if}
  </details>

  <details class="card collapsible constrain">
    <summary><strong>Action log</strong></summary>
    <ul class="log mono">
      {#each [...log].reverse().slice(0, 15) as e}
        <li>{e.at} · {e.action} {e.detail}</li>
      {/each}
    </ul>
  </details>

  <details class="card collapsible constrain">
    <summary><strong>Agent CLI cheatsheet</strong></summary>
    <p class="muted mono" style="margin:0">
      lb open &lt;url&gt; · lb snapshot · lb click &lt;ref&gt; · lb type &lt;ref&gt; &lt;text&gt; · lb handover "msg"
    </p>
  </details>
</div>
