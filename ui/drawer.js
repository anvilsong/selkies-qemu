/* Selkies-QEMU Unified Shell Drawer + Inline Files UI (./sq/drawer.js)
 * Zero external dependencies. Strict DOM construction (textContent only, zero innerHTML).
 */
(function () {
  "use strict";

  const SESSION_TOKEN_KEY = "sq.serial.token";
  const STORAGE_HEIGHT_KEY = "sq.drawer.heightVh";
  const MAX_TERM_LINES = 2000;
  const MAX_TERM_COLS = 512;
  const MAX_LINE_LEN = 2048;
  const COLLATOR = new Intl.Collator(undefined, { numeric: true, sensitivity: "base" });
  const CURRENT_SCRIPT_SRC =
    (document.currentScript && document.currentScript.src) || "";

  function deriveSqBase() {
    let scriptSrc = CURRENT_SCRIPT_SRC;
    if (!scriptSrc) {
      const elScript = document.querySelector('script[src*="drawer.js"]');
      if (elScript && elScript.src) {
        scriptSrc = elScript.src;
      }
    }
    if (scriptSrc) {
      try {
        const dirPath = new URL(".", scriptSrc).pathname.replace(/\/+$/, "");
        if (dirPath) return dirPath;
      } catch (_e) {
        // Fall back to location.pathname derivation below.
      }
    }
    const p = location.pathname || "/";
    if (document.documentElement.dataset.sqStandalone) {
      const marker = "/sq/";
      const idx = p.lastIndexOf(marker);
      if (idx >= 0) return p.slice(0, idx + 3);
      if (p.endsWith("/sq")) return p;
    }
    const dir = p.endsWith("/") ? p : p.slice(0, p.lastIndexOf("/") + 1);
    return `${dir}sq`;
  }

  const SQ_BASE = deriveSqBase();

  function sqUrl(subpath) {
    const clean = String(subpath || "").replace(/^\/+/, "");
    return clean ? `${SQ_BASE}/${clean}` : SQ_BASE;
  }

  function el(tag, attrs, text) {
    const node = document.createElement(tag);
    if (attrs) {
      for (const [k, v] of Object.entries(attrs)) {
        if (v === undefined || v === null || v === false) continue;
        if (k === "className") {
          node.className = String(v);
        } else if (k === "hidden") {
          node.hidden = Boolean(v);
        } else if (k === "disabled") {
          node.disabled = Boolean(v);
        } else {
          node.setAttribute(k, String(v));
        }
      }
    }
    if (text !== undefined && text !== null) {
      node.textContent = String(text);
    }
    return node;
  }

  function getStoredToken() {
    try {
      return (sessionStorage.getItem(SESSION_TOKEN_KEY) || "").trim();
    } catch (_e) {
      return "";
    }
  }

  function setStoredToken(token) {
    try {
      const clean = (token || "").trim();
      if (clean) {
        sessionStorage.setItem(SESSION_TOKEN_KEY, clean);
      } else {
        sessionStorage.removeItem(SESSION_TOKEN_KEY);
      }
    } catch (_e) {
      // Ignore storage quota / privacy mode errors
    }
  }

  function formatBytes(n) {
    const val = Number(n) || 0;
    if (val < 1024) return `${val} B`;
    if (val < 1024 * 1024) return `${(val / 1024).toFixed(1)} KiB`;
    if (val < 1024 * 1024 * 1024) return `${(val / (1024 * 1024)).toFixed(1)} MiB`;
    return `${(val / (1024 * 1024 * 1024)).toFixed(2)} GiB`;
  }

  function formatDate(ms) {
    if (!ms) return "—";
    try {
      return new Date(Number(ms)).toLocaleString(undefined, {
        year: "numeric",
        month: "2-digit",
        day: "2-digit",
        hour: "2-digit",
        minute: "2-digit",
      });
    } catch (_e) {
      return "—";
    }
  }

  function decodeBase64ToBytes(b64) {
    const bin = atob(b64 || "");
    const out = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) {
      out[i] = bin.charCodeAt(i);
    }
    return out;
  }

  function wsUrl(subpath) {
    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    return `${proto}//${location.host}${sqUrl(subpath)}`;
  }

  async function fetchMeta() {
    const resp = await fetch(sqUrl("meta"), {
      cache: "no-store",
      credentials: "same-origin",
    });
    if (!resp.ok) {
      throw new Error(`meta HTTP ${resp.status}`);
    }
    return resp.json();
  }

  /* ------------------------------------------------------------------ */
  /* Pure-JS ANSI / VT100 Terminal Renderer (zero innerHTML, bounded)   */
  /* ------------------------------------------------------------------ */
  class AnsiTerminal {
    constructor(screenEl) {
      this.screenEl = screenEl;
      this.decoder = new TextDecoder("utf-8", { fatal: false });
      this.lines = [[]];
      this.curLine = 0;
      this.curCol = 0;
      this.escState = "normal";
      this.escBuf = "";
      this.style = {
        bold: false,
        dim: false,
        italic: false,
        underline: false,
        inverse: false,
        fgClass: "",
        bgClass: "",
        fgRgb: "",
        bgRgb: "",
      };
      this.dirty = false;
      this.rafId = 0;
      this._renderNow();
    }

    clear() {
      this.lines = [[]];
      this.curLine = 0;
      this.curCol = 0;
      this.escState = "normal";
      this.escBuf = "";
      this._scheduleRender();
    }

    writeBytes(bytes) {
      if (!bytes || bytes.length === 0) return;
      const text = this.decoder.decode(bytes, { stream: true });
      this.writeText(text);
    }

    writeText(text) {
      if (!text) return;
      for (let i = 0; i < text.length; i++) {
        const ch = text[i];
        const code = ch.charCodeAt(0);
        if (this.escState === "normal") {
          if (code === 0x1b) {
            this.escState = "esc";
            this.escBuf = "";
          } else if (code === 0x0a) {
            this._newline();
          } else if (code === 0x0d) {
            this.curCol = 0;
          } else if (code === 0x08) {
            if (this.curCol > 0) this.curCol -= 1;
          } else if (code === 0x09) {
            const spaces = 8 - (this.curCol % 8);
            for (let s = 0; s < spaces; s++) this._putChar(" ");
          } else if (code === 0x07 || code < 0x20) {
            // Ignore BEL and other non-printable control chars
          } else {
            this._putChar(ch);
          }
        } else if (this.escState === "esc") {
          if (ch === "[") {
            this.escState = "csi";
            this.escBuf = "";
          } else if (ch === "]") {
            this.escState = "osc";
            this.escBuf = "";
          } else if (ch === "(" || ch === ")") {
            this.escState = "charset";
          } else {
            this.escState = "normal";
          }
        } else if (this.escState === "charset") {
          this.escState = "normal";
        } else if (this.escState === "osc") {
          if (code === 0x07) {
            this.escState = "normal";
          } else if (code === 0x1b) {
            this.escState = "osc_esc";
          }
        } else if (this.escState === "osc_esc") {
          this.escState = ch === "\\" ? "normal" : "osc";
        } else if (this.escState === "csi") {
          if (code >= 0x40 && code <= 0x7e) {
            this._handleCsi(this.escBuf, ch);
            this.escState = "normal";
            this.escBuf = "";
          } else if (this.escBuf.length < 64) {
            this.escBuf += ch;
          } else {
            this.escState = "normal";
            this.escBuf = "";
          }
        }
      }
      this._scheduleRender();
    }

    _styleKey() {
      const s = this.style;
      const cls = [];
      if (s.bold) cls.push("sq-bold");
      if (s.dim) cls.push("sq-dim");
      if (s.italic) cls.push("sq-italic");
      if (s.underline) cls.push("sq-underline");
      if (s.fgClass) cls.push(s.fgClass);
      if (s.bgClass) cls.push(s.bgClass);
      return `${cls.join(" ")}|${s.fgRgb}|${s.bgRgb}|${s.inverse ? "1" : "0"}`;
    }

    _putChar(ch) {
      const line = this.lines[this.curLine];
      if (this.curCol >= MAX_LINE_LEN) {
        return;
      }
      const key = this._styleKey();
      const targetCol = Math.min(this.curCol, MAX_LINE_LEN - 1);
      while (line.length < targetCol) {
        line.push({ ch: " ", key: "|||0" });
      }
      if (targetCol < line.length) {
        line[targetCol] = { ch, key };
      } else {
        line.push({ ch, key });
      }
      this.curCol = Math.min(MAX_LINE_LEN, targetCol + 1);
    }

    _newline() {
      this.curLine += 1;
      if (this.curLine >= this.lines.length) {
        this.lines.push([]);
      }
      this.curCol = 0;
      if (this.lines.length > MAX_TERM_LINES) {
        const drop = this.lines.length - MAX_TERM_LINES;
        this.lines.splice(0, drop);
        this.curLine = Math.max(0, this.curLine - drop);
      }
    }

    _handleCsi(paramsRaw, cmd) {
      const clean = paramsRaw.replace(/^[?>=]/, "");
      const parts = clean ? clean.split(";").map((x) => parseInt(x, 10) || 0) : [];
      const p0 = parts[0] || 0;

      if (cmd === "m") {
        const nums = parts.length ? parts : [0];
        for (let i = 0; i < nums.length; i++) {
          const n = nums[i];
          if (n === 0) {
            this.style = {
              bold: false,
              dim: false,
              italic: false,
              underline: false,
              inverse: false,
              fgClass: "",
              bgClass: "",
              fgRgb: "",
              bgRgb: "",
            };
          } else if (n === 1) this.style.bold = true;
          else if (n === 2) this.style.dim = true;
          else if (n === 3) this.style.italic = true;
          else if (n === 4) this.style.underline = true;
          else if (n === 7) this.style.inverse = true;
          else if (n === 22) {
            this.style.bold = false;
            this.style.dim = false;
          } else if (n === 23) this.style.italic = false;
          else if (n === 24) this.style.underline = false;
          else if (n === 27) this.style.inverse = false;
          else if ((n >= 30 && n <= 37) || (n >= 90 && n <= 97)) {
            this.style.fgClass = `sq-fg-${n}`;
            this.style.fgRgb = "";
          } else if (n === 39) {
            this.style.fgClass = "";
            this.style.fgRgb = "";
          } else if ((n >= 40 && n <= 47) || (n >= 100 && n <= 107)) {
            this.style.bgClass = `sq-bg-${n}`;
            this.style.bgRgb = "";
          } else if (n === 49) {
            this.style.bgClass = "";
            this.style.bgRgb = "";
          } else if ((n === 38 || n === 48) && nums[i + 1] === 2 && i + 4 < nums.length) {
            const r = Math.min(255, Math.max(0, nums[i + 2]));
            const g = Math.min(255, Math.max(0, nums[i + 3]));
            const b = Math.min(255, Math.max(0, nums[i + 4]));
            if (n === 38) {
              this.style.fgClass = "";
              this.style.fgRgb = `rgb(${r},${g},${b})`;
            } else {
              this.style.bgClass = "";
              this.style.bgRgb = `rgb(${r},${g},${b})`;
            }
            i += 4;
          } else if ((n === 38 || n === 48) && nums[i + 1] === 5 && i + 2 < nums.length) {
            i += 2;
          }
        }
      } else if (cmd === "J") {
        if (p0 === 2 || p0 === 3) {
          this.lines = [[]];
          this.curLine = 0;
          this.curCol = 0;
        }
      } else if (cmd === "K") {
        const line = this.lines[this.curLine];
        if (p0 === 0) {
          line.splice(this.curCol);
        } else if (p0 === 1) {
          for (let j = 0; j < Math.min(this.curCol, line.length); j++) {
            line[j] = { ch: " ", key: "|||0" };
          }
        } else if (p0 === 2) {
          this.lines[this.curLine] = [];
          this.curCol = 0;
        }
      } else if (cmd === "D") {
        this.curCol = Math.max(0, this.curCol - Math.min(MAX_TERM_COLS, Math.max(1, p0)));
      } else if (cmd === "C") {
        this.curCol = Math.min(MAX_TERM_COLS, this.curCol + Math.min(MAX_TERM_COLS, Math.max(1, p0)));
      } else if (cmd === "G") {
        this.curCol = Math.min(MAX_TERM_COLS, Math.max(0, (p0 || 1) - 1));
      } else if (cmd === "H" || cmd === "f") {
        if (parts.length === 0 || (p0 <= 1 && (parts[1] || 1) <= 1)) {
          this.curCol = 0;
        }
      }
    }

    _scheduleRender() {
      if (this.dirty) return;
      this.dirty = true;
      this.rafId = requestAnimationFrame(() => {
        this.dirty = false;
        this._renderNow();
      });
    }

    _renderNow() {
      const elScreen = this.screenEl;
      const nearBottom =
        elScreen.scrollHeight - elScreen.scrollTop - elScreen.clientHeight < 48;
      const frag = document.createDocumentFragment();

      for (let i = 0; i < this.lines.length; i++) {
        const lineCells = this.lines[i];
        const lineDiv = document.createElement("div");
        lineDiv.className = "sq-term-line";
        if (lineCells.length === 0) {
          lineDiv.textContent = "";
        } else {
          let runKey = lineCells[0].key;
          let runText = "";
          const flushRun = () => {
            if (!runText) return;
            const [cls, fgRgb, bgRgb, inv] = runKey.split("|");
            if (!cls && !fgRgb && !bgRgb && inv !== "1") {
              lineDiv.appendChild(document.createTextNode(runText));
            } else {
              const span = document.createElement("span");
              if (cls) span.className = cls;
              if (inv === "1") {
                span.style.backgroundColor = fgRgb || "#e6edf7";
                span.style.color = bgRgb || "#0d111a";
              } else {
                if (fgRgb) span.style.color = fgRgb;
                if (bgRgb) span.style.backgroundColor = bgRgb;
              }
              span.textContent = runText;
              lineDiv.appendChild(span);
            }
          };
          for (let j = 0; j < lineCells.length; j++) {
            const cell = lineCells[j];
            if (cell.key !== runKey) {
              flushRun();
              runKey = cell.key;
              runText = cell.ch;
            } else {
              runText += cell.ch;
            }
          }
          flushRun();
        }
        frag.appendChild(lineDiv);
      }

      elScreen.replaceChildren(frag);
      if (nearBottom) {
        elScreen.scrollTop = elScreen.scrollHeight;
      }
    }
  }

  function createExpandToggleButton(onToggleExpand) {
    const btn = el(
      "button",
      {
        type: "button",
        className: "sq-btn",
        "aria-pressed": "false",
        title: "Expand to full viewport",
      },
      "⤢ Expand"
    );
    btn.addEventListener("click", () => onToggleExpand());
    return {
      btn,
      setExpanded(expanded) {
        const isExp = Boolean(expanded);
        btn.setAttribute("aria-pressed", String(isExp));
        btn.textContent = isExp ? "⤡ Restore" : "⤢ Expand";
        btn.title = isExp ? "Restore drawer height" : "Expand to full viewport";
      },
    };
  }

  function shellOptionsForOs(detectedOs) {
    if (detectedOs === "windows") {
      return [
        ["windows:powershell", "PowerShell (COM1)"],
        ["windows:cmd", "Command Prompt (COM1)"],
      ];
    }
    if (detectedOs === "macos") {
      return [
        ["macos:zsh", "zsh (cu.serial1)"],
        ["macos:sh", "sh (cu.serial1)"],
        ["macos:bash", "bash (cu.serial1)"],
      ];
    }
    if (detectedOs === "linux") {
      return [
        ["linux:bash", "bash (ttyS0)"],
        ["linux:sh", "sh (ttyS0)"],
        ["linux:zsh", "zsh (ttyS0)"],
      ];
    }
    return [
      ["windows:powershell", "Windows — PowerShell (COM1)"],
      ["windows:cmd", "Windows — Command Prompt (COM1)"],
      ["macos:zsh", "macOS — zsh (cu.serial1)"],
      ["linux:bash", "Linux — bash (ttyS0)"],
    ];
  }

  /* ------------------------------------------------------------------ */
  /* Serial Console Component (Drawer tab + Standalone ./sq/serial)      */
  /* ------------------------------------------------------------------ */
  function createSerialPanel(container, opts) {
    const owner = opts.owner || "web-drawer";
    const onToggleExpand = typeof opts.onToggleExpand === "function" ? opts.onToggleExpand : null;
    const meta = opts.meta || {};
    const isBasicAuth = meta.auth_mode === "basic";
    const serialTokenRequired = !isBasicAuth && meta.serial_auth_required !== false;

    let ws = null;
    let connected = false;
    let leaseId = null;
    let clipboardSyncEnabled = false;

    const wrap = el("div", { className: "sq-term-wrap" });

    // Toolbar
    const toolbar = el("div", { className: "sq-toolbar" });
    const leftGroup = el("div", { className: "sq-toolbar-group" });
    const statusBadge = el("span", { className: "sq-badge" });
    const statusDot = el("span", { className: "sq-dot" });
    const statusLabel = el("span", {}, "Disconnected");
    statusBadge.append(statusDot, statusLabel);
    leftGroup.append(statusBadge);

    const rightGroup = el("div", { className: "sq-toolbar-group" });
    const osSelect = el("select", {
      className: "sq-select",
      "aria-label": "Target shell",
    });
    for (const [val, label] of shellOptionsForOs(meta.detected_os)) {
      osSelect.appendChild(el("option", { value: val }, label));
    }
    const bootBtn = el("button", { type: "button", className: "sq-btn", disabled: true }, "Bootstrap");
    const clipSyncBtn = el(
      "button",
      {
        type: "button",
        className: "sq-btn",
        "aria-pressed": "false",
        title: "Toggle in-band zero-install clipboard sync over serial",
        disabled: true,
      },
      "Clipboard Sync"
    );
    const guestToHostInput = el("input", {
      type: "checkbox",
      checked: true,
      disabled: true,
    });
    const guestToHostLabel = el(
      "label",
      { className: "sq-check-label", title: "Allow guest clipboard changes to sync to host" },
      [guestToHostInput, "Guest → Host"]
    );
    const breakBtn = el("button", { type: "button", className: "sq-btn", disabled: true }, "Send Break");
    const clearBtn = el("button", { type: "button", className: "sq-btn" }, "Clear");
    const toggleBtn = el("button", { type: "button", className: "sq-btn" }, "Connect");

    rightGroup.append(osSelect, bootBtn, clipSyncBtn, guestToHostLabel, breakBtn, clearBtn, toggleBtn);
    const expandCtrl = onToggleExpand ? createExpandToggleButton(onToggleExpand) : null;
    if (expandCtrl) {
      rightGroup.append(expandCtrl.btn);
    }
    toolbar.append(leftGroup, rightGroup);

    // Banner (status / errors)
    const banner = el("div", { className: "sq-banner", hidden: true, role: "status" });
    const bannerText = el("span");
    const bannerRetry = el("button", { type: "button", className: "sq-btn", hidden: true }, "Retry");
    banner.append(bannerText, bannerRetry);

    // Token unlock form (sessionStorage only; never in URL!)
    const authBar = el("form", { className: "sq-auth-bar" });
    const tokenInput = el("input", {
      type: "password",
      className: "sq-input",
      placeholder: "Enter AUTOMATION_TOKEN (stored in sessionStorage only)",
      autocomplete: "off",
      "aria-label": "Automation Bearer token",
    });
    const unlockBtn = el("button", { type: "submit", className: "sq-btn sq-btn-primary" }, "Unlock & Connect");
    const forgetBtn = el("button", { type: "button", className: "sq-btn sq-btn-ghost" }, "Clear Token");
    authBar.append(tokenInput, unlockBtn, forgetBtn);

    // Terminal output screen
    const screen = el("div", {
      className: "sq-term-screen sq-scroller",
      tabindex: "0",
      role: "log",
      "aria-label": "Serial console output",
    });
    const term = new AnsiTerminal(screen);

    wrap.append(toolbar, banner, authBar, screen);
    container.replaceChildren(wrap);

    function setBanner(msg, isError, showRetry) {
      if (!msg) {
        banner.hidden = true;
        return;
      }
      banner.hidden = false;
      banner.className = isError ? "sq-banner sq-banner-err" : "sq-banner";
      bannerText.textContent = msg;
      bannerRetry.hidden = !showRetry;
    }

    function setStatus(state, label) {
      statusDot.className =
        state === "ok"
          ? "sq-dot sq-dot-ok"
          : state === "warn"
            ? "sq-dot sq-dot-warn"
            : state === "err"
              ? "sq-dot sq-dot-err"
              : "sq-dot";
      statusLabel.textContent = label;
      bootBtn.disabled = !connected;
      clipSyncBtn.disabled = !connected;
      guestToHostInput.disabled = !connected;
      if (!connected) {
        clipboardSyncEnabled = false;
        clipSyncBtn.setAttribute("aria-pressed", "false");
      }
      breakBtn.disabled = !connected;
      toggleBtn.textContent = connected ? "Disconnect" : "Connect";
    }

    function sendJson(obj) {
      if (ws && ws.readyState === WebSocket.OPEN) {
        ws.send(JSON.stringify(obj));
      }
    }

    function releaseAndClose() {
      if (ws) {
        try {
          if (ws.readyState === WebSocket.OPEN) {
            ws.send(JSON.stringify({ type: "release" }));
          }
          ws.close();
        } catch (_e) {
          // ignore
        }
        ws = null;
      }
      connected = false;
      leaseId = null;
      setStatus("idle", "Disconnected");
    }

    function connect(explicitToken) {
      if (meta.serial_enabled === false) {
        setBanner("Serial console is disabled (set AUTOMATION_ENABLE_SERIAL=true).", false, false);
        authBar.hidden = true;
        return;
      }
      let token = "";
      if (serialTokenRequired) {
        token = (explicitToken !== undefined ? explicitToken : getStoredToken()).trim();
        if (!token) {
          authBar.hidden = false;
          setStatus("warn", "Locked");
          return;
        }
        setStoredToken(token);
      }
      authBar.hidden = true;
      setBanner("", false, false);
      releaseAndClose();
      setStatus("warn", "Connecting…");

      const sock = new WebSocket(wsUrl("serial/ws"));
      ws = sock;

      sock.addEventListener("open", () => {
        const payload = serialTokenRequired
          ? { type: "auth", token, owner }
          : { type: "auth", owner };
        sock.send(JSON.stringify(payload));
      });

      sock.addEventListener("message", (ev) => {
        if (sock !== ws) return;
        let msg;
        try {
          msg = JSON.parse(String(ev.data));
        } catch (_e) {
          return;
        }
        if (msg.type === "auth_ok") {
          connected = true;
          leaseId = msg.lease_id || null;
          const chardev = msg.chardev || "detached";
          setStatus(msg.attached ? "ok" : "warn", msg.attached ? `Connected (${chardev})` : "Waiting for UART");
          if (msg.backlog_b64) {
            term.clear();
            term.writeBytes(decodeBase64ToBytes(msg.backlog_b64));
          }
          screen.focus();
        } else if (msg.type === "output") {
          if (msg.data_b64) {
            term.writeBytes(decodeBase64ToBytes(msg.data_b64));
          }
        } else if (msg.type === "status") {
          const chardev = msg.chardev || "detached";
          setStatus(msg.attached ? "ok" : "warn", msg.attached ? `Connected (${chardev})` : "Waiting for UART");
        } else if (msg.type === "bootstrap_result") {
          setBanner(
            msg.ok && msg.ready
              ? `Bootstrap ready (${msg.detail || "OK"}).`
              : `Bootstrap failed: ${msg.detail || "timeout"}`,
            !(msg.ok && msg.ready),
            false
          );
        } else if (msg.type === "error") {
          const code = Number(msg.code) || 0;
          const errText = msg.message || `Error ${code}`;
          if (code === 401) {
            if (serialTokenRequired) {
              setStoredToken("");
              tokenInput.value = "";
              authBar.hidden = false;
            }
            setStatus("err", "Auth failed");
            setBanner(`Authentication rejected (401): ${errText}`, true, !serialTokenRequired);
          } else if (code === 409) {
            setStatus("warn", "Lease busy (409)");
            setBanner(`Serial lease held by another session (409): ${errText}`, true, true);
          } else {
            setStatus("err", `Error ${code || ""}`.trim());
            setBanner(errText, true, true);
          }
        }
      });

      sock.addEventListener("close", () => {
        if (sock !== ws) return;
        ws = null;
        connected = false;
        leaseId = null;
        if (statusLabel.textContent !== "Auth failed" && statusLabel.textContent !== "Lease busy (409)") {
          setStatus("idle", "Disconnected");
        }
      });

      sock.addEventListener("error", () => {
        if (sock !== ws) return;
        setBanner("WebSocket transport error.", true, true);
      });
    }

    authBar.addEventListener("submit", (e) => {
      e.preventDefault();
      connect(tokenInput.value);
    });

    forgetBtn.addEventListener("click", () => {
      setStoredToken("");
      tokenInput.value = "";
      releaseAndClose();
      authBar.hidden = false;
    });

    bannerRetry.addEventListener("click", () => connect());

    toggleBtn.addEventListener("click", () => {
      if (connected || ws) {
        releaseAndClose();
      } else {
        connect();
      }
    });

    clearBtn.addEventListener("click", () => {
      term.clear();
      screen.focus();
    });

    breakBtn.addEventListener("click", () => {
      if (!connected) return;
      sendJson({ type: "break" });
      setBanner("Sent serial BREAK signal.", false, false);
      screen.focus();
    });

    bootBtn.addEventListener("click", () => {
      if (!connected) return;
      const [os, shell] = osSelect.value.split(":");
      sendJson({ type: "bootstrap", os, shell });
      setBanner(`Bootstrapping ${os} (${shell})…`, false, false);
      screen.focus();
    });

    clipSyncBtn.addEventListener("click", () => {
      if (!connected) return;
      clipboardSyncEnabled = !clipboardSyncEnabled;
      clipSyncBtn.setAttribute("aria-pressed", String(clipboardSyncEnabled));
      sendJson({
        type: "clipboard_sync",
        enabled: clipboardSyncEnabled,
        guest_to_host: Boolean(guestToHostInput.checked),
      });
      setBanner(
        clipboardSyncEnabled
          ? `Clipboard sync enabled (${guestToHostInput.checked ? "bidirectional" : "host → guest"}).`
          : "Clipboard sync disabled.",
        false,
        false
      );
      screen.focus();
    });

    guestToHostInput.addEventListener("change", () => {
      if (!connected || !clipboardSyncEnabled) return;
      sendJson({
        type: "clipboard_sync",
        enabled: true,
        guest_to_host: Boolean(guestToHostInput.checked),
      });
    });

    // Keyboard forwarding (only when terminal screen has focus)
    screen.addEventListener("keydown", (e) => {
      if (!connected) return;
      // Allow Ctrl+Shift+C (copy) and Ctrl+Shift+V (paste) and Ctrl+Shift+` (drawer toggle)
      if (e.ctrlKey && e.shiftKey && (e.key === "C" || e.key === "V" || e.code === "Backquote")) {
        return;
      }
      let seq = null;
      if (e.ctrlKey && !e.altKey && !e.metaKey && e.key.length === 1) {
        const upper = e.key.toUpperCase().charCodeAt(0);
        if (upper >= 65 && upper <= 90) {
          seq = String.fromCharCode(upper - 64);
        }
      } else if (!e.ctrlKey && !e.altKey && !e.metaKey) {
        switch (e.key) {
          case "Enter": seq = "\r"; break;
          case "Backspace": seq = "\x7f"; break;
          case "Tab": seq = "\t"; break;
          case "Escape": seq = "\x1b"; break;
          case "ArrowUp": seq = "\x1b[A"; break;
          case "ArrowDown": seq = "\x1b[B"; break;
          case "ArrowRight": seq = "\x1b[C"; break;
          case "ArrowLeft": seq = "\x1b[D"; break;
          case "Home": seq = "\x1b[H"; break;
          case "End": seq = "\x1b[F"; break;
          case "Delete": seq = "\x1b[3~"; break;
          case "PageUp": seq = "\x1b[5~"; break;
          case "PageDown": seq = "\x1b[6~"; break;
          default:
            if (e.key.length === 1) seq = e.key;
        }
      }
      if (seq !== null) {
        e.preventDefault();
        e.stopPropagation();
        sendJson({ type: "input", data: seq });
      }
    });

    screen.addEventListener("paste", (e) => {
      if (!connected) return;
      const text = e.clipboardData ? e.clipboardData.getData("text/plain") : "";
      if (text) {
        e.preventDefault();
        e.stopPropagation();
        sendJson({ type: "input", data: text });
      }
    });

    window.addEventListener("beforeunload", releaseAndClose);

    if (meta.serial_enabled === false) {
      setBanner("Serial console is disabled (AUTOMATION_ENABLE_SERIAL=false).", false, false);
      authBar.hidden = true;
      toggleBtn.disabled = true;
    } else if (!serialTokenRequired) {
      authBar.hidden = true;
      if (opts.autoConnect) connect();
    } else if (getStoredToken()) {
      authBar.hidden = true;
      if (opts.autoConnect) connect();
    }

    return {
      connectIfReady() {
        if (!connected && !ws && meta.serial_enabled !== false && (!serialTokenRequired || getStoredToken())) {
          connect();
        }
      },
      disconnect: releaseAndClose,
      focus() {
        if (authBar.hidden) screen.focus();
        else tokenInput.focus();
      },
      setExpanded(expanded) {
        if (expandCtrl) expandCtrl.setExpanded(expanded);
      },
    };
  }

  /* ------------------------------------------------------------------ */
  /* Inline Files View Component (Drawer tab + Standalone ./sq/files)    */
  /* ------------------------------------------------------------------ */
  function createFilesPanel(container, opts) {
    const onToggleExpand = typeof opts.onToggleExpand === "function" ? opts.onToggleExpand : null;
    const meta = opts.meta || {};
    const filesMode = meta.files_mode || "none";
    const filesEnabled = Boolean(meta.files_enabled) && filesMode !== "none";
    const isBasicAuth = meta.auth_mode === "basic";
    const useDownloadTicket = Boolean(meta.files_auth_required);
    const filesTokenRequired =
      !isBasicAuth &&
      (meta.files_token_required !== undefined
        ? Boolean(meta.files_token_required)
        : meta.token_required !== undefined
          ? Boolean(meta.token_required)
          : Boolean(meta.files_auth_required));
    const canUpload = filesMode === "upload" || filesMode === "both";
    const canDownload = filesMode === "download" || filesMode === "both";

    let currentPath = "";
    let sortCol = "name";
    let sortDir = "ascending";
    let dragDepth = 0;

    const wrap = el("div", { className: "sq-files-wrap" });

    // Toolbar
    const toolbar = el("div", { className: "sq-toolbar" });
    const leftGroup = el("div", { className: "sq-toolbar-group" });
    const modeBadge = el("span", { className: "sq-badge" }, `Mode: ${filesMode}`);
    leftGroup.append(modeBadge);

    const rightGroup = el("div", { className: "sq-toolbar-group" });
    const fileInput = el("input", { type: "file", multiple: true, hidden: true });
    const uploadBtn = el(
      "button",
      { type: "button", className: "sq-btn sq-btn-primary", hidden: !canUpload },
      "Upload"
    );
    const mkdirBtn = el(
      "button",
      { type: "button", className: "sq-btn", hidden: !canUpload },
      "New Folder"
    );
    const refreshBtn = el("button", { type: "button", className: "sq-btn" }, "Refresh");
    rightGroup.append(fileInput, uploadBtn, mkdirBtn, refreshBtn);

    const expandCtrl = onToggleExpand ? createExpandToggleButton(onToggleExpand) : null;
    if (expandCtrl) {
      rightGroup.append(expandCtrl.btn);
    }
    toolbar.append(leftGroup, rightGroup);

    // Banner + Auth Bar + Mkdir Bar + Upload Progress Bar
    const banner = el("div", { className: "sq-banner", hidden: true, role: "status" });
    const bannerText = el("span");
    banner.append(bannerText);

    const authBar = el("form", { className: "sq-auth-bar", hidden: true });
    const tokenInput = el("input", {
      type: "password",
      className: "sq-input",
      placeholder: "Enter AUTOMATION_TOKEN for file access (sessionStorage only)",
      autocomplete: "off",
      "aria-label": "Automation Bearer token for files",
    });
    const authBtn = el("button", { type: "submit", className: "sq-btn sq-btn-primary" }, "Unlock Files");
    authBar.append(tokenInput, authBtn);

    const mkdirBar = el("form", { className: "sq-mkdir-bar", hidden: true });
    const mkdirInput = el("input", {
      type: "text",
      className: "sq-input",
      placeholder: "Folder name",
      "aria-label": "New folder name",
    });
    const mkdirSubmit = el("button", { type: "submit", className: "sq-btn sq-btn-primary" }, "Create");
    const mkdirCancel = el("button", { type: "button", className: "sq-btn sq-btn-ghost" }, "Cancel");
    mkdirBar.append(mkdirInput, mkdirSubmit, mkdirCancel);

    const uploadBar = el("div", { className: "sq-upload-bar", hidden: true });
    const uploadLabel = el("span", {}, "Uploading…");
    const progressEl = el("progress", {
      className: "sq-progress",
      max: "100",
      value: "0",
      "aria-label": "File upload progress",
    });
    const uploadMeta = el("span", { className: "sq-upload-meta" }, "0%");
    const uploadRetryBtn = el("button", { type: "button", className: "sq-btn sq-btn-primary", hidden: true }, "Retry / Resume");
    const uploadCancelBtn = el("button", { type: "button", className: "sq-btn sq-btn-danger" }, "Cancel");
    uploadBar.append(uploadLabel, progressEl, uploadMeta, uploadRetryBtn, uploadCancelBtn);

    // Breadcrumbs
    const breadcrumbs = el("nav", { className: "sq-breadcrumbs", "aria-label": "Folder path" });

    // Sortable Table Region
    const tableRegion = el("div", {
      className: "sq-table-region sq-scroller",
      role: "region",
      "aria-labelledby": "sq-files-caption",
      tabindex: "0",
    });
    const table = el("table", { className: "sq-table" });
    const caption = el("caption", { id: "sq-files-caption", className: "sq-sr-only" }, "Shared files");
    const thead = el("thead");
    const headRow = el("tr");

    function makeSortTh(colKey, label, dataType) {
      const th = el("th", { scope: "col", "data-col": colKey, "data-type": dataType });
      if (colKey === sortCol) th.setAttribute("aria-sort", sortDir);
      const btn = el("button", {
        type: "button",
        className: "sq-sort-btn",
        "aria-description": "Sortable",
      });
      btn.append(document.createTextNode(label), el("span", { className: "sq-sort-icon", "aria-hidden": "true" }));
      btn.addEventListener("click", () => sortByColumn(th));
      th.appendChild(btn);
      return th;
    }

    headRow.append(
      makeSortTh("name", "Name", "text"),
      makeSortTh("size", "Size", "number"),
      makeSortTh("mtime", "Modified", "number"),
      el("th", { scope: "col", className: "sq-col-actions" }, "Actions")
    );
    thead.appendChild(headRow);
    const tbody = el("tbody");
    table.append(caption, thead, tbody);
    tableRegion.appendChild(table);

    const liveStatus = el("div", { className: "sq-sr-only", role: "status", "aria-live": "polite" });
    const dropOverlay = el("div", { className: "sq-drop-overlay", hidden: true }, "Drop files to upload");

    wrap.append(toolbar, banner, authBar, mkdirBar, uploadBar, breadcrumbs, tableRegion, liveStatus, dropOverlay);
    container.replaceChildren(wrap);

    function setBanner(msg, isError) {
      if (!msg) {
        banner.hidden = true;
        return;
      }
      banner.hidden = false;
      banner.className = isError ? "sq-banner sq-banner-err" : "sq-banner";
      bannerText.textContent = msg;
    }

    function authHeaders() {
      if (isBasicAuth) {
        return { "X-Selkies-CSRF": "1" };
      }
      const token = getStoredToken();
      return token
        ? { Authorization: `Bearer ${token}`, "X-Selkies-CSRF": "1" }
        : { "X-Selkies-CSRF": "1" };
    }

    function joinRel(base, name) {
      return base ? `${base}/${name}` : name;
    }

    function renderBreadcrumbs() {
      const frag = document.createDocumentFragment();
      const rootBtn = el("button", { type: "button", className: "sq-crumb-btn" }, "Root");
      rootBtn.addEventListener("click", () => loadDir(""));
      frag.appendChild(rootBtn);

      if (currentPath) {
        const parts = currentPath.split("/").filter(Boolean);
        let acc = "";
        for (const part of parts) {
          acc = acc ? `${acc}/${part}` : part;
          const target = acc;
          frag.appendChild(el("span", { className: "sq-crumb-sep", "aria-hidden": "true" }, "/"));
          const btn = el("button", { type: "button", className: "sq-crumb-btn" }, part);
          btn.addEventListener("click", () => loadDir(target));
          frag.appendChild(btn);
        }
      }
      breadcrumbs.replaceChildren(frag);
    }

    function reorderRows(rows) {
      for (const row of rows) {
        if (typeof tbody.moveBefore === "function") {
          tbody.moveBefore(row, null);
        } else {
          tbody.appendChild(row);
        }
      }
    }

    function applySort() {
      const ths = Array.from(headRow.cells);
      const activeTh = ths.find((th) => th.dataset.col === sortCol);
      if (!activeTh) return;
      const colIdx = activeTh.cellIndex;
      const dataType = activeTh.dataset.type || "text";
      const factor = sortDir === "ascending" ? 1 : -1;

      const allRows = Array.from(tbody.rows);
      const parentRows = allRows.filter((r) => r.dataset.parent === "1");
      const dataRows = allRows.filter((r) => r.dataset.parent !== "1" && r.dataset.empty !== "1");

      dataRows.sort((a, b) => {
        const dirA = a.dataset.dir === "1" ? 0 : 1;
        const dirB = b.dataset.dir === "1" ? 0 : 1;
        if (dirA !== dirB) return dirA - dirB;
        const cellA = a.cells[colIdx];
        const cellB = b.cells[colIdx];
        const valA = cellA.dataset.value ?? cellA.textContent.trim();
        const valB = cellB.dataset.value ?? cellB.textContent.trim();
        return factor * (dataType === "number" ? Number(valA) - Number(valB) : COLLATOR.compare(valA, valB));
      });

      reorderRows([...parentRows, ...dataRows]);
    }

    function sortByColumn(th) {
      const col = th.dataset.col;
      if (!col) return;
      sortDir = sortCol === col && sortDir === "ascending" ? "descending" : "ascending";
      sortCol = col;
      for (const cell of headRow.cells) {
        cell.removeAttribute("aria-sort");
      }
      th.setAttribute("aria-sort", sortDir);
      applySort();
      liveStatus.textContent = `Sorted by ${col}, ${sortDir}`;
    }

    async function downloadFile(relPath, fileName) {
      if (!useDownloadTicket) {
        const url = sqUrl(`files/download?path=${encodeURIComponent(relPath)}`);
        const a = el("a", { href: url, download: fileName, rel: "noreferrer" });
        document.body.appendChild(a);
        a.click();
        a.remove();
        return;
      }
      try {
        const resp = await fetch(sqUrl("files/download-ticket"), {
          method: "POST",
          headers: { "Content-Type": "application/json", ...authHeaders() },
          body: JSON.stringify({ path: relPath }),
          cache: "no-store",
          credentials: "same-origin",
        });
        if (resp.status === 401) {
          if (filesTokenRequired) authBar.hidden = false;
          setBanner("Authentication required to download files.", true);
          return;
        }
        if (!resp.ok) {
          const errBody = await resp.json().catch(() => ({}));
          throw new Error(errBody.error || `HTTP ${resp.status}`);
        }
        const data = await resp.json();
        let ticketUrl;
        if (data.ticket) {
          ticketUrl = sqUrl(`files/download?ticket=${encodeURIComponent(data.ticket)}`);
        } else if (data.url) {
          const stripped = String(data.url).replace(/^(?:\.\/|\/)?sq\//, "");
          ticketUrl = sqUrl(stripped);
        } else {
          ticketUrl = sqUrl("files/download");
        }
        const a = el("a", { href: ticketUrl, download: fileName, rel: "noreferrer" });
        document.body.appendChild(a);
        a.click();
        a.remove();
      } catch (err) {
        setBanner(`Download failed: ${err.message}`, true);
      }
    }

    async function deleteItem(relPath) {
      try {
        const resp = await fetch(sqUrl(`files/item?path=${encodeURIComponent(relPath)}`), {
          method: "DELETE",
          headers: authHeaders(),
          credentials: "same-origin",
        });
        if (resp.status === 401) {
          if (filesTokenRequired) authBar.hidden = false;
          setBanner("Authentication required to delete items.", true);
          return;
        }
        if (!resp.ok) {
          const errBody = await resp.json().catch(() => ({}));
          throw new Error(errBody.error || `HTTP ${resp.status}`);
        }
        liveStatus.textContent = `Deleted ${relPath}`;
        await loadDir(currentPath);
      } catch (err) {
        setBanner(`Delete failed: ${err.message}`, true);
      }
    }

    function renderEntries(entries) {
      const frag = document.createDocumentFragment();
      if (currentPath) {
        const parentPath = currentPath.includes("/") ? currentPath.slice(0, currentPath.lastIndexOf("/")) : "";
        const tr = el("tr", { "data-parent": "1" });
        const tdName = el("td");
        const upBtn = el("button", { type: "button", className: "sq-file-link sq-file-dir" }, "📁 ..");
        upBtn.addEventListener("click", () => loadDir(parentPath));
        tdName.appendChild(upBtn);
        tr.append(tdName, el("td", { className: "sq-col-size" }, "—"), el("td", { className: "sq-col-mtime" }, "—"), el("td"));
        frag.appendChild(tr);
      }

      if (!entries.length) {
        const tr = el("tr", { "data-empty": "1" });
        const td = el("td", { colspan: "4", className: "sq-empty-state" }, canUpload ? "Empty folder — drop files here to upload." : "Empty folder.");
        tr.appendChild(td);
        frag.appendChild(tr);
        tbody.replaceChildren(frag);
        return;
      }

      for (const item of entries) {
        const relPath = joinRel(currentPath, item.name);
        const tr = el("tr", { "data-dir": item.is_dir ? "1" : "0" });

        const tdName = el("td", { "data-value": item.name });
        if (item.is_dir) {
          const btn = el("button", { type: "button", className: "sq-file-link sq-file-dir" }, `📁 ${item.name}`);
          btn.addEventListener("click", () => loadDir(relPath));
          tdName.appendChild(btn);
        } else {
          const label = el("span", { className: "sq-file-link" }, `📄 ${item.name}`);
          if (canDownload) {
            const btn = el("button", { type: "button", className: "sq-file-link" }, `📄 ${item.name}`);
            btn.addEventListener("click", () => downloadFile(relPath, item.name));
            tdName.appendChild(btn);
          } else {
            tdName.appendChild(label);
          }
        }

        const tdSize = el(
          "td",
          { className: "sq-col-size", "data-value": item.is_dir ? -1 : Number(item.size || 0) },
          item.is_dir ? "—" : formatBytes(item.size)
        );
        const tdMtime = el(
          "td",
          { className: "sq-col-mtime", "data-value": Number(item.modified_ms || 0) },
          formatDate(item.modified_ms)
        );

        const tdAct = el("td", { className: "sq-col-actions" });
        const actGroup = el("div", { className: "sq-row-actions" });
        if (!item.is_dir && canDownload) {
          const dlBtn = el("button", { type: "button", className: "sq-btn" }, "Download");
          dlBtn.addEventListener("click", () => downloadFile(relPath, item.name));
          actGroup.appendChild(dlBtn);
        }
        if (canUpload) {
          const delBtn = el("button", { type: "button", className: "sq-btn sq-btn-danger" }, "Delete");
          const confirmBtn = el("button", { type: "button", className: "sq-btn sq-btn-danger", hidden: true }, "Confirm");
          const cancelBtn = el("button", { type: "button", className: "sq-btn sq-btn-ghost", hidden: true }, "Cancel");

          delBtn.addEventListener("click", () => {
            delBtn.hidden = true;
            confirmBtn.hidden = false;
            cancelBtn.hidden = false;
            confirmBtn.focus();
          });
          cancelBtn.addEventListener("click", () => {
            confirmBtn.hidden = true;
            cancelBtn.hidden = true;
            delBtn.hidden = false;
            delBtn.focus();
          });
          confirmBtn.addEventListener("click", () => deleteItem(relPath));
          actGroup.append(delBtn, confirmBtn, cancelBtn);
        }
        tdAct.appendChild(actGroup);

        tr.append(tdName, tdSize, tdMtime, tdAct);
        frag.appendChild(tr);
      }

      tbody.replaceChildren(frag);
      applySort();
    }

    async function loadDir(relPath) {
      if (!filesEnabled) {
        setBanner("File transfers are disabled (ENABLE_FILE_TRANSFERS=none).", false);
        return;
      }
      if (filesTokenRequired && !getStoredToken()) {
        authBar.hidden = false;
        setBanner("Enter AUTOMATION_TOKEN to access shared files.", false);
        return;
      }
      setBanner("", false);
      try {
        const resp = await fetch(sqUrl(`files/list?path=${encodeURIComponent(relPath)}`), {
          headers: authHeaders(),
          cache: "no-store",
          credentials: "same-origin",
        });
        if (resp.status === 401) {
          if (filesTokenRequired) {
            setStoredToken("");
            authBar.hidden = false;
            setBanner("Authentication rejected (401). Please re-enter AUTOMATION_TOKEN.", true);
          } else {
            setBanner("Authentication rejected (401).", true);
          }
          return;
        }
        if (!resp.ok) {
          const errBody = await resp.json().catch(() => ({}));
          throw new Error(errBody.error || `HTTP ${resp.status}`);
        }
        const data = await resp.json();
        authBar.hidden = true;
        currentPath = data.path || "";
        renderBreadcrumbs();
        renderEntries(Array.isArray(data.entries) ? data.entries : []);
      } catch (err) {
        setBanner(`Failed to list files: ${err.message}`, true);
      }
    }

    let activeXhr = null;
    let uploadCancelled = false;
    let activeUploadSessionId = null;
    let pendingResume = null;

    function formatEta(secs) {
      if (!Number.isFinite(secs) || secs < 0) return "";
      const s = Math.round(secs);
      if (s < 60) return `${s}s left`;
      const m = Math.floor(s / 60);
      const rem = s % 60;
      if (m < 60) return `${m}m ${rem}s left`;
      const h = Math.floor(m / 60);
      return `${h}h ${m % 60}m left`;
    }

    function updateUploadStats(sentBytes, totalBytes, startedAtMs, baseOffset) {
      const pct = totalBytes > 0 ? Math.min(100, Math.round((sentBytes / totalBytes) * 100)) : 100;
      progressEl.value = pct;
      const elapsedSec = Math.max(0.05, (performance.now() - startedAtMs) / 1000);
      const deltaBytes = Math.max(0, sentBytes - baseOffset);
      const rateBps = deltaBytes / elapsedSec;
      const rateStr = rateBps > 0 ? `${(rateBps / (1024 * 1024)).toFixed(1)} MB/s` : "…";
      const etaStr = rateBps > 0 && totalBytes > sentBytes ? ` · ${formatEta((totalBytes - sentBytes) / rateBps)}` : "";
      uploadMeta.textContent = `${pct}% · ${rateStr}${etaStr}`;
    }

    function sendChunkXhr(sessionId, offset, blobSlice, onProgress) {
      return new Promise((resolve, reject) => {
        const xhr = new XMLHttpRequest();
        activeXhr = xhr;
        xhr.open("PATCH", sqUrl(`files/uploads/${encodeURIComponent(sessionId)}`), true);
        if (!isBasicAuth) {
          const token = getStoredToken();
          if (token) xhr.setRequestHeader("Authorization", `Bearer ${token}`);
        }
        xhr.setRequestHeader("X-Selkies-CSRF", "1");
        xhr.setRequestHeader("Content-Type", "application/octet-stream");
        xhr.setRequestHeader("X-Upload-Offset", String(offset));

        xhr.upload.addEventListener("progress", (ev) => {
          if (ev.lengthComputable) {
            onProgress(ev.loaded);
          }
        });

        xhr.addEventListener("load", () => {
          activeXhr = null;
          if (xhr.status === 204 || (xhr.status >= 200 && xhr.status < 300)) {
            const nextHdr = xhr.getResponseHeader("X-Upload-Offset");
            const nextOffset = nextHdr !== null ? parseInt(nextHdr, 10) : offset + blobSlice.size;
            resolve({ conflict: false, offset: Number.isFinite(nextOffset) ? nextOffset : offset + blobSlice.size });
          } else if (xhr.status === 409) {
            const authHdr = xhr.getResponseHeader("X-Upload-Offset");
            const authOffset = authHdr !== null ? parseInt(authHdr, 10) : NaN;
            resolve({ conflict: true, offset: Number.isFinite(authOffset) ? authOffset : null });
          } else if (xhr.status === 401) {
            if (filesTokenRequired) authBar.hidden = false;
            reject(new Error("401 Unauthorized"));
          } else if (xhr.status === 507) {
            reject(new Error("507 Insufficient Storage"));
          } else {
            let msg = `HTTP ${xhr.status}`;
            try {
              const body = JSON.parse(xhr.responseText);
              if (body && body.error) msg = body.error;
            } catch (_e) {
              // ignore
            }
            reject(new Error(msg));
          }
        });

        xhr.addEventListener("abort", () => {
          activeXhr = null;
          reject(new Error("Upload cancelled"));
        });
        xhr.addEventListener("error", () => {
          activeXhr = null;
          reject(new Error("Network error"));
        });
        xhr.send(blobSlice);
      });
    }

    async function cancelActiveUploadSession() {
      uploadCancelled = true;
      if (activeXhr) {
        try {
          activeXhr.abort();
        } catch (_e) {
          // ignore
        }
        activeXhr = null;
      }
      const sid = activeUploadSessionId || (pendingResume && pendingResume.sessionId);
      activeUploadSessionId = null;
      pendingResume = null;
      if (sid) {
        try {
          await fetch(sqUrl(`files/uploads/${encodeURIComponent(sid)}`), {
            method: "DELETE",
            headers: authHeaders(),
            credentials: "same-origin",
          });
        } catch (_e) {
          // ignore cleanup failure
        }
      }
      uploadRetryBtn.hidden = true;
      uploadBar.hidden = true;
      setBanner("Upload cancelled.", false);
    }

    async function uploadSingleFileChunked(file, idx, total, resumeSession) {
      const defaultChunk = Number(meta.files_chunk_bytes) || 16777216;
      let sessionId = resumeSession ? resumeSession.sessionId : null;
      let offset = 0;
      let chunkBytes = defaultChunk;

      if (sessionId) {
        const statusResp = await fetch(sqUrl(`files/uploads/${encodeURIComponent(sessionId)}`), {
          headers: authHeaders(),
          cache: "no-store",
          credentials: "same-origin",
        });
        if (statusResp.ok) {
          const st = await statusResp.json();
          offset = Number(st.offset) || 0;
          chunkBytes = Number(st.chunk_size || st.chunk_bytes) || defaultChunk;
        } else {
          sessionId = null;
        }
      }

      if (!sessionId) {
        const initResp = await fetch(sqUrl("files/uploads"), {
          method: "POST",
          headers: { "Content-Type": "application/json", ...authHeaders() },
          credentials: "same-origin",
          body: JSON.stringify({
            path: currentPath,
            filename: file.name,
            size: file.size,
            overwrite: true,
          }),
        });
        if (initResp.status === 401) {
          if (filesTokenRequired) authBar.hidden = false;
          throw new Error("401 Unauthorized");
        }
        if (initResp.status === 507) {
          throw new Error("507 Insufficient Storage");
        }
        if (!initResp.ok) {
          const errBody = await initResp.json().catch(() => ({}));
          throw new Error(errBody.error || `HTTP ${initResp.status}`);
        }
        const initData = await initResp.json();
        sessionId = String(initData.upload_id || initData.id || "");
        if (!sessionId) throw new Error("Server returned empty upload_id");
        offset = Number(initData.offset) || 0;
        chunkBytes = Number(initData.chunk_size || initData.chunk_bytes) || defaultChunk;
      }

      activeUploadSessionId = sessionId;
      uploadLabel.textContent = `Uploading (${idx + 1}/${total}): ${file.name}`;
      const startedAtMs = performance.now();
      const baseOffset = offset;
      updateUploadStats(offset, file.size, startedAtMs, baseOffset);

      let conflictRetries = 0;
      while (offset < file.size) {
        if (uploadCancelled) throw new Error("Upload cancelled");
        const end = Math.min(file.size, offset + chunkBytes);
        const slice = file.slice(offset, end);
        const chunkStart = offset;
        let res;
        try {
          res = await sendChunkXhr(sessionId, chunkStart, slice, (loaded) => {
            updateUploadStats(chunkStart + loaded, file.size, startedAtMs, baseOffset);
          });
        } catch (err) {
          if (!uploadCancelled) {
            pendingResume = { files: null, idx, sessionId };
          }
          throw err;
        }
        if (res.conflict) {
          conflictRetries += 1;
          if (conflictRetries > 5) throw new Error("Repeated upload offset conflict (409)");
          if (res.offset !== null) {
            offset = res.offset;
          } else {
            const stResp = await fetch(sqUrl(`files/uploads/${encodeURIComponent(sessionId)}`), {
              headers: authHeaders(),
              cache: "no-store",
              credentials: "same-origin",
            });
            if (!stResp.ok) throw new Error(`Resume status HTTP ${stResp.status}`);
            const st = await stResp.json();
            offset = Number(st.offset) || 0;
          }
          continue;
        }
        conflictRetries = 0;
        offset = res.offset;
        updateUploadStats(offset, file.size, startedAtMs, baseOffset);
      }

      if (uploadCancelled) throw new Error("Upload cancelled");
      uploadLabel.textContent = `Verifying (${idx + 1}/${total}): ${file.name}`;
      const commitResp = await fetch(sqUrl(`files/uploads/${encodeURIComponent(sessionId)}/commit`), {
        method: "POST",
        headers: authHeaders(),
        credentials: "same-origin",
      });
      if (!commitResp.ok) {
        const errBody = await commitResp.json().catch(() => ({}));
        throw new Error(errBody.error || `Commit HTTP ${commitResp.status}`);
      }
      activeUploadSessionId = null;
      pendingResume = null;
    }

    async function uploadFiles(fileList, resumeCtx) {
      if (!canUpload || !fileList || !fileList.length) return;
      const files = Array.from(fileList);
      const startIdx = resumeCtx ? resumeCtx.idx : 0;
      uploadCancelled = false;
      uploadRetryBtn.hidden = true;
      uploadBar.hidden = false;
      setBanner("", false);
      try {
        for (let i = startIdx; i < files.length; i++) {
          const sess = resumeCtx && i === startIdx ? resumeCtx : null;
          await uploadSingleFileChunked(files[i], i, files.length, sess);
        }
        liveStatus.textContent = `Uploaded ${files.length} file${files.length === 1 ? "" : "s"}.`;
        uploadBar.hidden = true;
        await loadDir(currentPath);
      } catch (err) {
        if (uploadCancelled) return;
        if (pendingResume) {
          pendingResume.files = files;
          uploadRetryBtn.hidden = false;
          setBanner(`Upload paused: ${err.message}. Click Retry / Resume to continue from last committed chunk.`, true);
        } else {
          uploadBar.hidden = true;
          setBanner(`Upload failed: ${err.message}`, true);
        }
      }
    }

    uploadCancelBtn.addEventListener("click", () => {
      cancelActiveUploadSession();
    });

    uploadRetryBtn.addEventListener("click", () => {
      if (pendingResume && pendingResume.files) {
        const ctx = pendingResume;
        pendingResume = null;
        uploadFiles(ctx.files, ctx);
      }
    });

    // Event wiring
    authBar.addEventListener("submit", (e) => {
      e.preventDefault();
      setStoredToken(tokenInput.value);
      loadDir(currentPath);
    });

    refreshBtn.addEventListener("click", () => loadDir(currentPath));

    uploadBtn.addEventListener("click", () => {
      fileInput.value = "";
      fileInput.click();
    });

    fileInput.addEventListener("change", () => {
      if (fileInput.files && fileInput.files.length) {
        uploadFiles(fileInput.files);
      }
    });

    mkdirBtn.addEventListener("click", () => {
      mkdirBar.hidden = !mkdirBar.hidden;
      if (!mkdirBar.hidden) {
        mkdirInput.value = "";
        mkdirInput.focus();
      }
    });

    mkdirCancel.addEventListener("click", () => {
      mkdirBar.hidden = true;
    });

    mkdirBar.addEventListener("submit", async (e) => {
      e.preventDefault();
      const name = mkdirInput.value.trim();
      if (!name || name.includes("/") || name.includes("\\") || name === "." || name === "..") {
        setBanner("Invalid folder name.", true);
        return;
      }
      try {
        const resp = await fetch(sqUrl("files/mkdir"), {
          method: "POST",
          headers: { "Content-Type": "application/json", ...authHeaders() },
          credentials: "same-origin",
          body: JSON.stringify({ path: joinRel(currentPath, name) }),
        });
        if (!resp.ok) {
          const errBody = await resp.json().catch(() => ({}));
          throw new Error(errBody.error || `HTTP ${resp.status}`);
        }
        mkdirBar.hidden = true;
        liveStatus.textContent = `Created folder ${name}`;
        await loadDir(currentPath);
      } catch (err) {
        setBanner(`Create folder failed: ${err.message}`, true);
      }
    });

    // Full-panel drag-and-drop
    if (canUpload) {
      wrap.addEventListener("dragenter", (e) => {
        if (!e.dataTransfer || !Array.from(e.dataTransfer.types).includes("Files")) return;
        e.preventDefault();
        dragDepth += 1;
        dropOverlay.hidden = false;
      });
      wrap.addEventListener("dragover", (e) => {
        if (!e.dataTransfer || !Array.from(e.dataTransfer.types).includes("Files")) return;
        e.preventDefault();
        e.dataTransfer.dropEffect = "copy";
      });
      wrap.addEventListener("dragleave", (e) => {
        e.preventDefault();
        dragDepth = Math.max(0, dragDepth - 1);
        if (dragDepth === 0) dropOverlay.hidden = true;
      });
      wrap.addEventListener("drop", (e) => {
        e.preventDefault();
        dragDepth = 0;
        dropOverlay.hidden = true;
        if (e.dataTransfer && e.dataTransfer.files && e.dataTransfer.files.length) {
          uploadFiles(e.dataTransfer.files);
        }
      });
    }

    renderBreadcrumbs();
    return {
      refresh() {
        return loadDir(currentPath);
      },
      setExpanded(expanded) {
        if (expandCtrl) expandCtrl.setExpanded(expanded);
      },
    };
  }

  /* ------------------------------------------------------------------ */
  /* Time Machine / Checkpoints Component (Drawer + ./sq/checkpoints)    */
  /* ------------------------------------------------------------------ */
  function createCheckpointsPanel(container, opts) {
    const onToggleExpand = typeof opts.onToggleExpand === "function" ? opts.onToggleExpand : null;
    const meta = opts.meta || {};
    const cpEnabled = Boolean(meta.checkpoints_enabled);
    const isBasicAuth = meta.auth_mode === "basic";
    const cpTokenRequired = !isBasicAuth && meta.checkpoints_auth_required !== false;

    let vmGeneration = 0;
    let pollTimer = 0;
    let activeJobId = null;

    const BLOCKER_DESCRIPTIONS = {
      writable_raw_disk: "Attached writable disk uses raw format (convert or wrap in qcow2 overlay for live snapshots).",
      writable_raw_pflash: "UEFI NVRAM pflash uses raw format (convert OVMF_VARS to qcow2 for live snapshots).",
      ivshmem_attached: "ivshmem device is attached and blocks live VM state save.",
      virtiofs_attached: "virtiofs (vhost-user-fs) is attached and blocks live VM state save.",
      vfio_attached: "VFIO PCI passthrough device blocks live VM state save.",
      qmp_unavailable: "QMP monitor socket is not connected.",
    };

    const wrap = el("div", { className: "sq-cp-wrap" });

    // Toolbar
    const toolbar = el("div", { className: "sq-toolbar" });
    const leftGroup = el("div", { className: "sq-toolbar-group" });
    const summaryBadge = el("span", { className: "sq-badge" }, "Loading…");
    leftGroup.append(summaryBadge);

    const rightGroup = el("div", { className: "sq-toolbar-group" });
    const saveToggleBtn = el("button", { type: "button", className: "sq-btn sq-btn-primary" }, "+ Save");
    const refreshBtn = el("button", { type: "button", className: "sq-btn" }, "Refresh");
    rightGroup.append(saveToggleBtn, refreshBtn);

    const expandCtrl = onToggleExpand ? createExpandToggleButton(onToggleExpand) : null;
    if (expandCtrl) {
      rightGroup.append(expandCtrl.btn);
    }
    toolbar.append(leftGroup, rightGroup);

    // Banner + Auth bar + Save form + Job bar + Blockers
    const banner = el("div", { className: "sq-banner", hidden: true, role: "status" });
    const bannerText = el("span");
    banner.append(bannerText);

    const authBar = el("form", { className: "sq-auth-bar", hidden: true });
    const tokenInput = el("input", {
      type: "password",
      className: "sq-input",
      placeholder: "Enter AUTOMATION_TOKEN for Time Machine (sessionStorage only)",
      autocomplete: "off",
      "aria-label": "Automation Bearer token for checkpoints",
    });
    const authBtn = el("button", { type: "submit", className: "sq-btn sq-btn-primary" }, "Unlock");
    authBar.append(tokenInput, authBtn);

    const saveForm = el("form", { className: "sq-cp-form", hidden: true });
    const labelInput = el("input", {
      type: "text",
      className: "sq-input",
      placeholder: "Checkpoint label (e.g. Before upgrade)",
      maxlength: "120",
      "aria-label": "Checkpoint label",
    });
    const pinLabel = el("label", { className: "sq-cp-check" });
    const pinCheck = el("input", { type: "checkbox" });
    pinLabel.append(pinCheck, document.createTextNode("Pin (skip auto-prune)"));
    const saveSubmitBtn = el("button", { type: "submit", className: "sq-btn sq-btn-primary" }, "Save Snapshot");
    const saveCancelBtn = el("button", { type: "button", className: "sq-btn sq-btn-ghost" }, "Cancel");
    saveForm.append(labelInput, pinLabel, saveSubmitBtn, saveCancelBtn);

    const jobBar = el("div", { className: "sq-upload-bar", hidden: true });
    const jobLabel = el("span", {}, "Working…");
    const jobProgress = el("progress", { className: "sq-progress", "aria-label": "Checkpoint job progress" });
    jobBar.append(jobLabel, jobProgress);

    const blockersBox = el("div", { className: "sq-cp-blockers", hidden: true });
    const listWrap = el("div", { className: "sq-cp-list-wrap sq-scroller" });
    const liveStatus = el("div", { className: "sq-sr-only", role: "status", "aria-live": "polite" });

    wrap.append(toolbar, banner, authBar, saveForm, jobBar, blockersBox, listWrap, liveStatus);
    container.replaceChildren(wrap);

    function setBanner(msg, isError) {
      if (!msg) {
        banner.hidden = true;
        return;
      }
      banner.hidden = false;
      banner.className = isError ? "sq-banner sq-banner-err" : "sq-banner";
      bannerText.textContent = msg;
    }

    function authHeaders() {
      if (isBasicAuth) {
        return { Accept: "application/json", "X-Selkies-CSRF": "1" };
      }
      const token = getStoredToken();
      return token
        ? { Accept: "application/json", Authorization: `Bearer ${token}`, "X-Selkies-CSRF": "1" }
        : { Accept: "application/json", "X-Selkies-CSRF": "1" };
    }

    function stopPolling() {
      if (pollTimer) {
        clearTimeout(pollTimer);
        pollTimer = 0;
      }
      activeJobId = null;
      jobBar.hidden = true;
    }

    async function pollJob(jobId) {
      activeJobId = jobId;
      jobBar.hidden = false;
      try {
        const resp = await fetch(sqUrl(`checkpoints/jobs/${encodeURIComponent(jobId)}`), {
          headers: authHeaders(),
          cache: "no-store",
          credentials: "same-origin",
        });
        if (!resp.ok) throw new Error(`Job HTTP ${resp.status}`);
        const job = await resp.json();
        jobLabel.textContent = `Checkpoint ${job.kind || "job"}: ${job.status || "running"}…`;
        if (job.status === "succeeded" || job.status === "completed") {
          stopPolling();
          const clockNote =
            job.kind === "restore" && job.clock_sync === "unverified"
              ? " Guest clock may be skewed — verify time sync."
              : "";
          const msg = `Checkpoint ${job.kind || "job"} succeeded.${clockNote}`;
          setBanner(msg, false);
          liveStatus.textContent = msg;
          await refreshAll();
        } else if (job.status === "failed" || job.status === "outcome_unknown") {
          stopPolling();
          setBanner(`Checkpoint ${job.kind || "job"} ${job.status}: ${job.error || "unknown error"}`, true);
          await refreshAll();
        } else {
          pollTimer = setTimeout(() => pollJob(jobId), 300);
        }
      } catch (err) {
        stopPolling();
        setBanner(`Job polling error: ${err.message}`, true);
      }
    }

    function renderBlockers(caps) {
      const full = (caps && caps.full) || {};
      const blockers = Array.isArray(full.blockers) ? full.blockers : [];
      saveToggleBtn.disabled = !full.available || Boolean(activeJobId);
      if (full.available || !blockers.length) {
        blockersBox.hidden = true;
        blockersBox.replaceChildren();
        return;
      }
      blockersBox.hidden = false;
      const frag = document.createDocumentFragment();
      frag.appendChild(el("strong", {}, "Live full-state checkpoints unavailable:"));
      const ul = el("ul");
      for (const code of blockers) {
        const desc = BLOCKER_DESCRIPTIONS[code] || String(code);
        ul.appendChild(el("li", {}, `${code} — ${desc}`));
      }
      blockersBox.replaceChildren(frag, ul);
    }

    function renderTimeline(listData) {
      const cps = Array.isArray(listData.checkpoints) ? listData.checkpoints : [];
      vmGeneration = Number(listData.vm_generation || 0);
      const freeStr = listData.free_bytes !== undefined && listData.free_bytes !== null
        ? `${formatBytes(listData.free_bytes)} free`
        : "space unknown";
      summaryBadge.textContent = `${cps.length} checkpoints · ${freeStr} · gen #${vmGeneration}`;

      if (!cps.length) {
        listWrap.replaceChildren(
          el("div", { className: "sq-empty-state" }, "No checkpoints yet. Click + Save to capture a live VM snapshot.")
        );
        return;
      }

      const ul = el("ol", { className: "sq-cp-timeline" });
      for (const cp of cps) {
        const cid = cp.id || cp.checkpoint_id || "";
        const pinned = Boolean(cp.pinned);
        const li = el("li", { className: pinned ? "sq-cp-card sq-cp-card-pinned" : "sq-cp-card" });

        const top = el("div", { className: "sq-cp-card-top" });
        const title = el("div", { className: "sq-cp-card-title" });
        title.appendChild(el("span", {}, cp.label || cid));
        if (pinned) {
          title.appendChild(el("span", { className: "sq-badge sq-badge-pin" }, "Pinned"));
        }

        const actions = el("div", { className: "sq-row-actions" });
        const pinBtn = el("button", { type: "button", className: "sq-btn" }, pinned ? "Unpin" : "Pin");
        const restoreBtn = el("button", { type: "button", className: "sq-btn sq-btn-primary" }, "Restore");
        const delBtn = el("button", { type: "button", className: "sq-btn sq-btn-danger" }, "Delete");
        actions.append(pinBtn, restoreBtn, delBtn);
        top.append(title, actions);

        const metaRow = el("div", { className: "sq-cp-card-meta" });
        metaRow.append(
          el("span", {}, `ID: ${cid}`),
          el("span", {}, `Created: ${formatDate(cp.created_at_ms || cp.created_ms || cp.created_at)}`)
        );
        if (cp.vm_generation !== undefined) {
          metaRow.appendChild(el("span", {}, `Gen #${cp.vm_generation}`));
        }
        if (cp.status && cp.status !== "ready") {
          metaRow.appendChild(el("span", {}, `Status: ${cp.status}`));
        }

        // Inline two-step Restore confirmation (zero window.confirm!)
        const restoreConfirm = el("div", { className: "sq-cp-confirm", hidden: true });
        restoreConfirm.appendChild(
          el(
            "span",
            {},
            "Warning: Unsaved guest RAM and disk state will be lost. External network/API side effects remain."
          )
        );
        const restoreConfirmBtns = el("div", { className: "sq-row-actions" });
        const restoreYes = el("button", { type: "button", className: "sq-btn sq-btn-danger" }, "Confirm Restore");
        const restoreNo = el("button", { type: "button", className: "sq-btn sq-btn-ghost" }, "Cancel");
        restoreConfirmBtns.append(restoreYes, restoreNo);
        restoreConfirm.appendChild(restoreConfirmBtns);

        // Inline two-step Delete confirmation
        const delConfirm = el("div", { className: "sq-cp-confirm", hidden: true });
        delConfirm.appendChild(el("span", {}, `Permanently delete checkpoint "${cp.label || cid}"?`));
        const delConfirmBtns = el("div", { className: "sq-row-actions" });
        const delYes = el("button", { type: "button", className: "sq-btn sq-btn-danger" }, "Confirm Delete");
        const delNo = el("button", { type: "button", className: "sq-btn sq-btn-ghost" }, "Cancel");
        delConfirmBtns.append(delYes, delNo);
        delConfirm.appendChild(delConfirmBtns);

        pinBtn.addEventListener("click", async () => {
          try {
            const resp = await fetch(sqUrl(`checkpoints/${encodeURIComponent(cid)}`), {
              method: "PATCH",
              headers: { "Content-Type": "application/json", ...authHeaders() },
              credentials: "same-origin",
              body: JSON.stringify({ pinned: !pinned }),
            });
            if (!resp.ok) {
              const errBody = await resp.json().catch(() => ({}));
              throw new Error(errBody.error || `HTTP ${resp.status}`);
            }
            await refreshAll();
          } catch (err) {
            setBanner(`Update failed: ${err.message}`, true);
          }
        });

        restoreBtn.addEventListener("click", () => {
          delConfirm.hidden = true;
          restoreConfirm.hidden = false;
          restoreYes.focus();
        });
        restoreNo.addEventListener("click", () => {
          restoreConfirm.hidden = true;
          restoreBtn.focus();
        });
        restoreYes.addEventListener("click", async () => {
          restoreConfirm.hidden = true;
          try {
            const resp = await fetch(sqUrl(`checkpoints/${encodeURIComponent(cid)}/restore`), {
              method: "POST",
              headers: { "Content-Type": "application/json", ...authHeaders() },
              credentials: "same-origin",
              body: JSON.stringify({
                confirm_checkpoint_id: cid,
                expected_vm_generation: vmGeneration,
                allow_irreversible: true,
              }),
            });
            if (resp.status === 409) {
              setBanner("VM generation changed (409). Refreshed timeline — confirm restore again.", true);
              await refreshAll();
              return;
            }
            if (resp.status === 423) {
              setBanner("VM is busy with another checkpoint operation (423).", true);
              return;
            }
            if (!resp.ok) {
              const errBody = await resp.json().catch(() => ({}));
              throw new Error(errBody.error || `HTTP ${resp.status}`);
            }
            const job = await resp.json();
            if (job.job_id) pollJob(job.job_id);
            else await refreshAll();
          } catch (err) {
            setBanner(`Restore failed: ${err.message}`, true);
          }
        });

        delBtn.addEventListener("click", () => {
          restoreConfirm.hidden = true;
          delConfirm.hidden = false;
          delYes.focus();
        });
        delNo.addEventListener("click", () => {
          delConfirm.hidden = true;
          delBtn.focus();
        });
        delYes.addEventListener("click", async () => {
          delConfirm.hidden = true;
          try {
            const resp = await fetch(sqUrl(`checkpoints/${encodeURIComponent(cid)}`), {
              method: "DELETE",
              headers: { "Content-Type": "application/json", ...authHeaders() },
              credentials: "same-origin",
              body: JSON.stringify({
                confirm_checkpoint_id: cid,
                allow_irreversible: true,
              }),
            });
            if (!resp.ok) {
              const errBody = await resp.json().catch(() => ({}));
              throw new Error(errBody.error || `HTTP ${resp.status}`);
            }
            const job = await resp.json();
            if (job.job_id) pollJob(job.job_id);
            else await refreshAll();
          } catch (err) {
            setBanner(`Delete failed: ${err.message}`, true);
          }
        });

        li.append(top, metaRow, restoreConfirm, delConfirm);
        ul.appendChild(li);
      }
      listWrap.replaceChildren(ul);
    }

    async function refreshAll() {
      if (!cpEnabled) {
        setBanner("Checkpoints are disabled (set CHECKPOINTS_ENABLED=true).", false);
        saveToggleBtn.disabled = true;
        return;
      }
      if (cpTokenRequired && !getStoredToken()) {
        authBar.hidden = false;
        setBanner("Enter AUTOMATION_TOKEN to access Time Machine checkpoints.", false);
        return;
      }
      try {
        const [capsResp, listResp] = await Promise.all([
          fetch(sqUrl("checkpoints/capabilities"), {
            headers: authHeaders(),
            cache: "no-store",
            credentials: "same-origin",
          }),
          fetch(sqUrl("checkpoints"), {
            headers: authHeaders(),
            cache: "no-store",
            credentials: "same-origin",
          }),
        ]);
        if (capsResp.status === 401 || listResp.status === 401) {
          if (cpTokenRequired) {
            setStoredToken("");
            authBar.hidden = false;
            setBanner("Authentication rejected (401). Please re-enter AUTOMATION_TOKEN.", true);
          } else {
            setBanner("Authentication rejected (401).", true);
          }
          return;
        }
        if (!capsResp.ok) throw new Error(`Capabilities HTTP ${capsResp.status}`);
        if (!listResp.ok) throw new Error(`List HTTP ${listResp.status}`);
        authBar.hidden = true;
        const caps = await capsResp.json();
        const listData = await listResp.json();
        renderBlockers(caps);
        renderTimeline(listData);
        if (caps.active_job && caps.active_job.job_id && !activeJobId) {
          pollJob(caps.active_job.job_id);
        }
      } catch (err) {
        setBanner(`Failed to load checkpoints: ${err.message}`, true);
      }
    }

    authBar.addEventListener("submit", (e) => {
      e.preventDefault();
      setStoredToken(tokenInput.value);
      refreshAll();
    });

    refreshBtn.addEventListener("click", () => refreshAll());

    saveToggleBtn.addEventListener("click", () => {
      saveForm.hidden = !saveForm.hidden;
      if (!saveForm.hidden) {
        labelInput.value = "";
        pinCheck.checked = false;
        labelInput.focus();
      }
    });

    saveCancelBtn.addEventListener("click", () => {
      saveForm.hidden = true;
    });

    saveForm.addEventListener("submit", async (e) => {
      e.preventDefault();
      saveForm.hidden = true;
      setBanner("", false);
      try {
        const payload = { pinned: Boolean(pinCheck.checked) };
        const lbl = labelInput.value.trim();
        if (lbl) payload.label = lbl;
        const resp = await fetch(sqUrl("checkpoints"), {
          method: "POST",
          headers: { "Content-Type": "application/json", ...authHeaders() },
          credentials: "same-origin",
          body: JSON.stringify(payload),
        });
        if (resp.status === 423) {
          setBanner("VM is busy with another checkpoint operation (423).", true);
          return;
        }
        if (resp.status === 507) {
          setBanner("Insufficient host disk space for checkpoint (507).", true);
          return;
        }
        if (!resp.ok) {
          const errBody = await resp.json().catch(() => ({}));
          throw new Error(errBody.error || `HTTP ${resp.status}`);
        }
        const job = await resp.json();
        if (job.job_id) pollJob(job.job_id);
        else await refreshAll();
      } catch (err) {
        setBanner(`Save failed: ${err.message}`, true);
      }
    });

    return {
      refresh: refreshAll,
      setExpanded(expanded) {
        if (expandCtrl) expandCtrl.setExpanded(expanded);
      },
    };
  }

  /* ------------------------------------------------------------------ */
  /* Unified Bottom-Right Pill + Resizable Drawer (injected on GET /)    */
  /* ------------------------------------------------------------------ */
  async function mountDrawer() {
    if (document.getElementById("sq-ui-root")) return;
    let meta;
    try {
      meta = await fetchMeta();
    } catch (_e) {
      return;
    }
    if (!meta || !meta.ui_tools) return;
    if (!meta.serial_enabled && !meta.files_enabled && !meta.checkpoints_enabled) return;

    const root = el("div", { id: "sq-ui-root", className: "sq-root" });

    // Compact bottom-right toggle pill
    const pill = el("div", { className: "sq-pill", role: "toolbar", "aria-label": "Selkies tools" });
    const pillShellBtn = el("button", {
      type: "button",
      className: "sq-pill-btn",
      hidden: !meta.serial_enabled,
      title: "Open Serial Shell (Ctrl+Shift+`)",
    });
    pillShellBtn.append(
      el("span", { className: meta.serial_attached ? "sq-dot sq-dot-ok" : "sq-dot" }),
      document.createTextNode(">_ Shell")
    );
    const pillFilesBtn = el(
      "button",
      {
        type: "button",
        className: "sq-pill-btn",
        hidden: !meta.files_enabled,
        title: "Open Shared Files",
      },
      "Files"
    );
    const pillCpBtn = el(
      "button",
      {
        type: "button",
        className: "sq-pill-btn",
        hidden: !meta.checkpoints_enabled,
        title: "Open Time Machine Checkpoints",
      },
      "Time Machine"
    );
    pill.append(pillShellBtn, pillFilesBtn, pillCpBtn);

    // Resizable drawer
    const drawer = el("section", {
      className: "sq-drawer",
      hidden: true,
      "aria-label": "Selkies shell, files, and time machine drawer",
    });

    // Restore persisted height (20..75 vh)
    try {
      const savedVh = parseFloat(localStorage.getItem(STORAGE_HEIGHT_KEY) || "");
      if (savedVh >= 20 && savedVh <= 75) {
        drawer.style.setProperty("--sq-drawer-h", `${savedVh}vh`);
      }
    } catch (_e) {
      // ignore
    }

    const resizeHandle = el("div", {
      className: "sq-resize-handle",
      role: "separator",
      "aria-orientation": "horizontal",
      "aria-label": "Resize drawer",
    });

    const header = el("div", { className: "sq-drawer-header" });
    const tablist = el("div", { className: "sq-tablist", role: "tablist", "aria-label": "Tools" });
    const tabShell = el(
      "button",
      {
        type: "button",
        id: "sq-tab-shell",
        className: "sq-tab",
        role: "tab",
        "aria-selected": "false",
        hidden: !meta.serial_enabled,
      },
      ">_ Shell"
    );
    const tabFiles = el(
      "button",
      {
        type: "button",
        id: "sq-tab-files",
        className: "sq-tab",
        role: "tab",
        "aria-selected": "false",
        hidden: !meta.files_enabled,
      },
      "Files"
    );
    const tabCp = el(
      "button",
      {
        type: "button",
        id: "sq-tab-checkpoints",
        className: "sq-tab",
        role: "tab",
        "aria-selected": "false",
        hidden: !meta.checkpoints_enabled,
      },
      "Time Machine"
    );
    tablist.append(tabShell, tabFiles, tabCp);

    const headerActions = el("div", { className: "sq-header-actions" });
    const cadBtn = el(
      "button",
      {
        type: "button",
        className: "sq-btn",
        title: "Send Ctrl+Alt+Del to guest VM",
        hidden: !meta.cad_available,
      },
      "Ctrl+Alt+Del"
    );
    cadBtn.addEventListener("click", async () => {
      cadBtn.disabled = true;
      const orig = "Ctrl+Alt+Del";
      try {
        const headers = { "X-Selkies-CSRF": "1" };
        if (meta.auth_mode !== "basic") {
          const tok = getStoredToken();
          if (tok) headers.Authorization = "Bearer " + tok;
        }
        const r = await fetch(sqUrl("vm/cad"), {
          method: "POST",
          headers,
          credentials: "same-origin",
        });
        if (r.status === 401) {
          cadBtn.textContent = "Unlock token first";
        } else if (r.ok) {
          cadBtn.textContent = "Sent!";
        } else {
          cadBtn.textContent = "Unavailable";
        }
      } catch {
        cadBtn.textContent = "Failed";
      } finally {
        setTimeout(() => {
          cadBtn.textContent = orig;
          cadBtn.disabled = false;
        }, 1200);
      }
    });
    const powerBtn = el(
      "button",
      {
        type: "button",
        className: "sq-btn",
        title: "Send ACPI graceful shutdown signal to guest VM",
        hidden: !meta.power_controls_available,
      },
      "Power"
    );
    const resetBtn = el(
      "button",
      {
        type: "button",
        className: "sq-btn sq-btn-danger",
        title: "Hard-reset (immediate reboot) guest VM",
        hidden: !meta.power_controls_available,
      },
      "Reset"
    );

    const dialogTitle = el("h1", { id: "sq-power-dialog-title", className: "sq-confirm-title" });
    const dialogDesc = el("p", { id: "sq-power-dialog-desc", className: "sq-confirm-desc" });
    const dialogCancelBtn = el(
      "button",
      { type: "submit", value: "cancel", className: "sq-btn", autofocus: true },
      "Cancel"
    );
    const dialogConfirmBtn = el(
      "button",
      { type: "submit", value: "confirm", className: "sq-btn sq-btn-danger" },
      "Confirm"
    );
    const dialogForm = el("form", { method: "dialog", className: "sq-confirm-actions" }, [
      dialogCancelBtn,
      dialogConfirmBtn,
    ]);
    const powerDialog = el(
      "dialog",
      {
        className: "sq-confirm-dialog",
        "aria-labelledby": "sq-power-dialog-title",
        "aria-describedby": "sq-power-dialog-desc",
      },
      [dialogTitle, dialogDesc, dialogForm]
    );
    document.body.appendChild(powerDialog);

    let pendingPower = null;
    const openPowerConfirm = (action) => {
      if (action === "powerdown") {
        dialogTitle.textContent = "Shut down guest VM?";
        dialogDesc.textContent =
          "Sends an ACPI power-button signal so the guest OS can save state and shut down gracefully.";
        dialogConfirmBtn.textContent = "Send ACPI Shutdown";
      } else {
        dialogTitle.textContent = "Hard-reset guest VM?";
        dialogDesc.textContent =
          "Immediately power-cycles the virtual machine without waiting for the guest OS. Unsaved guest work may be lost.";
        dialogConfirmBtn.textContent = "Hard Reset VM";
      }
      pendingPower = action;
      powerDialog.showModal();
    };

    powerBtn.addEventListener("click", () => openPowerConfirm("powerdown"));
    resetBtn.addEventListener("click", () => openPowerConfirm("reset"));

    powerDialog.addEventListener("close", async () => {
      const choice = powerDialog.returnValue;
      powerDialog.returnValue = "";
      const action = pendingPower;
      pendingPower = null;
      if (choice !== "confirm" || !action) return;

      const activeBtn = action === "powerdown" ? powerBtn : resetBtn;
      const origLabel = action === "powerdown" ? "Power" : "Reset";
      powerBtn.disabled = true;
      resetBtn.disabled = true;
      activeBtn.textContent = "Sending...";
      try {
        const headers = { "X-Selkies-CSRF": "1" };
        if (meta.auth_mode !== "basic") {
          const tok = getStoredToken();
          if (tok) headers.Authorization = "Bearer " + tok;
        }
        const r = await fetch(sqUrl("vm/" + action), {
          method: "POST",
          headers,
          credentials: "same-origin",
        });
        if (r.status === 401) {
          activeBtn.textContent = "Unlock token first";
        } else if (r.status === 403) {
          activeBtn.textContent = "Forbidden";
        } else if (r.ok) {
          activeBtn.textContent = "Sent!";
        } else {
          activeBtn.textContent = "Unavailable";
        }
      } catch {
        activeBtn.textContent = "Failed";
      } finally {
        setTimeout(() => {
          activeBtn.textContent = origLabel;
          powerBtn.disabled = false;
          resetBtn.disabled = false;
        }, 1500);
      }
    });

    const pasteTypeBtn = el(
      "button",
      {
        type: "button",
        className: "sq-btn",
        title: "Type ASCII text directly into guest via virtual keyboard",
        hidden: !meta.paste_type_available,
      },
      "Paste Text"
    );

    const pasteTitle = el(
      "h1",
      { id: "sq-paste-dialog-title", className: "sq-confirm-title" },
      "Type text into guest"
    );
    const pasteDesc = el(
      "p",
      { id: "sq-paste-dialog-desc", className: "sq-confirm-desc" },
      "Types printable ASCII (plus newline and tab) directly via the virtual keyboard — works on login screens, UEFI, and zero-agent guests."
    );
    const pasteTextarea = el("textarea", {
      id: "sq-paste-input",
      className: "sq-textarea",
      maxlength: "1024",
      rows: "5",
      placeholder: "Enter or paste ASCII text (up to 1024 chars)…",
      "aria-label": "Text to type into guest",
      autofocus: true,
    });
    const pasteCounter = el("span", { className: "sq-paste-count" }, "0 / 1024");
    const pasteMeta = el("div", { className: "sq-paste-meta" }, [pasteCounter]);
    const pasteErr = el("div", {
      className: "sq-banner sq-banner-err sq-paste-err",
      role: "alert",
      hidden: true,
    });
    const pasteCancelBtn = el("button", { type: "button", className: "sq-btn" }, "Cancel");
    const pasteSubmitBtn = el(
      "button",
      { type: "submit", className: "sq-btn sq-btn-primary", disabled: true },
      "Type into Guest"
    );
    const pasteActions = el("div", { className: "sq-confirm-actions" }, [
      pasteCancelBtn,
      pasteSubmitBtn,
    ]);
    const pasteForm = el("form", { className: "sq-paste-form" }, [
      pasteTextarea,
      pasteMeta,
      pasteErr,
      pasteActions,
    ]);
    const pasteDialog = el(
      "dialog",
      {
        className: "sq-confirm-dialog sq-paste-dialog",
        "aria-labelledby": "sq-paste-dialog-title",
        "aria-describedby": "sq-paste-dialog-desc",
      },
      [pasteTitle, pasteDesc, pasteForm]
    );
    document.body.appendChild(pasteDialog);

    let pasteSubmitting = false;
    function syncPasteUi() {
      const len = pasteTextarea.value.length;
      pasteCounter.textContent = `${len} / 1024`;
      pasteSubmitBtn.disabled = pasteSubmitting || len === 0 || len > 1024;
    }

    pasteTextarea.addEventListener("input", () => {
      pasteErr.hidden = true;
      syncPasteUi();
    });
    pasteCancelBtn.addEventListener("click", () => {
      pasteDialog.close("cancel");
    });
    pasteDialog.addEventListener("close", () => {
      pasteDialog.returnValue = "";
      pasteErr.hidden = true;
      pasteSubmitting = false;
      syncPasteUi();
    });
    pasteTypeBtn.addEventListener("click", () => {
      pasteErr.hidden = true;
      pasteSubmitting = false;
      syncPasteUi();
      pasteDialog.showModal();
    });
    pasteForm.addEventListener("submit", async (e) => {
      e.preventDefault();
      if (pasteSubmitting) return;
      const text = pasteTextarea.value;
      if (!text || text.length > 1024) return;
      pasteSubmitting = true;
      pasteErr.hidden = true;
      pasteSubmitBtn.textContent = "Typing…";
      syncPasteUi();
      try {
        const headers = {
          "Content-Type": "application/json",
          "X-Selkies-CSRF": "1",
        };
        if (meta.auth_mode !== "basic") {
          const tok = getStoredToken();
          if (tok) headers.Authorization = "Bearer " + tok;
        }
        const r = await fetch(sqUrl("vm/paste-type"), {
          method: "POST",
          headers,
          credentials: "same-origin",
          body: JSON.stringify({ text }),
        });
        if (r.ok) {
          pasteTextarea.value = "";
          pasteDialog.close("ok");
        } else {
          let detail = `Request failed (${r.status})`;
          try {
            const j = await r.json();
            if (j && j.error) detail = j.error;
          } catch {
            // ignore non-JSON
          }
          pasteErr.textContent = detail;
          pasteErr.hidden = false;
        }
      } catch {
        pasteErr.textContent = "Network error while sending text";
        pasteErr.hidden = false;
      } finally {
        pasteSubmitting = false;
        pasteSubmitBtn.textContent = "Type into Guest";
        syncPasteUi();
      }
    });

    const closeBtn = el("button", { type: "button", className: "sq-btn sq-btn-ghost", title: "Collapse drawer (Ctrl+Shift+`)" }, "✕");
    headerActions.append(pasteTypeBtn, cadBtn, powerBtn, resetBtn, closeBtn);
    header.append(tablist, headerActions);

    const body = el("div", { className: "sq-drawer-body" });
    const panelShell = el("div", {
      className: "sq-tabpanel",
      role: "tabpanel",
      "aria-labelledby": "sq-tab-shell",
      hidden: true,
    });
    const panelFiles = el("div", {
      className: "sq-tabpanel",
      role: "tabpanel",
      "aria-labelledby": "sq-tab-files",
      hidden: true,
    });
    const panelCp = el("div", {
      className: "sq-tabpanel",
      role: "tabpanel",
      "aria-labelledby": "sq-tab-checkpoints",
      hidden: true,
    });
    body.append(panelShell, panelFiles, panelCp);
    drawer.append(resizeHandle, header, body);
    root.append(pill, drawer);
    document.body.appendChild(root);

    let activeTab = meta.serial_enabled ? "shell" : meta.files_enabled ? "files" : "checkpoints";
    let isOpen = false;
    let isExpanded = false;
    let serialCtrl = null;
    let filesCtrl = null;
    let cpCtrl = null;

    function setExpanded(expanded) {
      isExpanded = Boolean(expanded);
      drawer.classList.toggle("sq-drawer-expanded", isExpanded);
      resizeHandle.hidden = isExpanded;
      if (serialCtrl) serialCtrl.setExpanded(isExpanded);
      if (filesCtrl) filesCtrl.setExpanded(isExpanded);
      if (cpCtrl) cpCtrl.setExpanded(isExpanded);
      if (activeTab === "shell" && serialCtrl) {
        serialCtrl.focus();
      }
    }

    function toggleExpanded() {
      setExpanded(!isExpanded);
    }

    serialCtrl = meta.serial_enabled
      ? createSerialPanel(panelShell, { owner: "web-drawer", onToggleExpand: toggleExpanded, meta, autoConnect: false })
      : null;
    filesCtrl = meta.files_enabled
      ? createFilesPanel(panelFiles, { onToggleExpand: toggleExpanded, meta })
      : null;
    cpCtrl = meta.checkpoints_enabled
      ? createCheckpointsPanel(panelCp, { onToggleExpand: toggleExpanded, meta })
      : null;

    function selectTab(name) {
      if (name === "shell" && !meta.serial_enabled) name = meta.files_enabled ? "files" : "checkpoints";
      if (name === "files" && !meta.files_enabled) name = meta.serial_enabled ? "shell" : "checkpoints";
      if (name === "checkpoints" && !meta.checkpoints_enabled) name = meta.serial_enabled ? "shell" : "files";
      activeTab = name;
      tabShell.setAttribute("aria-selected", String(name === "shell"));
      tabFiles.setAttribute("aria-selected", String(name === "files"));
      tabCp.setAttribute("aria-selected", String(name === "checkpoints"));
      panelShell.hidden = name !== "shell";
      panelFiles.hidden = name !== "files";
      panelCp.hidden = name !== "checkpoints";
      if (name === "shell" && serialCtrl) {
        serialCtrl.connectIfReady();
        serialCtrl.focus();
      } else if (name === "files" && filesCtrl) {
        filesCtrl.refresh();
      } else if (name === "checkpoints" && cpCtrl) {
        cpCtrl.refresh();
      }
    }

    function setOpen(open, tabName) {
      isOpen = open;
      drawer.hidden = !open;
      pill.hidden = open;
      if (open) {
        selectTab(tabName || activeTab);
      }
    }

    pillShellBtn.addEventListener("click", () => setOpen(true, "shell"));
    pillFilesBtn.addEventListener("click", () => setOpen(true, "files"));
    pillCpBtn.addEventListener("click", () => setOpen(true, "checkpoints"));
    tabShell.addEventListener("click", () => selectTab("shell"));
    tabFiles.addEventListener("click", () => selectTab("files"));
    tabCp.addEventListener("click", () => selectTab("checkpoints"));
    closeBtn.addEventListener("click", () => setOpen(false));

    // Keyboard tablist arrows
    tablist.addEventListener("keydown", (e) => {
      if (e.key === "ArrowLeft" || e.key === "ArrowRight") {
        const visible = [tabShell, tabFiles, tabCp].filter((t) => !t.hidden);
        if (visible.length < 2) return;
        e.preventDefault();
        const curIdx = Math.max(0, visible.indexOf(document.activeElement));
        const delta = e.key === "ArrowRight" ? 1 : -1;
        const next = visible[(curIdx + delta + visible.length) % visible.length];
        next.focus();
        next.click();
      }
    });

    // Prevent VM canvas from seeing keystrokes while typing inside the open drawer
    for (const evName of ["keydown", "keyup", "keypress"]) {
      drawer.addEventListener(evName, (e) => {
        if (e.ctrlKey && e.shiftKey && e.code === "Backquote") return;
        e.stopPropagation();
      });
    }

    // Global shortcut Ctrl+Shift+` (does not interfere with normal VM keys)
    window.addEventListener("keydown", (e) => {
      if (e.ctrlKey && e.shiftKey && e.code === "Backquote") {
        e.preventDefault();
        setOpen(!isOpen);
      }
    });

    // Pointer drag resize (20%–75% viewport height, persisted in localStorage)
    resizeHandle.addEventListener("pointerdown", (e) => {
      if (isExpanded) return;
      e.preventDefault();
      resizeHandle.setPointerCapture(e.pointerId);
      const onMove = (ev) => {
        const vh = Math.min(75, Math.max(20, ((window.innerHeight - ev.clientY) / window.innerHeight) * 100));
        drawer.style.setProperty("--sq-drawer-h", `${vh.toFixed(1)}vh`);
      };
      const onUp = (ev) => {
        resizeHandle.releasePointerCapture(ev.pointerId);
        resizeHandle.removeEventListener("pointermove", onMove);
        resizeHandle.removeEventListener("pointerup", onUp);
        const vh = Math.min(75, Math.max(20, ((window.innerHeight - ev.clientY) / window.innerHeight) * 100));
        try {
          localStorage.setItem(STORAGE_HEIGHT_KEY, vh.toFixed(1));
        } catch (_e) {
          // ignore
        }
      };
      resizeHandle.addEventListener("pointermove", onMove);
      resizeHandle.addEventListener("pointerup", onUp);
    });
  }

  /* ------------------------------------------------------------------ */
  /* Standalone Page Mounts (./sq/serial, ./sq/files, ./sq/checkpoints)  */
  /* ------------------------------------------------------------------ */
  async function mountStandalone(kind) {
    const bodyEl = document.getElementById("sq-standalone-body");
    if (!bodyEl) return;
    let meta = {};
    try {
      meta = await fetchMeta();
    } catch (err) {
      bodyEl.replaceChildren(el("div", { className: "sq-empty-state" }, `Failed to load tool metadata: ${err.message}`));
      return;
    }
    if (kind === "serial") {
      createSerialPanel(bodyEl, { owner: "web-tab", meta, autoConnect: true });
    } else if (kind === "files") {
      const ctrl = createFilesPanel(bodyEl, { meta });
      ctrl.refresh();
    } else if (kind === "checkpoints") {
      const ctrl = createCheckpointsPanel(bodyEl, { meta });
      ctrl.refresh();
    }
  }

  window.SelkiesQemuUI = { mountDrawer, mountStandalone };

  function boot() {
    const standaloneKind = document.documentElement.dataset.sqStandalone;
    if (standaloneKind === "serial" || standaloneKind === "files" || standaloneKind === "checkpoints") {
      mountStandalone(standaloneKind);
    } else {
      mountDrawer();
    }
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", boot, { once: true });
  } else {
    boot();
  }
})();
