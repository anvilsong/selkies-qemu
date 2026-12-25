# Zero-Dependency `:9090` MCP Server & Decision-Model Reference Client

A **Python 3.10+ stdlib-only** (zero external packages) companion kit for `selkies-qemu`'s Decision-Model-Native `:9090` Automation API — keeping the core Rust sidecar binary lean while providing:

1. **`client.py`** — Thread-safe persistent **HTTP/1.1 keep-alive** (`TCP_NODELAY`) and **Unix Domain Socket** (`AUTOMATION_SOCKET`) client covering every `v1.6.x` endpoint (`info`, `screenshot`, `ui-tree`, `ui-tree/crop`, `wait-change`, `wait-stable`, `templates`/`find-template`, `clipboard`, `upload`, `mouse/*`, `keyboard/*`, `batch`, `plan`, `plan/resume`, and opt-in `serial/*`).
2. **`selkies_mcp.py`** — Standards-compliant **MCP (Model Context Protocol, JSON-RPC 2.0 over stdio)** server exposing 17 desktop and opt-in serial console tools with inline base64 image blocks and zero stdout log pollution:
   - Desktop: `desktop_info`, `desktop_ui_tree`, `desktop_crop`, `desktop_plan`, `desktop_resume`, `desktop_screenshot`, `desktop_clipboard_get`, `desktop_clipboard_set`, `desktop_upload`, `desktop_wait_stable`, `desktop_find_template`.
   - Opt-in Serial Console (`AUTOMATION_ENABLE_SERIAL=true` + `AUTOMATION_TOKEN`): `serial_status`, `serial_lease`, `serial_read`, `serial_write`, `serial_exec`, `serial_bootstrap` (auto-acquiring and releasing a short lease when `lease_id` is omitted).
3. **`decision_loop.py`** — Reference **System-1 Calibrated Decision-Model + `:9090` Micro-Plan Loop** featuring:
   - Pluggable `DecisionModel` protocol + zero-dep OpenAI-compatible HTTP adapter (`HttpDecisionModel`, `DECISION_MODEL_URL`).
   - **AA-Symmetry** neutral label randomization (`A`, `B`, ... decoupled from opaque element IDs).
   - Tiered confidence gates (`readonly >= 0.95`, `nav >= 0.99`, `form >= 0.995`, `irreversible` explicit gate).
   - **Text-first decisions** with multimodal JPEG crop escalation ONLY when text confidence falls below threshold.
   - Atomic `resume_token` handoff, bounded `state_changed` re-observation, and fail-closed `outcome_unknown` handling (never blind-retrying irreversible steps).

---

## MCP Client Configuration (Claude Code / Codex / Kimi)

### Loopback TCP (`AUTOMATION_LISTEN=127.0.0.1:9090`)

```json
{
  "mcpServers": {
    "selkies-desktop": {
      "command": "python3",
      "args": ["/path/to/selkies-qemu/tools/automation-mcp/selkies_mcp.py"],
      "env": {
        "AUTOMATION_URL": "http://127.0.0.1:9090",
        "AUTOMATION_TOKEN": "${AUTOMATION_TOKEN}"
      }
    }
  }
}
```

### Unix Domain Socket (`AUTOMATION_SOCKET=/run/vmshare/automation.sock`, `0600` auth)

```json
{
  "mcpServers": {
    "selkies-desktop": {
      "command": "python3",
      "args": [
        "/path/to/selkies-qemu/tools/automation-mcp/selkies_mcp.py",
        "--socket",
        "/run/vmshare/automation.sock"
      ]
    }
  }
}
```

> Pass credentials via environment variables (`AUTOMATION_TOKEN` or `--token-env`), never as command-line arguments.

---

## Decision-Model Loop Quick Start

```python
from client import AutomationClient
from decision_loop import HttpDecisionModel, RiskTier, run_plan_with_decisions

with AutomationClient.from_env() as client:
    model = HttpDecisionModel.from_env()  # reads DECISION_MODEL_URL / DECISION_MODEL_NAME
    outcome = run_plan_with_decisions(
        client,
        model,
        goal="Click Continue and wait for the next screen",
        steps=[
            {"op": "click_text", "text": "Continue", "ambiguity_policy": "needs_decision"},
            {"op": "wait_stable", "quiet_ms": 100, "timeout_ms": 5000},
        ],
        risk_tier=RiskTier.NAV,
    )
    print(outcome.status, outcome.decisions_made, outcome.crop_escalations)
```

---

## Running Tests

```bash
python3 -m unittest discover -s tools/automation-mcp -v
```
