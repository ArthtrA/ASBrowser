(() => {
  if (window !== window.top) return;
  if (window.__ASB_INIT__) return;
  window.__ASB_INIT__ = true;

  // Private per-session 128-bit IPC authentication token (never exposed on window).
  const IPC_TOKEN = "__ASB_IPC_TOKEN__";
  const _rawPostIpc =
    window.ipc && typeof window.ipc.postMessage === 'function'
      ? window.ipc.postMessage.bind(window.ipc)
      : null;

  const isLocalAsbHost =
    location.hostname === '127.0.0.1' || location.hostname === 'localhost';
  const isExternalWeb =
    (location.protocol === 'http:' || location.protocol === 'https:') && !isLocalAsbHost;

  // Lock down global `window.ipc` on external websites so untrusted page scripts
  // cannot directly invoke native host IPC messages.
  if (isExternalWeb) {
    try {
      Object.defineProperty(window, 'ipc', {
        value: undefined,
        writable: false,
        configurable: false,
      });
    } catch {}
  }

  function sendIpc(payload) {
    if (!_rawPostIpc) return false;
    try {
      _rawPostIpc(JSON.stringify({ ...payload, token: IPC_TOKEN }));
      return true;
    } catch {
      return false;
    }
  }

  // 0. ASB Unlimited Virtual Blob Engine
  // Bypasses Chromium's hardcoded ~500 MB BlobMemoryController limit (net::ERR_BLOB_OUT_OF_MEMORY)
  // by keeping large blobs & all .slice() views out of Chromium's BlobRegistry and serving
  // URL.createObjectURL() slices directly from ASB's multi-GB in-process Rust RAM store.
  (function installAsbBlobEngine() {
    const NativeBlob = window.Blob;
    const NativeURL = window.URL;
    if (!NativeBlob || !NativeURL || typeof NativeURL.createObjectURL !== 'function') return;
    const NativeCreateObjURL = NativeURL.createObjectURL.bind(NativeURL);
    const NativeRevokeObjURL = NativeURL.revokeObjectURL.bind(NativeURL);
    const NativeFetch = window.fetch.bind(window);
    const NativeResponse = window.Response;
    const textEnc = new TextEncoder();
    const textDec = new TextDecoder();

    const BLOB_NS = Date.now().toString(36) + '_' + Math.random().toString(36).slice(2, 8);
    let blobSeq = 0;
    let urlSeq = 0;
    let nativeBlobEstimate = 0;
    let asbBlobCount = 0;
    const LARGE_THRESHOLD = 4 * 1024 * 1024;   // 4 MB
    const SPILL_THRESHOLD = 32 * 1024;          // 32 KB once native blobs pass 128 MB
    const NATIVE_SPILL_AT = 128 * 1024 * 1024;  // 128 MB
    const UPLOAD_BATCH = 4 * 1024 * 1024;       // 4 MB per loopback POST chunk

    function normalizeMime(t) {
      if (t == null) return '';
      const s = String(t);
      for (let i = 0; i < s.length; i++) {
        const c = s.charCodeAt(i);
        if (c < 0x20 || c > 0x7e) return '';
      }
      return s.toLowerCase();
    }

    function createRoot(chunks) {
      const offsets = new Array(chunks.length);
      let totalLen = 0;
      for (let i = 0; i < chunks.length; i++) {
        offsets[i] = totalLen;
        totalLen += chunks[i].byteLength;
      }
      return {
        id: isLocalAsbHost ? `${BLOB_NS}_${++blobSeq}` : null,
        chunks,
        offsets,
        totalLen,
        uploadStarted: false,
      };
    }

    function ensureUploaded(root) {
      if (!isLocalAsbHost || !root.id || root.uploadStarted) return;
      root.uploadStarted = true;
      (async () => {
        try {
          let batch = [];
          let batchLen = 0;
          const flush = async () => {
            if (batchLen === 0) return;
            let payload;
            if (batch.length === 1) {
              payload = batch[0];
            } else {
              payload = new Uint8Array(batchLen);
              let off = 0;
              for (let j = 0; j < batch.length; j++) {
                payload.set(batch[j], off);
                off += batch[j].byteLength;
              }
            }
            batch = [];
            batchLen = 0;
            await NativeFetch(`/__asb/blob/chunk?id=${encodeURIComponent(root.id)}`, {
              method: 'POST',
              body: payload,
            });
          };
          for (let i = 0; i < root.chunks.length; i++) {
            const c = root.chunks[i];
            if (c.byteLength === 0) continue;
            if (batchLen > 0 && batchLen + c.byteLength > UPLOAD_BATCH) {
              await flush();
            }
            if (c.byteLength >= UPLOAD_BATCH) {
              for (let p = 0; p < c.byteLength; p += UPLOAD_BATCH) {
                await NativeFetch(`/__asb/blob/chunk?id=${encodeURIComponent(root.id)}`, {
                  method: 'POST',
                  body: c.subarray(p, Math.min(c.byteLength, p + UPLOAD_BATCH)),
                });
              }
            } else {
              batch.push(c);
              batchLen += c.byteLength;
            }
          }
          await flush();
          await NativeFetch(`/__asb/blob/finish?id=${encodeURIComponent(root.id)}`, {
            method: 'POST',
          });
        } catch {}
      })();
    }

    function findChunkIndex(offsets, pos) {
      let lo = 0;
      let hi = offsets.length - 1;
      while (lo <= hi) {
        const mid = (lo + hi) >>> 1;
        if (offsets[mid] <= pos) lo = mid + 1;
        else hi = mid - 1;
      }
      return Math.max(0, hi);
    }

    class AsbBigBlob extends NativeBlob {
      constructor(root, off, len, type) {
        super([], { type });
        this._root = root;
        this._off = off;
        this._len = len;
        this._type = type;
        asbBlobCount++;
      }

      get size() {
        return this._len;
      }

      get type() {
        return this._type;
      }

      _copyRange() {
        const out = new Uint8Array(this._len);
        if (this._len === 0 || this._root.chunks.length === 0) return out;
        const { chunks, offsets } = this._root;
        let cur = this._off;
        const end = this._off + this._len;
        let dst = 0;
        let ci = findChunkIndex(offsets, cur);
        while (cur < end && ci < chunks.length) {
          const ch = chunks[ci];
          const cs = offsets[ci];
          const ce = cs + ch.byteLength;
          const takeStart = cur - cs;
          const takeEnd = Math.min(end, ce) - cs;
          if (takeEnd > takeStart) {
            out.set(ch.subarray(takeStart, takeEnd), dst);
            dst += takeEnd - takeStart;
            cur = cs + takeEnd;
          }
          ci++;
        }
        return out;
      }

      _viewChunks() {
        const res = [];
        if (this._len === 0 || this._root.chunks.length === 0) return res;
        const { chunks, offsets } = this._root;
        let cur = this._off;
        const end = this._off + this._len;
        let ci = findChunkIndex(offsets, cur);
        while (cur < end && ci < chunks.length) {
          const ch = chunks[ci];
          const cs = offsets[ci];
          const ce = cs + ch.byteLength;
          const takeStart = cur - cs;
          const takeEnd = Math.min(end, ce) - cs;
          if (takeEnd > takeStart) {
            res.push(takeStart === 0 && takeEnd === ch.byteLength ? ch : ch.subarray(takeStart, takeEnd));
            cur = cs + takeEnd;
          }
          ci++;
        }
        return res;
      }

      slice(start = 0, end = this._len, contentType = '') {
        const len = this._len;
        const relStart = start == null ? 0 : Number(start) || 0;
        const relEnd = end == null ? len : Number(end) || 0;
        const s = relStart < 0 ? Math.max(len + relStart, 0) : Math.min(relStart, len);
        const e = relEnd < 0 ? Math.max(len + relEnd, 0) : Math.min(relEnd, len);
        const span = Math.max(0, e - s);
        return new AsbBigBlob(this._root, this._off + s, span, normalizeMime(contentType));
      }

      async arrayBuffer() {
        return this._copyRange().buffer;
      }

      async bytes() {
        return this._copyRange();
      }

      async text() {
        return textDec.decode(this._copyRange());
      }

      stream() {
        const views = this._viewChunks();
        let idx = 0;
        let off = 0;
        const STEP = 1024 * 1024;
        return new ReadableStream({
          pull(controller) {
            while (idx < views.length) {
              const v = views[idx];
              if (off < v.byteLength) {
                const next = Math.min(v.byteLength, off + STEP);
                controller.enqueue(v.slice(off, next));
                off = next;
                return;
              }
              idx++;
              off = 0;
            }
            controller.close();
          },
        });
      }

      _toNativeBlob() {
        return new NativeBlob(this._viewChunks(), { type: this._type });
      }
    }

    function AsbBlobCtor(blobParts = [], options = {}) {
      const mime = options && options.type != null ? normalizeMime(options.type) : '';
      if (!blobParts || typeof blobParts[Symbol.iterator] !== 'function') {
        return new NativeBlob(blobParts, options);
      }
      const parts = Array.isArray(blobParts) ? blobParts : Array.from(blobParts);
      if (parts.length === 0) {
        return new NativeBlob([], options);
      }
      if (parts.length === 1 && parts[0] instanceof AsbBigBlob) {
        return parts[0].slice(0, parts[0].size, mime);
      }

      let hasAsb = false;
      let hasForeignBlob = false;
      let estBytes = 0;
      for (let i = 0; i < parts.length; i++) {
        const p = parts[i];
        if (p instanceof AsbBigBlob) {
          hasAsb = true;
          estBytes += p.size;
        } else if (p instanceof NativeBlob) {
          hasForeignBlob = true;
          estBytes += p.size;
        } else if (p instanceof ArrayBuffer) {
          estBytes += p.byteLength;
        } else if (ArrayBuffer.isView(p)) {
          estBytes += p.byteLength;
        } else {
          estBytes += String(p).length * 2;
        }
      }

      if (hasForeignBlob) {
        if (hasAsb) {
          const converted = parts.map((p) => (p instanceof AsbBigBlob ? p._toNativeBlob() : p));
          return new NativeBlob(converted, options);
        }
        return new NativeBlob(parts, options);
      }

      const threshold = nativeBlobEstimate >= NATIVE_SPILL_AT ? SPILL_THRESHOLD : LARGE_THRESHOLD;
      if (!hasAsb && estBytes < threshold) {
        nativeBlobEstimate += estBytes;
        return new NativeBlob(parts, options);
      }

      const chunks = [];
      for (let i = 0; i < parts.length; i++) {
        const p = parts[i];
        if (p instanceof AsbBigBlob) {
          const vs = p._viewChunks();
          for (let j = 0; j < vs.length; j++) chunks.push(vs[j]);
        } else if (p instanceof ArrayBuffer) {
          chunks.push(new Uint8Array(p).slice());
        } else if (ArrayBuffer.isView(p)) {
          chunks.push(new Uint8Array(p.buffer, p.byteOffset, p.byteLength).slice());
        } else {
          chunks.push(textEnc.encode(String(p)));
        }
      }
      const root = createRoot(chunks);
      if (isLocalAsbHost && root.totalLen >= LARGE_THRESHOLD) {
        ensureUploaded(root);
      }
      return new AsbBigBlob(root, 0, root.totalLen, mime);
    }

    AsbBlobCtor.prototype = NativeBlob.prototype;
    Object.defineProperty(AsbBlobCtor, Symbol.hasInstance, {
      value: (inst) => inst instanceof NativeBlob,
    });
    window.Blob = AsbBlobCtor;

    NativeURL.createObjectURL = function (obj) {
      if (obj instanceof AsbBigBlob) {
        if (isLocalAsbHost && obj._root.id) {
          ensureUploaded(obj._root);
          const mime = obj._type || 'application/octet-stream';
          return `${location.origin}/__asb/blob/get?id=${encodeURIComponent(obj._root.id)}&start=${obj._off}&end=${obj._off + obj._len}&type=${encodeURIComponent(mime)}&u=${++urlSeq}`;
        }
        return NativeCreateObjURL(obj._toNativeBlob());
      }
      return NativeCreateObjURL(obj);
    };

    NativeURL.revokeObjectURL = function (url) {
      if (typeof url === 'string' && url.includes('/__asb/blob/get?')) {
        return;
      }
      return NativeRevokeObjURL(url);
    };

    if (NativeResponse) {
      // Use a Proxy on NativeResponse (NOT `class extends`) so `Response.prototype === NativeResponse.prototype`
      // and `fetch()`'s native `Response` objects ALWAYS pass `resp instanceof Response`
      // (required by RisuBard's plugin/iframe RPC serializer and structured clone bridges).
      window.Response = new Proxy(NativeResponse, {
        construct(target, args, newTarget) {
          if (args.length > 0 && args[0] instanceof AsbBigBlob) {
            const nextArgs = args.slice();
            nextArgs[0] = args[0].stream();
            return Reflect.construct(target, nextArgs, target);
          }
          return Reflect.construct(target, args, newTarget === window.Response ? target : newTarget);
        },
      });
    }

    window.fetch = function (input, init) {
      if (init && init.body instanceof AsbBigBlob) {
        return NativeFetch(input, Object.assign({}, init, { body: init.body._copyRange() }));
      }
      return NativeFetch(input, init);
    };

    if (window.XMLHttpRequest && XMLHttpRequest.prototype.send) {
      const origXhrSend = XMLHttpRequest.prototype.send;
      XMLHttpRequest.prototype.send = function (body) {
        return origXhrSend.call(this, body instanceof AsbBigBlob ? body._copyRange() : body);
      };
    }

    if (window.FileReader) {
      for (const m of ['readAsArrayBuffer', 'readAsDataURL', 'readAsText', 'readAsBinaryString']) {
        const orig = FileReader.prototype[m];
        if (typeof orig === 'function') {
          FileReader.prototype[m] = function (blob, ...rest) {
            return orig.call(this, blob instanceof AsbBigBlob ? blob._toNativeBlob() : blob, ...rest);
          };
        }
      }
    }

    if (window.IDBObjectStore) {
      function materializeForIdb(val, seen) {
        if (val instanceof AsbBigBlob) return val._toNativeBlob();
        if (!val || typeof val !== 'object') return val;
        if (val instanceof NativeBlob || ArrayBuffer.isView(val) || val instanceof ArrayBuffer || val instanceof Date || val instanceof RegExp) {
          return val;
        }
        if (seen.has(val)) return seen.get(val);
        if (Array.isArray(val)) {
          let changed = false;
          const out = new Array(val.length);
          seen.set(val, out);
          for (let i = 0; i < val.length; i++) {
            const nv = materializeForIdb(val[i], seen);
            if (nv !== val[i]) changed = true;
            out[i] = nv;
          }
          return changed ? out : val;
        }
        const proto = Object.getPrototypeOf(val);
        if (proto === Object.prototype || proto === null) {
          let changed = false;
          const out = {};
          seen.set(val, out);
          const keys = Object.keys(val);
          for (let i = 0; i < keys.length; i++) {
            const k = keys[i];
            const nv = materializeForIdb(val[k], seen);
            if (nv !== val[k]) changed = true;
            out[k] = nv;
          }
          return changed ? out : val;
        }
        return val;
      }

      for (const m of ['put', 'add']) {
        const orig = IDBObjectStore.prototype[m];
        if (typeof orig === 'function') {
          IDBObjectStore.prototype[m] = function (value, ...rest) {
            const v = asbBlobCount > 0 ? materializeForIdb(value, new WeakMap()) : value;
            return orig.call(this, v, ...rest);
          };
        }
      }
    }

    if (isLocalAsbHost) {
      window.addEventListener('pagehide', () => {
        if (blobSeq > 0) {
          try {
            navigator.sendBeacon(`/__asb/blob/clear?ns=${encodeURIComponent(BLOB_NS + '_')}`);
          } catch {}
        }
      });
    }
  })();

  const state = {
    turboCss: true,
    blurKiller: false,
    clickTrace: false,
    addrOpen: false,    // Default COLLAPSED — hover top edge (5px) or press Ctrl+L / Alt+D / F6
    hudVisible: false,  // Default OFF — press F1
    hudCollapsed: false,
    logsOpen: false,    // Default OFF — press F2
    logFilter: 'ALL',
    longTasks: 0,
    jsLogs: [],
    proxyLogs: [],
  };

  function tsNow() {
    return new Date().toTimeString().slice(0, 8);
  }

  function safeStr(v) {
    if (typeof v === 'string') return v;
    if (v instanceof Error) return v.stack || v.message || String(v);
    try { return JSON.stringify(v); } catch { return String(v); }
  }

  const pendingUpload = [];
  function pushJsLog(level, tag, msg) {
    const line = `[${tsNow()}][${level}][${tag}] ${msg}`;
    state.jsLogs.push({ level, tag, line });
    if (state.jsLogs.length > 400) state.jsLogs.shift();
    if (isLocalAsbHost && (level === 'ERR' || level === 'WARN' || tag === 'CLICK')) {
      pendingUpload.push(`[${level}][${tag}] ${msg}`);
    }
  }

  if (isLocalAsbHost) {
    setInterval(() => {
      if (pendingUpload.length === 0) return;
      const batch = pendingUpload.splice(0, 20).join('\n');
      fetch('/__asb/client-log', {
        method: 'POST',
        headers: { 'Content-Type': 'text/plain' },
        body: batch,
        keepalive: true,
      }).catch(() => {});
    }, 1000);
  }

  const origErr = console.error.bind(console);
  const origWarn = console.warn.bind(console);
  console.error = (...args) => {
    pushJsLog('ERR', 'CONSOLE', args.map(safeStr).join(' '));
    return origErr(...args);
  };
  console.warn = (...args) => {
    pushJsLog('WARN', 'CONSOLE', args.map(safeStr).join(' '));
    return origWarn(...args);
  };
  window.addEventListener('error', (e) => {
    pushJsLog('ERR', 'WINDOW', `${e.message} @ ${e.filename}:${e.lineno}:${e.colno}`);
  });
  window.addEventListener('unhandledrejection', (e) => {
    pushJsLog('ERR', 'PROMISE', safeStr(e.reason));
  });

  window.addEventListener('pointerdown', (e) => {
    if (!state.clickTrace) return;
    const t = e.target;
    const desc = t
      ? `${t.tagName}${t.id ? '#' + t.id : ''}${typeof t.className === 'string' && t.className ? '.' + t.className.trim().split(/\s+/).slice(0, 3).join('.') : ''}`
      : 'null';
    pushJsLog('INFO', 'CLICK', `(${Math.round(e.clientX)},${Math.round(e.clientY)}) -> ${desc}`);
  }, true);

  // 1. Safe CSS Optimizer (targets ONLY RisuBard chat rows when present)
  const styleEl = document.createElement('style');
  styleEl.id = 'asb-turbo-css';

  function applyStyles() {
    let css = '';
    if (state.turboCss) {
      css += `
        [data-chat-index] {
          content-visibility: auto;
          contain-intrinsic-size: auto 280px;
          contain: layout style;
        }
      `;
    }
    if (state.blurKiller) {
      css += `
        * {
          backdrop-filter: none !important;
          -webkit-backdrop-filter: none !important;
        }
      `;
    }
    styleEl.textContent = css;
  }

  function ensureStyleAttached() {
    if (!styleEl.isConnected) {
      (document.head || document.documentElement).appendChild(styleEl);
    }
    applyStyles();
  }

  // 2. Async Image Decoding (safe for Twine/Canvas games)
  function optimizeImage(img) {
    if (!img || img.dataset.asbOpt) return;
    img.dataset.asbOpt = '1';
    try {
      if (img.decoding !== 'async') img.decoding = 'async';
      const src = img.getAttribute('src') || '';
      if (src.startsWith('/api/asset/') && !img.hasAttribute('loading')) {
        img.loading = 'lazy';
      }
    } catch {}
  }

  const imgObserver = new MutationObserver((mutations) => {
    for (let i = 0; i < mutations.length; i++) {
      const added = mutations[i].addedNodes;
      for (let j = 0; j < added.length; j++) {
        const node = added[j];
        if (node.nodeType !== 1) continue;
        if (node.tagName === 'IMG') {
          optimizeImage(node);
        } else if (node.querySelectorAll) {
          const imgs = node.querySelectorAll('img');
          for (let k = 0; k < imgs.length; k++) optimizeImage(imgs[k]);
        }
      }
    }
  });

  // 3. Long Task Observer
  try {
    const po = new PerformanceObserver((list) => {
      state.longTasks += list.getEntries().length;
    });
    po.observe({ entryTypes: ['longtask'] });
  } catch {}

  // 4. Lightweight FPS Sampler (only active while HUD is ON via F1)
  const frameSamples = [];
  let lastFrame = 0;
  let rafActive = false;
  function rafLoop(now) {
    if (!state.hudVisible) {
      rafActive = false;
      return;
    }
    if (lastFrame > 0) {
      const dt = now - lastFrame;
      if (dt > 0 && dt < 1000) {
        frameSamples.push(dt);
        if (frameSamples.length > 180) frameSamples.shift();
      }
    }
    lastFrame = now;
    requestAnimationFrame(rafLoop);
  }
  function ensureRaf() {
    if (state.hudVisible && !rafActive) {
      rafActive = true;
      lastFrame = 0;
      requestAnimationFrame(rafLoop);
    }
  }

  function displayAddressText() {
    if (location.hostname === '127.0.0.1' && location.port === '17770') {
      if (location.pathname === '/__asb/warn') {
        return new URLSearchParams(location.search).get('target') || '';
      }
      return '';
    }
    if (location.hostname === '127.0.0.1' && location.port === '7778') {
      return 'http://localhost:7777' + location.pathname + location.search;
    }
    return location.href;
  }

  // Bind buttons on the local ASB External-Site Warning Interstitial using our private IPC token.
  function bindWarningPageButtons() {
    if (location.hostname === '127.0.0.1' && location.port === '17770' && location.pathname === '/__asb/warn') {
      const target = new URLSearchParams(location.search).get('target') || '';
      const btnHome = document.getElementById('btn-home');
      const btnProceed = document.getElementById('btn-proceed');
      if (btnHome) btnHome.onclick = () => sendIpc({ cmd: 'home' });
      if (btnProceed && target) {
        btnProceed.onclick = () => sendIpc({ cmd: 'proceed_external', target });
      }
    }
  }

  // 5. Shadow-DOM Isolated ASB Chrome: Collapsible Address Bar + F1 HUD + F2 Logs
  function mountAsbOverlay() {
    if (document.getElementById('asb-hud-host')) return;
    const host = document.createElement('div');
    host.id = 'asb-hud-host';
    host.style.cssText = 'position:fixed;inset:0;z-index:2147483647;pointer-events:none;';
    const shadow = host.attachShadow({ mode: 'open' });

    shadow.innerHTML = `
      <style>
        .top-trigger {
          position: fixed;
          top: 0;
          left: 0;
          right: 0;
          height: 5px;
          pointer-events: auto;
          background: transparent;
        }
        .addrbar {
          position: fixed;
          top: 0;
          left: 0;
          right: 0;
          height: 44px;
          display: flex;
          align-items: center;
          gap: 6px;
          padding: 6px 12px;
          background: rgba(10, 14, 24, 0.92);
          border-bottom: 1px solid rgba(100, 155, 255, 0.35);
          box-shadow: 0 8px 26px rgba(0, 0, 0, 0.55);
          font-family: "Malgun Gothic", "Segoe UI", Consolas, sans-serif;
          color: #e6f0ff;
          pointer-events: auto;
          transform: translateY(-110%);
          opacity: 0;
          transition: transform 0.14s ease, opacity 0.14s ease;
        }
        .addrbar.open {
          transform: translateY(0);
          opacity: 1;
        }
        .addr-brand {
          font-family: Consolas, monospace;
          font-weight: 700;
          font-size: 12px;
          color: #7cb2ff;
          letter-spacing: 1px;
          padding: 0 4px;
          user-select: none;
        }
        .ext-badge {
          display: none;
          font-family: "Malgun Gothic", Consolas, sans-serif;
          font-size: 11px;
          font-weight: 700;
          color: #ffd166;
          background: rgba(255, 150, 50, 0.18);
          border: 1px solid rgba(255, 184, 77, 0.5);
          border-radius: 6px;
          padding: 3px 7px;
          white-space: nowrap;
          user-select: none;
        }
        .ext-badge.show { display: inline-flex; align-items: center; }
        .nav-btn {
          background: rgba(30, 40, 66, 0.85);
          color: #dce9ff;
          border: 1px solid rgba(110, 155, 255, 0.28);
          border-radius: 6px;
          height: 28px;
          min-width: 28px;
          padding: 0 8px;
          font-size: 12px;
          font-family: inherit;
          cursor: pointer;
          display: inline-flex;
          align-items: center;
          justify-content: center;
        }
        .nav-btn:hover { background: rgba(46, 63, 102, 0.95); }
        .nav-btn.on { background: #2962ff; border-color: #7cb2ff; color: #fff; }
        .addr-input {
          flex: 1;
          height: 28px;
          background: rgba(7, 10, 18, 0.92);
          color: #f0f5ff;
          border: 1px solid rgba(110, 155, 255, 0.35);
          border-radius: 7px;
          padding: 0 11px;
          font-family: Consolas, "Malgun Gothic", monospace;
          font-size: 12px;
          outline: none;
        }
        .addr-input:focus {
          border-color: #6aa4ff;
          box-shadow: 0 0 0 2px rgba(74, 138, 255, 0.25);
        }
        .addr-input::placeholder { color: rgba(160, 180, 215, 0.55); }

        .hud {
          position: fixed;
          top: 52px;
          right: 12px;
          display: none;
          pointer-events: auto;
          font-family: Consolas, "Malgun Gothic", monospace;
          font-size: 11px;
          color: #e6f0ff;
          background: rgba(10, 14, 24, 0.90);
          border: 1px solid rgba(91, 148, 255, 0.48);
          border-radius: 10px;
          padding: 7px 10px;
          box-shadow: 0 8px 24px rgba(0, 0, 0, 0.55);
          user-select: none;
          min-width: 280px;
        }
        .hud.collapsed { min-width: auto; padding: 4px 8px; }
        .row { display: flex; align-items: center; justify-content: space-between; gap: 8px; margin-bottom: 4px; }
        .row:last-child { margin-bottom: 0; }
        .title { font-weight: 700; color: #7cb2ff; letter-spacing: 0.4px; }
        .good { color: #5ef2a8; font-weight: 700; }
        .warn { color: #ffd166; font-weight: 700; }
        .bad  { color: #ff6b7a; font-weight: 700; }
        .muted { color: #95a5c6; }
        .btns { display: flex; gap: 4px; flex-wrap: wrap; margin-top: 6px; padding-top: 5px; border-top: 1px solid rgba(255,255,255,0.1); }
        .sm-btn {
          background: #1d2740;
          color: #dbe8ff;
          border: 1px solid rgba(110, 155, 255, 0.32);
          border-radius: 5px;
          padding: 2px 6px;
          font-size: 10px;
          font-family: inherit;
          cursor: pointer;
        }
        .sm-btn:hover { background: #2c3b61; }
        .sm-btn.on { background: #2962ff; border-color: #7cb2ff; color: #fff; }
        .drawer {
          position: fixed;
          left: 12px;
          right: 12px;
          bottom: 10px;
          height: 260px;
          display: none;
          flex-direction: column;
          pointer-events: auto;
          font-family: Consolas, "Malgun Gothic", monospace;
          font-size: 11px;
          background: rgba(8, 11, 19, 0.95);
          border: 1px solid rgba(91, 148, 255, 0.55);
          border-radius: 10px;
          box-shadow: 0 10px 30px rgba(0, 0, 0, 0.7);
          overflow: hidden;
        }
        .drawer.open { display: flex; }
        .drawer-head {
          display: flex;
          align-items: center;
          justify-content: space-between;
          padding: 6px 10px;
          background: rgba(18, 25, 42, 0.95);
          border-bottom: 1px solid rgba(255,255,255,0.1);
          gap: 8px;
        }
        .drawer-body {
          flex: 1;
          overflow-y: auto;
          padding: 8px 10px;
          white-space: pre-wrap;
          word-break: break-all;
          line-height: 1.45;
          user-select: text;
        }
        .line-err { color: #ff7b89; }
        .line-warn { color: #ffd166; }
        .line-info { color: #c7d9ff; }
        .toast {
          position: fixed;
          right: 16px;
          bottom: 16px;
          max-width: min(460px, 86vw);
          padding: 9px 14px;
          border-radius: 9px;
          background: rgba(10, 15, 28, 0.94);
          border: 1px solid rgba(106, 164, 255, 0.55);
          box-shadow: 0 10px 28px rgba(0, 0, 0, 0.65);
          color: #e9f2ff;
          font-family: "Malgun Gothic", "Segoe UI", Consolas, sans-serif;
          font-size: 12px;
          line-height: 1.45;
          word-break: break-all;
          pointer-events: none;
          opacity: 0;
          transform: translateY(10px);
          transition: opacity 0.18s ease, transform 0.18s ease;
        }
        .toast.show {
          opacity: 1;
          transform: translateY(0);
        }
      </style>

      <div class="top-trigger" id="top-trigger"></div>

      <div class="addrbar" id="addrbar">
        <span class="addr-brand">ASB</span>
        <span class="ext-badge" id="ext-badge" title="ASB는 일반 온라인 웹서핑용 보안 기능(Safe Browsing·광고차단)이 없습니다">⚠ 외부 웹</span>
        <button class="nav-btn" id="nav-back" title="뒤로">←</button>
        <button class="nav-btn" id="nav-fwd" title="앞으로">→</button>
        <button class="nav-btn" id="nav-reload" title="새로고침">↻</button>
        <button class="nav-btn" id="nav-home" title="ASB 홈">⌂</button>
        <input class="addr-input" id="addr-input" type="text" spellcheck="false"
               placeholder="URL (예: localhost:7777, https://...) 또는 로컬 HTML 파일 경로 입력 후 Enter" />
        <button class="nav-btn" id="nav-go" title="이동">열기</button>
        <button class="nav-btn" id="nav-file" title="로컬 HTML/Twine 파일 선택">파일</button>
        <button class="nav-btn" id="nav-fs" title="전체화면 전환 (F11 / Alt+Enter)">⛶</button>
        <button class="nav-btn" id="nav-hud" title="HUD 토글 (F1)">HUD</button>
        <button class="nav-btn" id="nav-log" title="로그 창 토글 (F2)">Logs</button>
      </div>

      <div class="hud" id="box">
        <div class="row">
          <span class="title">ASB ENGINE</span>
          <span id="fps-top" class="good">-- FPS</span>
          <div style="display:flex;gap:4px;">
            <button class="sm-btn" id="btn-logs" title="실시간 로그 열기/닫기 (F2)">Logs (F2)</button>
            <button class="sm-btn" id="btn-min" title="접기/펼치기 (F1: 숨김)">_</button>
          </div>
        </div>
        <div id="body">
          <div class="row"><span class="muted">Frame / 1% Low</span><span id="m-frame">--</span></div>
          <div class="row"><span class="muted">DOM / IMG / Stalls</span><span id="m-dom">--</span></div>
          <div class="row"><span class="muted">V8 Heap</span><span id="m-heap">--</span></div>
          <div class="row"><span class="muted">ASB RAM Cache</span><span id="m-cache">--</span></div>
          <div class="row"><span class="muted">OS EcoQoS OFF</span><span id="m-os">--</span></div>
          <div class="btns">
            <button class="sm-btn on" id="btn-turbo">Turbo CSS: ON</button>
            <button class="sm-btn" id="btn-blur">Blur Off: OFF</button>
            <button class="sm-btn" id="btn-click">Click Trace</button>
            <button class="sm-btn" id="btn-gc">GC</button>
            <button class="sm-btn" id="btn-clear">Cache Clear</button>
            <button class="sm-btn" id="btn-snap" title="IndexedDB/LocalStorage 즉시 하드링크 스냅샷 저장">Snapshot</button>
          </div>
        </div>
      </div>

      <div class="drawer" id="drawer">
        <div class="drawer-head">
          <span class="title">ASB LIVE LOGS (asb.log)</span>
          <div style="display:flex;gap:4px;">
            <button class="sm-btn on" id="f-all">ALL</button>
            <button class="sm-btn" id="f-err">ERR/WARN</button>
            <button class="sm-btn" id="f-proxy">HOST/IO</button>
            <button class="sm-btn" id="f-click">CLICKS</button>
            <button class="sm-btn" id="btn-copy">Copy</button>
            <button class="sm-btn" id="btn-clrlog">Clear</button>
            <button class="sm-btn" id="btn-closelog">X</button>
          </div>
        </div>
        <div class="drawer-body" id="log-body"></div>
      </div>

      <div class="toast" id="asb-toast"></div>
    `;

    const topTrigger = shadow.getElementById('top-trigger');
    const addrbar = shadow.getElementById('addrbar');
    const extBadge = shadow.getElementById('ext-badge');
    const addrInput = shadow.getElementById('addr-input');
    const box = shadow.getElementById('box');
    const body = shadow.getElementById('body');
    const drawer = shadow.getElementById('drawer');
    const logBody = shadow.getElementById('log-body');
    const fpsTop = shadow.getElementById('fps-top');
    const mFrame = shadow.getElementById('m-frame');
    const mDom = shadow.getElementById('m-dom');
    const mHeap = shadow.getElementById('m-heap');
    const mCache = shadow.getElementById('m-cache');
    const mOs = shadow.getElementById('m-os');
    const btnMin = shadow.getElementById('btn-min');
    const btnLogs = shadow.getElementById('btn-logs');
    const btnTurbo = shadow.getElementById('btn-turbo');
    const btnBlur = shadow.getElementById('btn-blur');
    const btnClick = shadow.getElementById('btn-click');
    const btnGc = shadow.getElementById('btn-gc');
    const btnClear = shadow.getElementById('btn-clear');
    const btnSnap = shadow.getElementById('btn-snap');
    const toastEl = shadow.getElementById('asb-toast');
    const navFs = shadow.getElementById('nav-fs');
    const navHud = shadow.getElementById('nav-hud');
    const navLog = shadow.getElementById('nav-log');

    let isWindowFullscreen = false;
    let manualFullscreen = false;
    function syncFullscreenUi(enabled) {
      isWindowFullscreen = !!enabled;
      navFs.classList.toggle('on', isWindowFullscreen);
      topTrigger.style.display = isWindowFullscreen ? 'none' : 'block';
      if (isWindowFullscreen) {
        closeAddrBar();
      }
    }
    window.addEventListener('__asb_fullscreen', (e) => {
      syncFullscreenUi(!!(e && e.detail));
    });

    function toggleFullscreen() {
      manualFullscreen = !isWindowFullscreen;
      sendIpc({ cmd: 'toggle_fullscreen' });
    }

    document.addEventListener('fullscreenchange', () => {
      const hasFsEl = !!document.fullscreenElement;
      if (hasFsEl) {
        sendIpc({ cmd: 'set_fullscreen', enabled: true });
      } else if (!manualFullscreen) {
        sendIpc({ cmd: 'set_fullscreen', enabled: false });
      }
    });

    let toastTimer = null;
    function showToast(msg) {
      if (!msg) return;
      toastEl.textContent = msg;
      toastEl.classList.add('show');
      if (toastTimer) clearTimeout(toastTimer);
      toastTimer = setTimeout(() => {
        toastEl.classList.remove('show');
      }, 4500);
    }

    window.addEventListener('__asb_toast', (e) => {
      if (e && e.detail) showToast(String(e.detail));
    });

    if (isExternalWeb) {
      extBadge.classList.add('show');
    }

    let hoverHideTimer = null;

    function openAddrBar(focusInput = false) {
      if (isWindowFullscreen) return;
      if (hoverHideTimer) { clearTimeout(hoverHideTimer); hoverHideTimer = null; }
      state.addrOpen = true;
      addrbar.classList.add('open');
      if (document.activeElement !== host && shadow.activeElement !== addrInput) {
        addrInput.value = displayAddressText();
      }
      if (focusInput) {
        setTimeout(() => {
          addrInput.focus();
          addrInput.select();
        }, 10);
      }
    }

    function closeAddrBar() {
      if (hoverHideTimer) { clearTimeout(hoverHideTimer); hoverHideTimer = null; }
      state.addrOpen = false;
      addrbar.classList.remove('open');
      if (shadow.activeElement === addrInput) {
        addrInput.blur();
      }
    }

    function scheduleAutoHide() {
      if (hoverHideTimer) clearTimeout(hoverHideTimer);
      hoverHideTimer = setTimeout(() => {
        if (shadow.activeElement !== addrInput) {
          closeAddrBar();
        }
      }, 320);
    }

    topTrigger.addEventListener('mouseenter', () => {
      if (!isWindowFullscreen) openAddrBar(false);
    });
    addrbar.addEventListener('mouseenter', () => {
      if (hoverHideTimer) { clearTimeout(hoverHideTimer); hoverHideTimer = null; }
    });
    addrbar.addEventListener('mouseleave', () => scheduleAutoHide());
    addrInput.addEventListener('blur', () => scheduleAutoHide());

    function submitAddress() {
      const val = addrInput.value.trim();
      if (!val) return;
      closeAddrBar();
      if (!sendIpc({ cmd: 'navigate', target: val })) {
        location.href = val;
      }
    }

    addrInput.addEventListener('keydown', (e) => {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === 'Enter') {
        e.preventDefault();
        submitAddress();
      } else if (e.key === 'Escape') {
        e.preventDefault();
        closeAddrBar();
      }
    });

    shadow.getElementById('nav-go').onclick = submitAddress;
    shadow.getElementById('nav-file').onclick = () => {
      closeAddrBar();
      sendIpc({ cmd: 'pick_file' });
    };
    shadow.getElementById('nav-back').onclick = () => history.back();
    shadow.getElementById('nav-fwd').onclick = () => history.forward();
    shadow.getElementById('nav-reload').onclick = () => location.reload();
    shadow.getElementById('nav-home').onclick = () => {
      closeAddrBar();
      sendIpc({ cmd: 'home' });
    };

    function renderLogs() {
      if (!state.logsOpen) return;
      const combined = [];
      if (state.logFilter === 'ALL' || state.logFilter === 'PROXY') {
        for (const l of state.proxyLogs) combined.push(l);
      }
      if (state.logFilter === 'ALL' || state.logFilter === 'ERR' || state.logFilter === 'CLICK') {
        for (const item of state.jsLogs) {
          if (state.logFilter === 'ERR' && item.level !== 'ERR' && item.level !== 'WARN') continue;
          if (state.logFilter === 'CLICK' && item.tag !== 'CLICK') continue;
          combined.push(item.line);
        }
      }
      const atBottom = logBody.scrollHeight - logBody.scrollTop - logBody.clientHeight < 30;
      logBody.innerHTML = '';
      const frag = document.createDocumentFragment();
      for (const line of combined.slice(-250)) {
        const div = document.createElement('div');
        div.textContent = line;
        if (line.includes('[ERR]')) div.className = 'line-err';
        else if (line.includes('[WARN]') || line.includes('[SLOW]')) div.className = 'line-warn';
        else div.className = 'line-info';
        frag.appendChild(div);
      }
      logBody.appendChild(frag);
      if (atBottom) logBody.scrollTop = logBody.scrollHeight;
    }

    function toggleHud() {
      state.hudVisible = !state.hudVisible;
      box.style.display = state.hudVisible ? 'block' : 'none';
      navHud.classList.toggle('on', state.hudVisible);
      ensureRaf();
    }

    function toggleLogs() {
      state.logsOpen = !state.logsOpen;
      drawer.classList.toggle('open', state.logsOpen);
      btnLogs.classList.toggle('on', state.logsOpen);
      navLog.classList.toggle('on', state.logsOpen);
      if (state.logsOpen) renderLogs();
    }

    navFs.onclick = () => {
      closeAddrBar();
      toggleFullscreen();
    };
    navHud.onclick = toggleHud;
    navLog.onclick = toggleLogs;
    btnLogs.onclick = toggleLogs;
    shadow.getElementById('btn-closelog').onclick = toggleLogs;

    const filterButtons = [
      ['f-all', 'ALL'],
      ['f-err', 'ERR'],
      ['f-proxy', 'PROXY'],
      ['f-click', 'CLICK'],
    ];
    for (const [id, key] of filterButtons) {
      shadow.getElementById(id).onclick = () => {
        state.logFilter = key;
        for (const [bid, bkey] of filterButtons) {
          shadow.getElementById(bid).classList.toggle('on', bkey === key);
        }
        renderLogs();
      };
    }

    shadow.getElementById('btn-copy').onclick = () => {
      const text = [...state.proxyLogs, ...state.jsLogs.map((x) => x.line)].join('\n');
      navigator.clipboard?.writeText(text).catch(() => {});
    };

    shadow.getElementById('btn-clrlog').onclick = () => {
      state.jsLogs.length = 0;
      renderLogs();
    };

    btnMin.onclick = () => {
      state.hudCollapsed = !state.hudCollapsed;
      body.style.display = state.hudCollapsed ? 'none' : 'block';
      box.classList.toggle('collapsed', state.hudCollapsed);
      btnMin.textContent = state.hudCollapsed ? '+' : '_';
    };

    btnTurbo.onclick = () => {
      state.turboCss = !state.turboCss;
      btnTurbo.classList.toggle('on', state.turboCss);
      btnTurbo.textContent = `Turbo CSS: ${state.turboCss ? 'ON' : 'OFF'}`;
      applyStyles();
    };

    btnBlur.onclick = () => {
      state.blurKiller = !state.blurKiller;
      btnBlur.classList.toggle('on', state.blurKiller);
      btnBlur.textContent = `Blur Off: ${state.blurKiller ? 'ON' : 'OFF'}`;
      applyStyles();
    };

    btnClick.onclick = () => {
      state.clickTrace = !state.clickTrace;
      btnClick.classList.toggle('on', state.clickTrace);
      pushJsLog('INFO', 'HOST', `Click Trace ${state.clickTrace ? 'ENABLED' : 'DISABLED'}`);
      renderLogs();
    };

    btnGc.onclick = () => {
      if (typeof window.gc === 'function') {
        window.gc();
        pushJsLog('INFO', 'V8', 'Manual window.gc() executed');
      }
    };

    btnClear.onclick = () => {
      if (isLocalAsbHost) fetch('/__asb/clear-cache', { method: 'POST' }).catch(() => {});
    };

    btnSnap.onclick = () => {
      sendIpc({ cmd: 'snapshot' });
    };

    window.addEventListener('keydown', (e) => {
      if (e.isComposing || e.keyCode === 229) return;
      if ((e.ctrlKey && e.key.toLowerCase() === 'l') || (e.altKey && e.key.toLowerCase() === 'd') || e.key === 'F6') {
        e.preventDefault();
        if (state.addrOpen && shadow.activeElement === addrInput) {
          closeAddrBar();
        } else {
          openAddrBar(true);
        }
      } else if (e.key === 'Escape' && state.addrOpen) {
        closeAddrBar();
      } else if (e.key === 'F11' || (e.altKey && e.key === 'Enter' && !e.ctrlKey && !e.shiftKey)) {
        e.preventDefault();
        toggleFullscreen();
      } else if (e.key === 'F1') {
        e.preventDefault();
        toggleHud();
      } else if (e.key === 'F2') {
        e.preventDefault();
        toggleLogs();
      }
    }, true);

    document.documentElement.appendChild(host);

    setInterval(async () => {
      if (state.hudVisible) {
        if (frameSamples.length > 0) {
          const avg = frameSamples.reduce((a, b) => a + b, 0) / frameSamples.length;
          const sorted = [...frameSamples].sort((a, b) => b - a);
          const p1 = sorted[Math.max(0, Math.floor(sorted.length * 0.01))] || avg;
          const fps = 1000 / Math.max(avg, 0.01);
          const low = 1000 / Math.max(p1, 0.01);
          fpsTop.textContent = `${fps.toFixed(0)} FPS`;
          fpsTop.className = fps >= 90 ? 'good' : fps >= 50 ? 'warn' : 'bad';
          mFrame.textContent = `${avg.toFixed(1)}ms | ${low.toFixed(0)} low`;
        }
        if (!state.hudCollapsed) {
          const domCount = document.getElementsByTagName('*').length;
          const imgCount = document.images ? document.images.length : 0;
          mDom.textContent = `${domCount.toLocaleString()} / ${imgCount} / ${state.longTasks}`;
          if (performance.memory) {
            const used = (performance.memory.usedJSHeapSize / 1048576).toFixed(0);
            const limit = (performance.memory.jsHeapSizeLimit / 1048576).toFixed(0);
            mHeap.textContent = `${used} / ${limit} MB`;
          } else {
            mHeap.textContent = 'N/A';
          }
          if (isLocalAsbHost) {
            try {
              const r = await fetch('/__asb/stats', { cache: 'no-store' });
              if (r.ok) {
                const s = await r.json();
                const blobInfo = s.blobMb > 0 ? ` | Blob ${s.blobMb.toFixed(0)}MB` : '';
                mCache.textContent = `${s.hitRate.toFixed(0)}% (${s.items}ea, ${s.usedMb.toFixed(0)}MB${blobInfo})`;
                mOs.textContent = `${s.boostedPids} child procs (HighPrio)`;
              }
            } catch {}
          } else {
            mCache.textContent = 'External Web';
            mOs.textContent = 'Active';
          }
        }
      }
      if (state.logsOpen && isLocalAsbHost) {
        try {
          const lr = await fetch('/__asb/logs', { cache: 'no-store' });
          if (lr.ok) {
            state.proxyLogs = await lr.json();
            renderLogs();
          }
        } catch {}
      }
    }, 800);
  }

  function boot() {
    ensureStyleAttached();
    const existing = document.querySelectorAll('img');
    for (let i = 0; i < existing.length; i++) optimizeImage(existing[i]);
    imgObserver.observe(document.documentElement, { childList: true, subtree: true });
    mountAsbOverlay();
    bindWarningPageButtons();
    sendIpc({ cmd: 'query_fullscreen' });
    if (navigator.storage && typeof navigator.storage.persist === 'function') {
      navigator.storage
        .persist()
        .then((granted) => {
          pushJsLog('INFO', 'VAULT', `navigator.storage.persist() -> ${granted}`);
        })
        .catch(() => {});
    }
    pushJsLog('INFO', 'BOOT', `ASB initialized on ${location.href}`);
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', boot, { once: true });
  } else {
    boot();
  }
})();
