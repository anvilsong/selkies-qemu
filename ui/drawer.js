/* Selkies-QEMU Opt-In Unified Shell Drawer + Inline Files UI (/sq/drawer.js)
 * Zero external dependencies. Strict DOM construction (textContent only, zero innerHTML).
 */
(function () {
  "use strict";

  const SESSION_TOKEN_KEY = "sq.serial.token";
  const STORAGE_HEIGHT_KEY = "sq.drawer.heightVh";
  const MAX_TERM_LINES = 2000;
  const COLLATOR = new Intl.Collator(undefined, { numeric: true, sensitivity: "base" });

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

  function wsUrl(path) {
    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    return `${proto}//${location.host}${path}`;
  }

  async function fetchMeta() {
    const resp = await fetch("/sq/meta", { cache: "no-store" });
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
      const key = this._styleKey();
      while (line.length < this.curCol) {
        line.push({ ch: " ", key: "|||0" });
      }
      if (this.curCol < line.length) {
        line[this.curCol] = { ch, key };
      } else {
        line.push({ ch, key });
      }
      this.curCol += 1;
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
        this.curCol = Math.max(0, this.curCol - Math.max(1, p0));
      } else if (cmd === "C") {
        this.curCol += Math.max(1, p0);
      } else if (cmd === "G") {
        this.curCol = Math.max(0, (p0 || 1) - 1);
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

  /* ------------------------------------------------------------------ */
  /* Serial Console Component (Drawer tab + Standalone /sq/serial)       */
  /* ------------------------------------------------------------------ */
  function createSerialPanel(container, opts) {
    const owner = opts.owner || "web-drawer";
    const showPopout = Boolean(opts.showPopout);
    const meta = opts.meta || {};

    let ws = null;
    let connected = false;
    let leaseId = null;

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
      "aria-label": "Bootstrap target OS",
    });
    for (const [val, label] of [
      ["windows", "Windows (COM1)"],
      ["macos", "macOS (cu.serial1)"],
      ["linux", "Linux (ttyS0)"],
    ]) {
      osSelect.appendChild(el("option", { value: val }, label));
    }
    const bootBtn = el("button", { type: "button", className: "sq-btn", disabled: true }, "Bootstrap");
    const breakBtn = el("button", { type: "button", className: "sq-btn", disabled: true }, "Send Break");
    const clearBtn = el("button", { type: "button", className: "sq-btn" }, "Clear");
    const toggleBtn = el("button", { type: "button", className: "sq-btn" }, "Connect");

    rightGroup.append(osSelect, bootBtn, breakBtn, clearBtn, toggleBtn);
    if (showPopout) {
      const popoutBtn = el(
        "button",
        { type: "button", className: "sq-btn", title: "Release lease and open in a new tab" },
        "↗ Open in New Tab"
      );
      popoutBtn.addEventListener("click", () => {
        releaseAndClose();
        setTimeout(() => {
          window.open("/sq/serial", "_blank");
        }, 120);
      });
      rightGroup.append(popoutBtn);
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
        setBanner("Serial console is disabled (set AUTOMATION_ENABLE_SERIAL=true and AUTOMATION_TOKEN).", false, false);
        authBar.hidden = true;
        return;
      }
      const token = (explicitToken !== undefined ? explicitToken : getStoredToken()).trim();
      if (!token) {
        authBar.hidden = false;
        setStatus("warn", "Locked");
        return;
      }
      setStoredToken(token);
      authBar.hidden = true;
      setBanner("", false, false);
      releaseAndClose();
      setStatus("warn", "Connecting…");

      const sock = new WebSocket(wsUrl("/sq/serial/ws"));
      ws = sock;

      sock.addEventListener("open", () => {
        sock.send(JSON.stringify({ type: "auth", token, owner }));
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
            setStoredToken("");
            tokenInput.value = "";
            authBar.hidden = false;
            setStatus("err", "Auth failed");
            setBanner(`Authentication rejected (401): ${errText}`, true, false);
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
      const os = osSelect.value;
      const shell = os === "windows" ? "powershell" : os === "macos" ? "zsh" : "bash";
      sendJson({ type: "bootstrap", os, shell });
      setBanner(`Bootstrapping ${os} (${shell})…`, false, false);
      screen.focus();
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
    } else if (getStoredToken()) {
      authBar.hidden = true;
      if (opts.autoConnect) connect();
    }

    return {
      connectIfReady() {
        if (!connected && !ws && meta.serial_enabled !== false && getStoredToken()) {
          connect();
        }
      },
      disconnect: releaseAndClose,
      focus() {
        if (authBar.hidden) screen.focus();
        else tokenInput.focus();
      },
    };
  }

  /* ------------------------------------------------------------------ */
  /* Inline Files View Component (Drawer tab + Standalone /sq/files)     */
  /* ------------------------------------------------------------------ */
  function createFilesPanel(container, opts) {
    const showPopout = Boolean(opts.showPopout);
    const meta = opts.meta || {};
    const filesMode = meta.files_mode || "none";
    const filesEnabled = Boolean(meta.files_enabled) && filesMode !== "none";
    const authRequired = Boolean(meta.files_auth_required);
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

    if (showPopout) {
      const popoutBtn = el("button", { type: "button", className: "sq-btn" }, "↗ Open in New Tab");
      popoutBtn.addEventListener("click", () => {
        window.open("/sq/files", "_blank");
      });
      rightGroup.append(popoutBtn);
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
    const uploadPct = el("span", {}, "0%");
    uploadBar.append(uploadLabel, progressEl, uploadPct);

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
      const token = getStoredToken();
      return token ? { Authorization: `Bearer ${token}` } : {};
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
      const url = `/sq/files/download?path=${encodeURIComponent(relPath)}`;
      if (!authRequired) {
        const a = el("a", { href: url, download: fileName });
        document.body.appendChild(a);
        a.click();
        a.remove();
        return;
      }
      try {
        const resp = await fetch(url, { headers: authHeaders(), cache: "no-store" });
        if (resp.status === 401) {
          authBar.hidden = false;
          setBanner("Authentication required to download files.", true);
          return;
        }
        if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
        const blob = await resp.blob();
        const blobUrl = URL.createObjectURL(blob);
        const a = el("a", { href: blobUrl, download: fileName });
        document.body.appendChild(a);
        a.click();
        a.remove();
        setTimeout(() => URL.revokeObjectURL(blobUrl), 1000);
      } catch (err) {
        setBanner(`Download failed: ${err.message}`, true);
      }
    }

    async function deleteItem(relPath) {
      try {
        const resp = await fetch(`/sq/files/item?path=${encodeURIComponent(relPath)}`, {
          method: "DELETE",
          headers: authHeaders(),
        });
        if (resp.status === 401) {
          authBar.hidden = false;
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
      if (authRequired && !getStoredToken()) {
        authBar.hidden = false;
        setBanner("Enter AUTOMATION_TOKEN to access shared files.", false);
        return;
      }
      setBanner("", false);
      try {
        const resp = await fetch(`/sq/files/list?path=${encodeURIComponent(relPath)}`, {
          headers: authHeaders(),
          cache: "no-store",
        });
        if (resp.status === 401) {
          setStoredToken("");
          authBar.hidden = false;
          setBanner("Authentication rejected (401). Please re-enter AUTOMATION_TOKEN.", true);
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

    function uploadSingleFile(file, idx, total) {
      return new Promise((resolve, reject) => {
        const xhr = new XMLHttpRequest();
        const url = `/sq/files/upload?path=${encodeURIComponent(currentPath)}`;
        xhr.open("POST", url, true);
        const token = getStoredToken();
        if (token) xhr.setRequestHeader("Authorization", `Bearer ${token}`);
        const headerName = /^[\x20-\x7e]+$/.test(file.name) ? file.name : encodeURIComponent(file.name);
        xhr.setRequestHeader("X-Filename", headerName);
        xhr.setRequestHeader("Content-Type", "application/octet-stream");

        xhr.upload.addEventListener("progress", (ev) => {
          if (ev.lengthComputable && ev.total > 0) {
            const pct = Math.round((ev.loaded / ev.total) * 100);
            progressEl.value = pct;
            uploadPct.textContent = `${pct}%`;
          } else {
            progressEl.removeAttribute("value");
            uploadPct.textContent = "…";
          }
        });

        xhr.addEventListener("load", () => {
          if (xhr.status >= 200 && xhr.status < 300) {
            resolve();
          } else if (xhr.status === 401) {
            authBar.hidden = false;
            reject(new Error("401 Unauthorized"));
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

        xhr.addEventListener("error", () => reject(new Error("network error")));
        uploadLabel.textContent = `Uploading (${idx + 1}/${total}): ${file.name}`;
        progressEl.value = 0;
        uploadPct.textContent = "0%";
        xhr.send(file);
      });
    }

    async function uploadFiles(fileList) {
      if (!canUpload || !fileList || !fileList.length) return;
      const files = Array.from(fileList);
      uploadBar.hidden = false;
      setBanner("", false);
      try {
        for (let i = 0; i < files.length; i++) {
          await uploadSingleFile(files[i], i, files.length);
        }
        liveStatus.textContent = `Uploaded ${files.length} file${files.length === 1 ? "" : "s"}.`;
        await loadDir(currentPath);
      } catch (err) {
        setBanner(`Upload failed: ${err.message}`, true);
      } finally {
        uploadBar.hidden = true;
      }
    }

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
        const resp = await fetch("/sq/files/mkdir", {
          method: "POST",
          headers: { "Content-Type": "application/json", ...authHeaders() },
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
    if (!meta.serial_enabled && !meta.files_enabled) return;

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
    pill.append(pillShellBtn, pillFilesBtn);

    // Resizable drawer
    const drawer = el("section", {
      className: "sq-drawer",
      hidden: true,
      "aria-label": "Selkies shell and files drawer",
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
    tablist.append(tabShell, tabFiles);

    const headerActions = el("div", { className: "sq-header-actions" });
    const closeBtn = el("button", { type: "button", className: "sq-btn sq-btn-ghost", title: "Collapse drawer (Ctrl+Shift+`)" }, "✕");
    headerActions.append(closeBtn);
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
    body.append(panelShell, panelFiles);
    drawer.append(resizeHandle, header, body);
    root.append(pill, drawer);
    document.body.appendChild(root);

    const serialCtrl = meta.serial_enabled
      ? createSerialPanel(panelShell, { owner: "web-drawer", showPopout: true, meta, autoConnect: false })
      : null;
    const filesCtrl = meta.files_enabled
      ? createFilesPanel(panelFiles, { showPopout: true, meta })
      : null;

    let activeTab = meta.serial_enabled ? "shell" : "files";
    let isOpen = false;

    function selectTab(name) {
      if (name === "shell" && !meta.serial_enabled) name = "files";
      if (name === "files" && !meta.files_enabled) name = "shell";
      activeTab = name;
      tabShell.setAttribute("aria-selected", String(name === "shell"));
      tabFiles.setAttribute("aria-selected", String(name === "files"));
      panelShell.hidden = name !== "shell";
      panelFiles.hidden = name !== "files";
      if (name === "shell" && serialCtrl) {
        serialCtrl.connectIfReady();
        serialCtrl.focus();
      } else if (name === "files" && filesCtrl) {
        filesCtrl.refresh();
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
    tabShell.addEventListener("click", () => selectTab("shell"));
    tabFiles.addEventListener("click", () => selectTab("files"));
    closeBtn.addEventListener("click", () => setOpen(false));

    // Keyboard tablist arrows
    tablist.addEventListener("keydown", (e) => {
      if (e.key === "ArrowLeft" || e.key === "ArrowRight") {
        const visible = [tabShell, tabFiles].filter((t) => !t.hidden);
        if (visible.length < 2) return;
        e.preventDefault();
        const next = document.activeElement === visible[0] ? visible[1] : visible[0];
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
  /* Standalone Page Mounts (/sq/serial and /sq/files)                   */
  /* ------------------------------------------------------------------ */
  async function mountStandalone(kind) {
    const bodyEl = document.getElementById("sq-standalone-body");
    if (!bodyEl) return;
    let meta = {};
    try {
      meta = await fetchMeta();
    } catch (err) {
      bodyEl.replaceChildren(el("div", { className: "sq-empty-state" }, `Failed to load /sq/meta: ${err.message}`));
      return;
    }
    if (kind === "serial") {
      createSerialPanel(bodyEl, { owner: "web-tab", showPopout: false, meta, autoConnect: true });
    } else if (kind === "files") {
      const ctrl = createFilesPanel(bodyEl, { showPopout: false, meta });
      ctrl.refresh();
    }
  }

  window.SelkiesQemuUI = { mountDrawer, mountStandalone };

  function boot() {
    const standaloneKind = document.documentElement.dataset.sqStandalone;
    if (standaloneKind === "serial" || standaloneKind === "files") {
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
