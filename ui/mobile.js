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

  // Physical keyboard passthrough when screen stage is focused.
  // Sends real physical key down/up events (serialized in FIFO order) so holding
  // Backspace, arrows, or character keys triggers native guest OS typematic
  // auto-repeat and releases cleanly on keyup / blur / visibilitychange.
  const specialKeys = {
    Enter: { key: "enter" },
    Backspace: { key: "backspace" },
    Tab: { key: "tab" },
    Escape: { key: "escape" },
    ArrowUp: { key: "up" },
    ArrowDown: { key: "down" },
    ArrowLeft: { key: "left" },
    ArrowRight: { key: "right" },
    Delete: { key: "delete" },
    Insert: { key: "insert" },
    Home: { evdev_code: 102 },
    End: { key: "end" },
    PageUp: { key: "page_up" },
    PageDown: { key: "page_down" },
    " ": { key: "space" },
  };

  const physicalDomCodes = new Set([
    "Backspace", "Enter", "Tab", "Escape", "Space",
    "Delete", "Insert", "Home", "End", "PageUp", "PageDown",
    "ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight",
    "ShiftLeft", "ShiftRight", "ControlLeft", "ControlRight",
    "AltLeft", "AltRight", "CapsLock",
    "Minus", "Equal", "BracketLeft", "BracketRight", "Backslash",
    "IntlBackslash", "Semicolon", "Quote", "Backquote",
    "Comma", "Period", "Slash",
    "NumLock", "ScrollLock",
    "NumpadDivide", "NumpadMultiply", "NumpadSubtract", "NumpadAdd",
    "NumpadEnter", "NumpadDecimal",
    "Numpad0", "Numpad1", "Numpad2", "Numpad3", "Numpad4",
    "Numpad5", "Numpad6", "Numpad7", "Numpad8", "Numpad9",
    "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12",
    "Digit0", "Digit1", "Digit2", "Digit3", "Digit4",
    "Digit5", "Digit6", "Digit7", "Digit8", "Digit9",
    "KeyA", "KeyB", "KeyC", "KeyD", "KeyE", "KeyF", "KeyG", "KeyH", "KeyI",
    "KeyJ", "KeyK", "KeyL", "KeyM", "KeyN", "KeyO", "KeyP", "KeyQ", "KeyR",
    "KeyS", "KeyT", "KeyU", "KeyV", "KeyW", "KeyX", "KeyY", "KeyZ",
  ]);

  const heldKeys = new Map();
  let keyQueue = Promise.resolve();

  function enqueueKeyPayload(payload, keepalive = false) {
    const body = JSON.stringify(payload);
    keyQueue = keyQueue
      .then(() =>
        apiFetch("/key", {
          method: "POST",
          body,
          keepalive,
        })
      )
      .catch(() => {});
  }

  function enqueueTypeChar(text) {
    const body = JSON.stringify({ text });
    keyQueue = keyQueue
      .then(() =>
        apiFetch("/type", {
          method: "POST",
          body,
        })
      )
      .catch(() => {});
  }

  function resolvePhysicalKey(ev) {
    if (ev.code === "Home") {
      return { evdev_code: 102 };
    }
    if (ev.code && physicalDomCodes.has(ev.code)) {
      return { key: ev.code };
    }
    if (specialKeys[ev.key]) {
      return specialKeys[ev.key];
    }
    return null;
  }

  function releaseAllHeldKeys(keepalive = false) {
    if (heldKeys.size === 0) return;
    heldKeys.clear();
    enqueueKeyPayload({ action: "release_all" }, keepalive);
  }

  window.addEventListener("keydown", (ev) => {
    if (!pasteModal.hidden) {
      if (ev.key === "Escape") closePasteModal();
      return;
    }
    if (document.activeElement !== stage) return;
    if (ev.metaKey) return;
    const isNonAsciiPrintable =
      !ev.ctrlKey &&
      !ev.altKey &&
      ev.key.length === 1 &&
      ev.key.charCodeAt(0) > 0x7e;
    if (isNonAsciiPrintable) {
      ev.preventDefault();
      enqueueTypeChar(ev.key);
      return;
    }
    const spec = resolvePhysicalKey(ev);
    if (spec) {
      ev.preventDefault();
      const trackKey = ev.code || ev.key;
      if (!heldKeys.has(trackKey)) {
        heldKeys.set(trackKey, spec);
        enqueueKeyPayload(Object.assign({}, spec, { action: "down" }));
      }
      return;
    }
    if (!ev.ctrlKey && !ev.altKey && ev.key.length === 1) {
      ev.preventDefault();
      enqueueTypeChar(ev.key);
    }
  });

  window.addEventListener("keyup", (ev) => {
    const trackKey = ev.code || ev.key;
    const spec = heldKeys.get(trackKey);
    if (!spec) return;
    heldKeys.delete(trackKey);
    ev.preventDefault();
    enqueueKeyPayload(Object.assign({}, spec, { action: "up" }));
  });

  window.addEventListener("blur", () => releaseAllHeldKeys(false));
  stage?.addEventListener("blur", () => releaseAllHeldKeys(false));
  document.addEventListener("visibilitychange", () => {
    if (document.hidden) releaseAllHeldKeys(false);
  });

  // Built-in media parity (audio playback, microphone, webcam, gamepad)
  const mediaSep = document.getElementById("sq-media-sep");
  const btnAudio = document.getElementById("sq-btn-audio");
  const btnMic = document.getElementById("sq-btn-mic");
  const btnWebcam = document.getElementById("sq-btn-webcam");
  const btnGamepad = document.getElementById("sq-btn-gamepad");

  const media = {
    audioAbort: null,
    audioCtx: null,
    audioNextAt: 0,
    micActive: false,
    micStream: null,
    micCtx: null,
    micNode: null,
    camActive: false,
    camStream: null,
    camVideo: null,
    camCanvas: null,
    camTimer: null,
    camWidth: 640,
    camHeight: 480,
    camInFlight: false,
    padActive: false,
    padRaf: 0,
    padLastKey: "",
    padLastSentAt: 0,
  };

  function stopAudioPlayback() {
    if (media.audioAbort) {
      media.audioAbort.abort();
      media.audioAbort = null;
    }
    if (media.audioCtx) {
      media.audioCtx.close().catch(() => {});
      media.audioCtx = null;
    }
    media.audioNextAt = 0;
    if (btnAudio) btnAudio.dataset.active = "0";
  }

  async function startAudioPlayback() {
    stopAudioPlayback();
    const AudioCtx = window.AudioContext || window.webkitAudioContext;
    if (!AudioCtx) {
      showToast("WebAudio unavailable");
      return;
    }
    const ctrl = new AbortController();
    media.audioAbort = ctrl;
    if (btnAudio) btnAudio.dataset.active = "1";
    try {
      const res = await fetch(`${apiBase}/audio?t=${Date.now()}`, { signal: ctrl.signal });
      if (!res.ok || !res.body) {
        stopAudioPlayback();
        showToast(`Audio unavailable (${res.status})`);
        return;
      }
      const rate = Math.max(8000, parseInt(res.headers.get("X-Audio-Rate") || "48000", 10) || 48000);
      const channels = Math.min(2, Math.max(1, parseInt(res.headers.get("X-Audio-Channels") || "2", 10) || 2));
      const frameBytes = channels * 2;
      const ctx = new AudioCtx({ sampleRate: rate });
      media.audioCtx = ctx;
      if (ctx.state === "suspended") await ctx.resume();
      const reader = res.body.getReader();
      let carry = new Uint8Array(0);
      showToast(`Audio on (${rate} Hz)`);
      while (!ctrl.signal.aborted) {
        const { done, value } = await reader.read();
        if (done) break;
        if (!value || value.length === 0) continue;
        let combined = value;
        if (carry.length > 0) {
          combined = new Uint8Array(carry.length + value.length);
          combined.set(carry, 0);
          combined.set(value, carry.length);
        }
        const whole = Math.floor(combined.length / frameBytes) * frameBytes;
        carry = combined.slice(whole);
        if (whole === 0) continue;
        const frames = whole / frameBytes;
        const buf = ctx.createBuffer(channels, frames, rate);
        const view = new DataView(combined.buffer, combined.byteOffset, whole);
        for (let ch = 0; ch < channels; ch++) {
          const out = buf.getChannelData(ch);
          for (let i = 0; i < frames; i++) {
            out[i] = view.getInt16(i * frameBytes + ch * 2, true) / 32768;
          }
        }
        const now = ctx.currentTime;
        if (media.audioNextAt < now + 0.015 || media.audioNextAt > now + 0.25) {
          media.audioNextAt = now + 0.04;
        }
        const src = ctx.createBufferSource();
        src.buffer = buf;
        src.connect(ctx.destination);
        src.start(media.audioNextAt);
        media.audioNextAt += buf.duration;
      }
    } catch (err) {
      if (!ctrl.signal.aborted) {
        showToast("Audio stream ended");
      }
    } finally {
      if (media.audioAbort === ctrl) stopAudioPlayback();
    }
  }

  function stopMicCapture() {
    media.micActive = false;
    if (media.micNode) {
      media.micNode.disconnect();
      media.micNode = null;
    }
    if (media.micCtx) {
      media.micCtx.close().catch(() => {});
      media.micCtx = null;
    }
    if (media.micStream) {
      media.micStream.getTracks().forEach((t) => t.stop());
      media.micStream = null;
    }
    if (btnMic) btnMic.dataset.active = "0";
  }

  async function startMicCapture() {
    stopMicCapture();
    if (!navigator.mediaDevices || !navigator.mediaDevices.getUserMedia) {
      showToast("Microphone API unavailable");
      return;
    }
    const AudioCtx = window.AudioContext || window.webkitAudioContext;
    if (!AudioCtx) {
      showToast("WebAudio unavailable");
      return;
    }
    try {
      const stream = await navigator.mediaDevices.getUserMedia({ audio: true, video: false });
      const ctx = new AudioCtx();
      if (ctx.state === "suspended") await ctx.resume();
      const src = ctx.createMediaStreamSource(stream);
      const proc = ctx.createScriptProcessor(4096, 1, 1);
      media.micActive = true;
      media.micStream = stream;
      media.micCtx = ctx;
      media.micNode = proc;
      if (btnMic) btnMic.dataset.active = "1";
      const rate = Math.round(ctx.sampleRate || 48000);
      proc.onaudioprocess = (ev) => {
        if (!media.micActive) return;
        const input = ev.inputBuffer.getChannelData(0);
        const pcm = new Int16Array(input.length);
        for (let i = 0; i < input.length; i++) {
          const s = Math.max(-1, Math.min(1, input[i]));
          pcm[i] = s < 0 ? Math.round(s * 32768) : Math.round(s * 32767);
        }
        fetch(`${apiBase}/audio/in?rate=${rate}&channels=1`, {
          method: "POST",
          headers: {
            "X-Selkies-CSRF": "1",
            "Content-Type": "application/octet-stream",
          },
          body: pcm.buffer,
        }).catch(() => {});
      };
      src.connect(proc);
      proc.connect(ctx.destination);
      showToast("Microphone active");
    } catch {
      stopMicCapture();
      showToast("Microphone permission denied");
    }
  }

  function stopWebcamStream() {
    media.camActive = false;
    clearInterval(media.camTimer);
    media.camTimer = null;
    if (media.camStream) {
      media.camStream.getTracks().forEach((t) => t.stop());
      media.camStream = null;
    }
    media.camVideo = null;
    media.camCanvas = null;
    media.camInFlight = false;
    if (btnWebcam) btnWebcam.dataset.active = "0";
  }

  async function startWebcamStream() {
    stopWebcamStream();
    if (!navigator.mediaDevices || !navigator.mediaDevices.getUserMedia) {
      showToast("Webcam API unavailable");
      return;
    }
    try {
      const stream = await navigator.mediaDevices.getUserMedia({
        video: { width: { ideal: media.camWidth }, height: { ideal: media.camHeight } },
        audio: false,
      });
      const video = document.createElement("video");
      video.srcObject = stream;
      video.muted = true;
      video.playsInline = true;
      await video.play();
      const canvas = document.createElement("canvas");
      media.camActive = true;
      media.camStream = stream;
      media.camVideo = video;
      media.camCanvas = canvas;
      if (btnWebcam) btnWebcam.dataset.active = "1";
      showToast("Webcam streaming");
      media.camTimer = setInterval(() => {
        if (!media.camActive || media.camInFlight || video.readyState < 2) return;
        const w = media.camWidth || 640;
        const h = media.camHeight || 480;
        if (canvas.width !== w || canvas.height !== h) {
          canvas.width = w;
          canvas.height = h;
        }
        const ctx2d = canvas.getContext("2d");
        if (!ctx2d) return;
        ctx2d.drawImage(video, 0, 0, w, h);
        media.camInFlight = true;
        canvas.toBlob(
          async (blob) => {
            try {
              if (!blob || !media.camActive) return;
              const res = await fetch(`${apiBase}/webcam`, {
                method: "POST",
                headers: {
                  "X-Selkies-CSRF": "1",
                  "Content-Type": "image/jpeg",
                },
                body: blob,
              });
              if (res.ok) {
                const info = await res.json().catch(() => null);
                if (info && Array.isArray(info.resolution) && info.resolution.length === 2) {
                  media.camWidth = info.resolution[0] || media.camWidth;
                  media.camHeight = info.resolution[1] || media.camHeight;
                }
              }
            } catch {
              // Transient upload error; next tick retries.
            } finally {
              media.camInFlight = false;
            }
          },
          "image/jpeg",
          0.78
        );
      }, 66);
    } catch {
      stopWebcamStream();
      showToast("Camera permission denied");
    }
  }

  function stopGamepadLoop(sendReset = true) {
    media.padActive = false;
    if (media.padRaf) {
      cancelAnimationFrame(media.padRaf);
      media.padRaf = 0;
    }
    media.padLastKey = "";
    if (btnGamepad) btnGamepad.dataset.active = "0";
    if (sendReset) {
      apiFetch("/gamepad", {
        method: "POST",
        body: JSON.stringify({ reset: true }),
      }).catch(() => {});
    }
  }

  function startGamepadLoop() {
    if (!navigator.getGamepads) {
      showToast("Gamepad API unavailable");
      return;
    }
    media.padActive = true;
    media.padLastKey = "";
    if (btnGamepad) btnGamepad.dataset.active = "1";
    showToast("Gamepad forwarding active");
    const step = () => {
      if (!media.padActive) return;
      media.padRaf = requestAnimationFrame(step);
      const now = performance.now();
      if (now - media.padLastSentAt < 16) return;
      const pads = navigator.getGamepads ? navigator.getGamepads() : [];
      const pad = Array.from(pads || []).find((p) => p && p.connected);
      if (!pad) return;
      const b = (i) => Boolean(pad.buttons[i] && pad.buttons[i].pressed);
      const v = (i) => (pad.buttons[i] ? Number(pad.buttons[i].value) || 0 : 0);
      const a = (i) => Math.round((Number(pad.axes[i]) || 0) * 100) / 100;
      const payload = {
        lx: a(0),
        ly: a(1),
        rx: a(2),
        ry: a(3),
        l2: Math.round(v(6) * 100) / 100,
        r2: Math.round(v(7) * 100) / 100,
        cross: b(0),
        circle: b(1),
        square: b(2),
        triangle: b(3),
        l1: b(4),
        r1: b(5),
        share: b(8),
        options: b(9),
        l3: b(10),
        r3: b(11),
        dpad_up: b(12),
        dpad_down: b(13),
        dpad_left: b(14),
        dpad_right: b(15),
        ps: b(16),
        touchpad: b(17),
      };
      const key = JSON.stringify(payload);
      if (key === media.padLastKey) return;
      media.padLastKey = key;
      media.padLastSentAt = now;
      apiFetch("/gamepad", { method: "POST", body: key }).catch(() => {});
    };
    media.padRaf = requestAnimationFrame(step);
  }

  btnAudio?.addEventListener("click", () => {
    if (media.audioAbort) {
      stopAudioPlayback();
      showToast("Audio muted");
    } else {
      startAudioPlayback();
    }
  });
  btnMic?.addEventListener("click", () => {
    if (media.micActive) {
      stopMicCapture();
      showToast("Microphone off");
    } else {
      startMicCapture();
    }
  });
  btnWebcam?.addEventListener("click", () => {
    if (media.camActive) {
      stopWebcamStream();
      showToast("Webcam stopped");
    } else {
      startWebcamStream();
    }
  });
  btnGamepad?.addEventListener("click", () => {
    if (media.padActive) {
      stopGamepadLoop(true);
      showToast("Gamepad off");
    } else {
      startGamepadLoop();
    }
  });
  window.addEventListener("beforeunload", () => {
    releaseAllHeldKeys(true);
    stopAudioPlayback();
    stopMicCapture();
    stopWebcamStream();
    if (media.padActive) stopGamepadLoop(true);
  });

  // Sync metadata from server
  async function loadMeta() {
    try {
      const res = await fetch(`${apiBase}/meta`);
      if (!res.ok) return;
      const meta = await res.json();
      if (meta.layout === "desktop") {
        body.dataset.layout = "desktop";
        document.title = "Desktop Console";
        const titleEl = document.querySelector(".sq-mobile-title");
        if (titleEl) titleEl.textContent = "Desktop Console";
      }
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
      if (Array.isArray(meta.webcam_resolution) && meta.webcam_resolution.length === 2) {
        media.camWidth = meta.webcam_resolution[0] || 640;
        media.camHeight = meta.webcam_resolution[1] || 480;
      }
      const anyMedia = Boolean(
        meta.audio_available || meta.mic_available || meta.webcam_available || meta.gamepad_available
      );
      if (mediaSep) mediaSep.hidden = !anyMedia;
      if (btnAudio) btnAudio.hidden = !meta.audio_available;
      if (btnMic) btnMic.hidden = !meta.mic_available;
      if (btnWebcam) btnWebcam.hidden = !meta.webcam_available;
      if (btnGamepad) btnGamepad.hidden = !meta.gamepad_available;
      applyChrome();
    } catch {
      // Non-fatal; stream will continue attempting to connect.
    }
  }

  applyChrome();
  loadMeta();
  connectStream();
})();
