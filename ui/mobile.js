/* Generic Mobile VM Console client (zero CDN, zero vendor branding) */
(() => {
  "use strict";

  const body = document.body;
  const stage = document.getElementById("sq-screen-stage");
  const streamImg = document.getElementById("sq-stream-img");
  const placeholder = document.getElementById("sq-screen-placeholder");
  const placeholderText = document.getElementById("sq-placeholder-text");
  const rippleLayer = document.getElementById("sq-ripple-layer");
  const statusDot = document.getElementById("sq-status-dot");
  const metaReadout = document.getElementById("sq-meta-readout");
  const factorSelect = document.getElementById("sq-factor-select");
  const toastEl = document.getElementById("sq-toast");
  const pasteModal = document.getElementById("sq-paste-modal");
  const pasteInput = document.getElementById("sq-paste-input");
  const pasteClipboard = document.getElementById("sq-paste-clipboard");

  const cleanPath = window.location.pathname.replace(/\/+$/, "");
  const apiBase = cleanPath.endsWith("/sq/mobile") ? cleanPath : `${cleanPath}/sq/mobile`;

  const params = new URLSearchParams(window.location.search);
  let state = {
    factor: normalizeFactor(params.get("factor")),
    orientation: params.get("orientation") === "landscape" ? "landscape" : "portrait",
    surfaceW: 0,
    surfaceH: 0,
    retryDelayMs: 500,
    retryTimer: null,
    toastTimer: null,
    activePointer: null,
    longPressTimer: null,
    lastMoveSentAt: 0,
    streamActive: false,
  };

  if (params.get("embed") === "1") {
    body.dataset.embed = "1";
  }

  function normalizeFactor(raw) {
    return raw === "tablet" || raw === "watch" ? raw : "phone";
  }

  function applyChrome() {
    body.dataset.factor = state.factor;
    body.dataset.orientation = state.orientation;
    if (factorSelect && factorSelect.value !== state.factor) {
      factorSelect.value = state.factor;
    }
  }

  function setStatus(kind, label) {
    if (statusDot) statusDot.dataset.state = kind;
    if (metaReadout && label) metaReadout.textContent = label;
  }

  function showToast(msg) {
    if (!toastEl) return;
    toastEl.textContent = msg;
    toastEl.hidden = false;
    clearTimeout(state.toastTimer);
    state.toastTimer = setTimeout(() => {
      toastEl.hidden = true;
    }, 1800);
  }

  function apiFetch(subpath, opts = {}) {
    const headers = Object.assign(
      { "X-Selkies-CSRF": "1" },
      opts.headers || {}
    );
    if (opts.body && !headers["Content-Type"]) {
      headers["Content-Type"] = "application/json";
    }
    return fetch(`${apiBase}${subpath}`, Object.assign({}, opts, { headers }));
  }

  function spawnRipple(clientX, clientY, isLong = false) {
    if (!rippleLayer || !stage) return;
    const rect = stage.getBoundingClientRect();
    const dot = document.createElement("div");
    dot.className = isLong ? "sq-ripple sq-ripple-long" : "sq-ripple";
    dot.style.left = `${clientX - rect.left}px`;
    dot.style.top = `${clientY - rect.top}px`;
    rippleLayer.appendChild(dot);
    setTimeout(() => dot.remove(), 420);
  }

  // Maps a client pointer coordinate into normalized [0, 1] coordinates inside
  // the letterboxed `object-fit: contain` image rectangle.
  function mapPointerToNormalized(clientX, clientY) {
    const rect = stage.getBoundingClientRect();
    const natW = streamImg.naturalWidth || state.surfaceW || rect.width;
    const natH = streamImg.naturalHeight || state.surfaceH || rect.height;
    if (natW <= 0 || natH <= 0 || rect.width <= 0 || rect.height <= 0) {
      return { x: 0.5, y: 0.5, w: 1, h: 1 };
    }
    const imgAspect = natW / natH;
    const boxAspect = rect.width / rect.height;
    let drawW = rect.width;
    let drawH = rect.height;
    let offX = 0;
    let offY = 0;
    if (imgAspect > boxAspect) {
      drawH = rect.width / imgAspect;
      offY = (rect.height - drawH) / 2;
    } else {
      drawW = rect.height * imgAspect;
      offX = (rect.width - drawW) / 2;
    }
    const nx = Math.min(1, Math.max(0, (clientX - rect.left - offX) / drawW));
    const ny = Math.min(1, Math.max(0, (clientY - rect.top - offY) / drawH));
    return { x: nx, y: ny, w: Math.round(natW), h: Math.round(natH) };
  }

  function sendTouch(kind, nx, ny, surfaceW, surfaceH) {
    apiFetch("/touch", {
      method: "POST",
      body: JSON.stringify({
        kind,
        slot: 0,
        normalized: true,
        x: nx,
        y: ny,
        surface_w: surfaceW,
        surface_h: surfaceH,
      }),
    }).catch(() => {});
  }

  function sendKey(keyName, action = "tap") {
    apiFetch("/key", {
      method: "POST",
      body: JSON.stringify({ key: keyName, action }),
    })
      .then((res) => {
        if (!res.ok) showToast(`Key failed (${res.status})`);
      })
      .catch(() => showToast("Key request failed"));
  }

  function connectStream() {
    clearTimeout(state.retryTimer);
    setStatus("waiting", "Connecting…");
    streamImg.src = `${apiBase}/stream?t=${Date.now()}`;
  }

  function scheduleReconnect() {
    if (state.streamActive) return;
    setStatus("error", "Reconnecting…");
    placeholder.hidden = false;
    placeholderText.textContent = "Stream disconnected — retrying…";
    clearTimeout(state.retryTimer);
    state.retryTimer = setTimeout(connectStream, state.retryDelayMs);
    state.retryDelayMs = Math.min(4000, state.retryDelayMs * 2);
  }

  streamImg.addEventListener("load", () => {
    state.streamActive = true;
    state.retryDelayMs = 500;
    placeholder.hidden = true;
    if (streamImg.naturalWidth > 0 && streamImg.naturalHeight > 0) {
      state.surfaceW = streamImg.naturalWidth;
      state.surfaceH = streamImg.naturalHeight;
      const autoLandscape = streamImg.naturalWidth > streamImg.naturalHeight;
      if (!params.has("orientation")) {
        state.orientation = autoLandscape ? "landscape" : "portrait";
        applyChrome();
      }
      setStatus("live", `${streamImg.naturalWidth}×${streamImg.naturalHeight}`);
    } else {
      setStatus("live", "Live");
    }
  });

  streamImg.addEventListener("error", () => {
    state.streamActive = false;
    scheduleReconnect();
  });

  // Pointer -> touch (tap, swipe, long-press)
  stage.addEventListener("pointerdown", (ev) => {
    if (ev.button !== 0 && ev.pointerType === "mouse") return;
    stage.focus({ preventScroll: true });
    stage.setPointerCapture(ev.pointerId);
    const pt = mapPointerToNormalized(ev.clientX, ev.clientY);
    state.activePointer = {
      id: ev.pointerId,
      startX: ev.clientX,
      startY: ev.clientY,
      lastX: pt.x,
      lastY: pt.y,
      w: pt.w,
      h: pt.h,
      moved: false,
    };
    spawnRipple(ev.clientX, ev.clientY, false);
    sendTouch("down", pt.x, pt.y, pt.w, pt.h);
    clearTimeout(state.longPressTimer);
    state.longPressTimer = setTimeout(() => {
      if (state.activePointer && !state.activePointer.moved) {
        spawnRipple(state.activePointer.startX, state.activePointer.startY, true);
      }
    }, 500);
  });

  stage.addEventListener("pointermove", (ev) => {
    const p = state.activePointer;
    if (!p || p.id !== ev.pointerId) return;
    const dx = ev.clientX - p.startX;
    const dy = ev.clientY - p.startY;
    if (dx * dx + dy * dy > 36) {
      p.moved = true;
      clearTimeout(state.longPressTimer);
    }
    const now = performance.now();
    if (now - state.lastMoveSentAt < 16) return;
    state.lastMoveSentAt = now;
    const pt = mapPointerToNormalized(ev.clientX, ev.clientY);
    p.lastX = pt.x;
    p.lastY = pt.y;
    sendTouch("move", pt.x, pt.y, pt.w, pt.h);
  });

  function finishPointer(ev, kind) {
    const p = state.activePointer;
    if (!p || p.id !== ev.pointerId) return;
    clearTimeout(state.longPressTimer);
    const pt = mapPointerToNormalized(ev.clientX, ev.clientY);
    sendTouch(kind, pt.x, pt.y, pt.w, pt.h);
    state.activePointer = null;
  }

  stage.addEventListener("pointerup", (ev) => finishPointer(ev, "up"));
  stage.addEventListener("pointercancel", (ev) => finishPointer(ev, "cancel"));

  // Quick-action buttons
  document.querySelectorAll(".sq-action-btn[data-key]").forEach((btn) => {
    btn.addEventListener("click", () => {
      sendKey(btn.dataset.key, "tap");
    });
  });

  function toggleOrientation() {
    state.orientation = state.orientation === "portrait" ? "landscape" : "portrait";
    applyChrome();
    showToast(state.orientation === "landscape" ? "Landscape" : "Portrait");
  }

  document.getElementById("sq-btn-rotate")?.addEventListener("click", toggleOrientation);
  document.getElementById("sq-btn-rotate-top")?.addEventListener("click", toggleOrientation);

  factorSelect?.addEventListener("change", () => {
    state.factor = normalizeFactor(factorSelect.value);
    applyChrome();
  });

  // Screenshot capture
  document.getElementById("sq-btn-screenshot")?.addEventListener("click", async () => {
    try {
      const res = await fetch(`${apiBase}/frame?format=png&t=${Date.now()}`);
      if (!res.ok) {
        showToast(`No frame available (${res.status})`);
        return;
      }
      const blob = await res.blob();
      const url = URL.createObjectURL(blob);
      const a = document.createElement("a");
      a.href = url;
      a.download = `screen-${Date.now()}.png`;
      document.body.appendChild(a);
      a.click();
      a.remove();
      setTimeout(() => URL.revokeObjectURL(url), 1000);
      showToast("Screenshot saved");
    } catch {
      showToast("Screenshot failed");
    }
  });

  // Paste Text modal
  function openPasteModal() {
    pasteModal.hidden = false;
    pasteInput.value = "";
    pasteInput.focus();
  }

  function closePasteModal() {
    pasteModal.hidden = true;
    stage.focus({ preventScroll: true });
  }

  document.getElementById("sq-btn-paste")?.addEventListener("click", openPasteModal);
  document.getElementById("sq-paste-close")?.addEventListener("click", closePasteModal);
  document.getElementById("sq-paste-cancel")?.addEventListener("click", closePasteModal);
  pasteModal?.addEventListener("click", (ev) => {
    if (ev.target === pasteModal) closePasteModal();
  });

  document.getElementById("sq-paste-send")?.addEventListener("click", async () => {
    const text = pasteInput.value;
    if (!text) {
      closePasteModal();
      return;
    }
    try {
      const res = await apiFetch("/type", {
        method: "POST",
        body: JSON.stringify({
          text,
          paste: Boolean(pasteClipboard.checked),
        }),
      });
      if (!res.ok) {
        const err = await res.json().catch(() => ({}));
        showToast(err.error || `Send failed (${res.status})`);
        return;
      }
      const data = await res.json().catch(() => ({}));
      showToast(data.method === "clipboard" ? "Sent via clipboard" : "Text sent");
      closePasteModal();
    } catch {
      showToast("Send failed");
    }
  });

  // Physical keyboard passthrough when screen stage is focused
  const specialKeys = {
    Enter: "enter",
    Backspace: "backspace",
    Tab: "tab",
    Escape: "escape",
    ArrowUp: "up",
    ArrowDown: "down",
    ArrowLeft: "left",
    ArrowRight: "right",
    Delete: "delete",
    " ": "space",
  };

  window.addEventListener("keydown", (ev) => {
    if (!pasteModal.hidden) {
      if (ev.key === "Escape") closePasteModal();
      return;
    }
    if (document.activeElement !== stage) return;
    if (ev.ctrlKey || ev.metaKey || ev.altKey) return;
    if (specialKeys[ev.key]) {
      ev.preventDefault();
      sendKey(specialKeys[ev.key], "tap");
    } else if (ev.key.length === 1) {
      ev.preventDefault();
      apiFetch("/type", {
        method: "POST",
        body: JSON.stringify({ text: ev.key }),
      }).catch(() => {});
    }
  });

  // Sync metadata from server
  async function loadMeta() {
    try {
      const res = await fetch(`${apiBase}/meta`);
      if (!res.ok) return;
      const meta = await res.json();
      if (!params.has("factor") && meta.form_factor) {
        state.factor = normalizeFactor(meta.form_factor);
      }
      if (!params.has("orientation") && meta.width && meta.height) {
        state.orientation = meta.width > meta.height ? "landscape" : "portrait";
      }
      if (meta.width && meta.height) {
        state.surfaceW = meta.width;
        state.surfaceH = meta.height;
      }
      applyChrome();
    } catch {
      // Non-fatal; stream will continue attempting to connect.
    }
  }

  applyChrome();
  loadMeta();
  connectStream();
})();
