#!/usr/bin/env python3
"""Optional Selkies 2.0.0 web-client clipboard reliability patch.

Fixes two host->guest clipboard edge cases in the bundled Selkies 2.0.0
web UI:

1. One-gesture host->guest paste (Cmd/Ctrl+V across all browsers):
   - Wires the native paste/copy listeners on all browsers (upstream gates
     them to non-Chromium), so a cold paste event supplies clipboard text
     without waiting for a permission prompt.
   - Arms the Ctrl/Cmd+V chord interceptor on every keydown (upstream only
     arms while a send is already in flight). The initial keydown is NOT
     preventDefault'd (so the browser still fires `paste`), only
     stopImmediatePropagation'd so the raw keystroke does not reach the guest
     before the clipboard payload lands.
   - Tracks paste-event sends in a closure-local in-flight slot (`q`) sampled
     by the replay wait loop, so the replayed Ctrl/Cmd+V chord arrives
     strictly after the clipboard write.

2. Automatic host-copy detection on Chromium browsers (no paste gesture needed):
   - Adds `sqPrime()` inside the clipboard-reader module, exposed as `prime`.
     On user gestures (`pointerup`/`keydown`, avoiding `pointerdown` focus
     races and skipping pointer-lock / fullscreen), it queries the
     `clipboard-read` permission:
       * `granted` -> reads and sends (deduped so stale host text never
         clobbers a newer guest clipboard).
       * `prompt`  -> prompts once per session (`sqAsked`).
       * `denied`  -> no-op.
   - Wires `sqPrime` to `pointerup` + `keydown` alongside the existing
     Chromium-gated `focus` listeners (Safari and Firefox stay on the
     one-gesture Cmd/Ctrl+V path from part 1 to avoid repeated native paste
     banners).

Cache-busting:
   Re-hashes modified `assets/selkies-core-*.js` and `assets/index-*.js` with
   a `.sq<md5[:8]>` suffix and updates references across `index.html` and JS
   chunks so browsers never serve stale cached bundles after patching.

Anchored and idempotent: every rewrite fails loudly if its anchor is missing
(so a future Selkies upgrade cannot silently produce a half-patched bundle).

Usage:
    patch_selkies_clipboard.py <selkies_web_dir> [--check]
"""
import hashlib
import re
import sys
from pathlib import Path

# --- 1A: ungate paste/copy wiring across all browsers -------------------------
A_ADD = (
    "e||(window.addEventListener(`keydown`,ee,!0),window.addEventListener(`paste`,te,!0))",
    "(window.addEventListener(`keydown`,ee,!0),window.addEventListener(`paste`,te,!0))",
)
A_DEL = (
    "e||(window.removeEventListener(`keydown`,ee,!0),window.removeEventListener(`paste`,te,!0))",
    "(window.removeEventListener(`keydown`,ee,!0),window.removeEventListener(`paste`,te,!0))",
)

# --- 1E: closure-local in-flight slot next to existing queue state ------------
E_Q = (
    "let u=[],d=!1;function f(){d=!1;",
    "let u=[],d=!1,q=null;function f(){d=!1;",
)

# --- 1B: arm the chord interceptor on every Ctrl/Cmd+V ------------------------
H_OLD = (
    "function h(e){if(e.__selkiesClipReplay)return;let t=d&&e.type===`keyup`&&m.includes(e.code);"
    "if(e.code!==`KeyV`&&!t)return;let n=(e.ctrlKey||e.metaKey)&&!e.altKey,r=c?c():null;"
    "if((t||e.code===`KeyV`&&(n&&(s()||r)||d))&&(e.preventDefault(),e.stopImmediatePropagation(),u.push(e),!d))"
    "{d=!0;let e=performance.now(),t=()=>{let n=[],r=s();r&&n.push(r);let i=c?c():null;"
    "if(i&&n.push(i),n.length===0){f();return}let a=1e4-(performance.now()-e);if(a<=0){p();return}"
    "Promise.race([Promise.all(n).then(()=>`settled`,()=>`failed`),new Promise(e=>setTimeout(()=>e(`timeout`),a))])"
    ".then(e=>{e===`settled`?t():p()})};t()}}"
)
H_NEW = (
    "function h(e){if(e.__selkiesClipReplay)return;let t=d&&e.type===`keyup`&&m.includes(e.code);"
    "if(e.code!==`KeyV`&&!t)return;let n=(e.ctrlKey||e.metaKey)&&!e.altKey,r=c?c():null,"
    "o=e.type===`keydown`&&e.code===`KeyV`&&n&&!l();"
    "if((t||o||e.code===`KeyV`&&(n&&(s()||r)&&!l()||d))&&((t||e.type===`keyup`)&&e.preventDefault(),"
    "e.stopImmediatePropagation(),u.push(e),!d)){d=!0;let v=performance.now(),w=o,x=()=>"
    "{let n=[],r=s();r&&n.push(r);let i=c?c():null;if(i&&n.push(i),q&&n.push(q),n.length===0){f();return}"
    "let a=1e4-(performance.now()-v);if(a<=0){w?f():p();return}"
    "Promise.race([Promise.all(n).then(()=>`settled`,()=>`failed`),new Promise(e=>setTimeout(()=>e(`timeout`),a))])"
    ".then(e=>{e===`settled`?x():w?f():p()})};setTimeout(x,o?60:0)}}"
)

# --- 1C/D: track paste handler sends in q -------------------------------------
C_TEXT = (
    "let a=t.getData(`text/plain`);a&&n(a)}",
    "let a=t.getData(`text/plain`);if(a){let p2=Promise.resolve(n(a)).catch(()=>{});q=p2,p2.finally(()=>{q===p2&&(q=null)})}}",
)
D_IMG = (
    "e.arrayBuffer().then(e=>n(e,r.type)).catch(e=>console.warn(`Paste image read failed: ${e&&e.name}`))",
    "(()=>{let p2=Promise.resolve(e.arrayBuffer().then(e=>n(e,r.type))).catch(e=>console.warn(`Paste image read failed: ${e&&e.name}`));q=p2,p2.finally(()=>{q===p2&&(q=null)})})()",
)

# --- 2F: sqPrime inside the clipboard-reader module ---------------------------
F_TE = (
    "async function te(){if(!u&&(u=!0,e&&!t()&&document.hasFocus()&&navigator.permissions&&navigator.permissions.query))"
    "try{(await navigator.permissions.query({name:`clipboard-read`})).state===`granted`&&h()}catch{}}",
    "async function te(){if(!u&&(u=!0,e&&!t()&&document.hasFocus()&&navigator.permissions&&navigator.permissions.query))"
    "try{(await navigator.permissions.query({name:`clipboard-read`})).state===`granted`&&h()}catch{}}"
    "let sqAsked=!1;async function sqPrime(){if(!e||!window.isSecureContext||!navigator.clipboard||t()||!n()||!r()"
    "||!document.hasFocus()||document.pointerLockElement||document.fullscreenElement)return;let sqState;"
    "try{sqState=(await navigator.permissions.query({name:`clipboard-read`})).state}catch{return}"
    "if(sqState===`granted`){h();return}if(sqState!==`prompt`||sqAsked)return;sqAsked=!0;try{await h()}catch{}}",
)
F_RET = (
    "return{readAndSend:h,sendExplicit:ee,maybeInitial:te,getSendInFlight:()=>c}}",
    "return{readAndSend:h,sendExplicit:ee,maybeInitial:te,getSendInFlight:()=>c,prime:sqPrime}}",
)

# --- 2G: wire sqPrime to Chromium gesture listeners ---------------------------
G_YR = (
    "async function yr(){O.sendDataChannelMessage(`kr`),xt&&gr()}",
    "async function yr(){O.sendDataChannelMessage(`kr`),xt&&gr()}function sqWire(){hr.prime()}",
)
G_WIRE1 = (
    "B||(window.addEventListener(`focus`,yr),window.addEventListener(`blur`,br),vr.wire())",
    "B||(window.addEventListener(`focus`,yr),window.addEventListener(`blur`,br),"
    "window.addEventListener(`pointerup`,sqWire),window.addEventListener(`keydown`,sqWire),vr.wire())",
)
G_UNWIRE1 = (
    "window.removeEventListener(`focus`,yr),window.removeEventListener(`blur`,br)",
    "window.removeEventListener(`focus`,yr),window.removeEventListener(`blur`,br),"
    "window.removeEventListener(`pointerup`,sqWire),window.removeEventListener(`keydown`,sqWire)",
)
G_WIRE2_LET = (
    "let ee=()=>On.readAndSend(),y=()=>On.maybeInitial();",
    "let ee=()=>On.readAndSend(),y=()=>On.maybeInitial(),sqWire2=()=>On.prime();",
)
G_WIRE2_FOCUS = (
    "gn&&window.addEventListener(`focus`,()=>{ee()})",
    "gn&&(window.addEventListener(`focus`,()=>{ee()}),"
    "window.addEventListener(`pointerup`,sqWire2),window.addEventListener(`keydown`,sqWire2))",
)

PATCHES = [
    ("A-wire-paste", *A_ADD),
    ("A-unwire-paste", *A_DEL),
    ("E-inflight-slot", *E_Q),
    ("B-chord-interceptor", H_OLD, H_NEW),
    ("C-tracked-text-send", *C_TEXT),
    ("D-tracked-image-send", *D_IMG),
    ("F-prime-fn", *F_TE),
    ("F-prime-export", *F_RET),
    ("G-prime-wrapper", *G_YR),
    ("G-wire-main", *G_WIRE1),
    ("G-unwire-main", *G_UNWIRE1),
    ("G-wire-secondary-let", *G_WIRE2_LET),
    ("G-wire-secondary-focus", *G_WIRE2_FOCUS),
]

MARKERS = (
    "o=e.type===`keydown`&&e.code===`KeyV`&&n&&!l()",
    "let u=[],d=!1,q=null;",
    "prime:sqPrime",
)


def patch_file(path: Path, check: bool) -> str:
    src = path.read_text(encoding="utf-8")
    if "__selkiesClipReplay" not in src:
        return "skip(no-chord-code)"
    if all(m in src for m in MARKERS):
        return "already-patched"

    patched = False
    for name, old, new in PATCHES:
        has_old, has_new = old in src, new in src
        if has_old and has_new:
            apply_it = new in old  # deletion vs insertion patch
        elif has_old:
            apply_it = True
        elif has_new:
            apply_it = False
        else:
            raise SystemExit(
                f"FATAL {path.name}: anchor not found: {name} "
                "— selkies bundle changed; re-derive the patch."
            )
        if not apply_it:
            continue
        if check:
            continue
        if src.count(old) != 1:
            raise SystemExit(f"FATAL {path.name}: anchor {name} is not unique")
        src = src.replace(old, new)
        patched = True

    if check:
        return "would-patch"
    if patched:
        path.write_text(src, encoding="utf-8")
    return "patched"


def _bust(root: Path, assets: Path, pattern: str, check: bool) -> str:
    """Rename <stem>.js to <stem>.sq<md5[:8]>.js and rewrite references."""
    hits = sorted(assets.glob(pattern))
    if not hits:
        return ""
    if len(hits) != 1:
        raise SystemExit(
            f"FATAL: expected one {pattern} in {assets}, got {[f.name for f in hits]}"
        )
    old = hits[0]
    digest = hashlib.md5(old.read_bytes()).hexdigest()[:8]
    stem = old.name[: old.name.rindex(".")]
    if ".sq" in stem:
        base, cur = stem.rsplit(".sq", 1)
        if cur == digest:
            return ""
    else:
        base = stem
    new_name = f"{base}.sq{digest}{old.suffix}"
    if check:
        return new_name
    old.rename(assets / new_name)
    for ref in root.rglob("*"):
        if ref.suffix not in (".js", ".html", ".json") or not ref.is_file():
            continue
        text = ref.read_text(encoding="utf-8")
        if old.name in text:
            ref.write_text(text.replace(old.name, new_name), encoding="utf-8")
    return new_name


def bust_cache(root: Path, check: bool) -> list[str]:
    """Rename selkies-core first, then index chunk, then validate index.html."""
    assets = root / "assets"
    out = []
    core = _bust(root, assets, "selkies-core-*.js", check)
    if core:
        out.append(f"renamed: assets/{core}")
    index = _bust(root, assets, "index-*.js", check)
    if index:
        out.append(f"renamed: assets/{index}")
    if not out:
        out.append("already-renamed")
    if not check:
        html = (root / "index.html").read_text(encoding="utf-8")
        if not re.search(r'assets/index-[^"]+\.js', html):
            raise SystemExit("FATAL: index.html references no index chunk")
    return out


def main() -> None:
    args = [a for a in sys.argv[1:] if a != "--check"]
    check = len(args) != len(sys.argv) - 1
    if len(args) != 1:
        raise SystemExit(f"Usage: {sys.argv[0]} <selkies_web_dir> [--check]")

    root = Path(args[0])
    hits = []
    for js in sorted(root.rglob("*.js")):
        result = patch_file(js, check)
        if result != "skip(no-chord-code)":
            hits.append(f"{result}: {js}")
    if not hits:
        raise SystemExit(f"FATAL: no selkies-core bundle found under {root}")
    hits += bust_cache(root, check)
    print("\n".join(hits))


if __name__ == "__main__":
    main()
