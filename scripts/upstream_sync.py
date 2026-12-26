#!/usr/bin/env python3
"""Track upstream selkies-project/selkies releases and crates/selkies-qemu commits.

Zero external dependencies (Python 3.11+ stdlib only). Works identically locally
via `./scripts/upstream-sync.sh` and in CI via `.github/workflows/upstream-watch.yml`.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
import tomllib
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_CONFIG = REPO_ROOT / "UPSTREAM_SYNC.toml"
API_BASE = "https://api.github.com"
HEX_SHA_RE = re.compile(r"^[0-9a-f]{7,40}$")
REPO_RE = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")
LINK_NEXT_RE = re.compile(r'<([^>]+)>;\s*rel="next"')


def validate_repo(repo: str) -> str:
    if not isinstance(repo, str) or not REPO_RE.match(repo):
        raise ValueError(f"invalid upstream_repo format: {repo!r}")
    owner, name = repo.split("/", 1)
    if owner in (".", "..") or name in (".", ".."):
        raise ValueError(f"invalid upstream_repo format: {repo!r}")
    return repo


def parse_semver(tag: str) -> tuple[tuple[int, ...], int, tuple[tuple[int, int | str], ...]]:
    cleaned = tag.strip().lstrip("vV")
    cleaned = cleaned.split("+", 1)[0]
    if "-" in cleaned:
        core, pre = cleaned.split("-", 1)
        is_final = 0
        pre_parts: list[tuple[int, int | str]] = []
        for tok in pre.split("."):
            if tok.isdigit():
                pre_parts.append((0, int(tok)))
            else:
                pre_parts.append((1, tok))
        pre_tuple: tuple[tuple[int, int | str], ...] = tuple(pre_parts)
    else:
        core = cleaned
        is_final = 1
        pre_tuple = ()
    parts = []
    for tok in core.split("."):
        if tok.isdigit():
            parts.append(int(tok))
        else:
            m = re.match(r"^(\d+)", tok)
            parts.append(int(m.group(1)) if m else 0)
    return (tuple(parts), is_final, pre_tuple)


def is_newer_release(latest: str, current: str) -> bool:
    if not latest or latest.strip().lstrip("vV") == current.strip().lstrip("vV"):
        return False
    return parse_semver(latest) > parse_semver(current)


def resolve_github_token() -> str | None:
    for env_key in ("GITHUB_TOKEN", "GH_TOKEN"):
        val = os.environ.get(env_key, "").strip()
        if val:
            return val
    try:
        out = subprocess.check_output(
            ["gh", "auth", "token"],
            stderr=subprocess.DEVNULL,
            text=True,
            timeout=5,
        ).strip()
        return out or None
    except Exception:
        return None


class GitHubClient:
    def __init__(self, token: str | None = None, timeout: int = 15) -> None:
        self._token = token
        self._timeout = timeout

    def _request_with_headers(
        self, path: str, accept: str = "application/vnd.github+json"
    ) -> tuple[bytes, dict[str, str]]:
        url = path if path.startswith("https://") else f"{API_BASE}{path}"
        headers = {
            "Accept": accept,
            "User-Agent": "selkies-qemu-upstream-sync/1.0",
            "X-GitHub-Api-Version": "2022-11-28",
        }
        if self._token:
            headers["Authorization"] = f"Bearer {self._token}"
        req = urllib.request.Request(url, headers=headers)
        try:
            with urllib.request.urlopen(req, timeout=self._timeout) as resp:
                resp_headers = {k.lower(): v for k, v in resp.headers.items()}
                return resp.read(), resp_headers
        except urllib.error.HTTPError as exc:
            body = exc.read().decode("utf-8", "replace")[:300]
            raise RuntimeError(f"GitHub API HTTP {exc.code} on {path}: {body}") from exc

    def _request(self, path: str, accept: str = "application/vnd.github+json") -> bytes:
        body, _ = self._request_with_headers(path, accept=accept)
        return body

    def get_json(self, path: str) -> Any:
        return json.loads(self._request(path).decode("utf-8"))

    def get_json_paginated(self, path: str, *, max_pages: int = 10) -> tuple[list[Any], bool]:
        items: list[Any] = []
        next_url: str | None = path
        pages = 0
        while next_url and pages < max_pages:
            raw, headers = self._request_with_headers(next_url)
            page_data = json.loads(raw.decode("utf-8"))
            if isinstance(page_data, list):
                items.extend(page_data)
            else:
                items.append(page_data)
            pages += 1
            link = headers.get("link", "")
            m = LINK_NEXT_RE.search(link)
            candidate = m.group(1) if m else None
            if candidate and candidate.startswith(f"{API_BASE}/"):
                next_url = candidate
            else:
                next_url = None
        return items, next_url is not None

    def get_diff(self, repo: str, sha: str) -> str:
        validate_repo(repo)
        raw = self._request(
            f"/repos/{repo}/commits/{urllib.parse.quote(sha, safe='')}",
            accept="application/vnd.github.v3.diff",
        )
        return raw.decode("utf-8", "replace")


def load_config(path: Path) -> dict[str, Any]:
    with path.open("rb") as f:
        cfg = tomllib.load(f)
    validate_repo(cfg["upstream_repo"])
    return cfg


def _toml_str(value: str) -> str:
    escaped = (
        value.replace("\\", "\\\\")
        .replace('"', '\\"')
        .replace("\n", "\\n")
        .replace("\r", "\\r")
        .replace("\t", "\\t")
    )
    return f'"{escaped}"'


def dump_config(cfg: dict[str, Any]) -> str:
    lines: list[str] = [
        "# Upstream tracking watermark for selkies-project/selkies.",
        "# Managed by `./scripts/upstream-sync.sh` and monitored daily by",
        "# `.github/workflows/upstream-watch.yml`.",
        "",
        f"upstream_repo = {_toml_str(cfg['upstream_repo'])}",
        f"upstream_branch = {_toml_str(cfg['upstream_branch'])}",
        "watched_paths = [",
    ]
    for wp in cfg.get("watched_paths", []):
        lines.append(f"  {_toml_str(wp)},")
    lines.extend(
        [
            "]",
            "",
            "# Runtime Selkies binary bundle pinned in Dockerfile and Dockerfile.ocr.",
            f"selkies_release = {_toml_str(cfg['selkies_release'])}",
            "",
            "# Last upstream `main` commit audited and synced into anvilsong/selkies-qemu.",
            f"qemu_crate_commit = {_toml_str(cfg['qemu_crate_commit'])}",
        ]
    )

    lines.extend(["", "# Commits after `qemu_crate_commit` already ported into selkies-qemu."])
    ported = cfg.get("ported", [])
    if not ported:
        lines.append("ported = []")
    else:
        lines.append("ported = [")
        for item in ported:
            lines.append(
                f"  {{ sha = {_toml_str(item['sha'])}, note = {_toml_str(item.get('note', ''))} }},"
            )
        lines.append("]")

    lines.extend(
        [
            "",
            "# Commits after `qemu_crate_commit` intentionally not ported (e.g. monorepo-only).",
        ]
    )
    skipped = cfg.get("skipped", [])
    if not skipped:
        lines.append("skipped = []")
    else:
        lines.append("skipped = [")
        for item in skipped:
            lines.append(
                f"  {{ sha = {_toml_str(item['sha'])}, reason = {_toml_str(item.get('reason', ''))} }},"
            )
        lines.append("]")

    lines.extend(["", "[path_map]"])
    for k, v in sorted(cfg.get("path_map", {}).items()):
        lines.append(f"{_toml_str(k)} = {_toml_str(v)}")

    lines.append("")
    return "\n".join(lines)


def save_config(path: Path, cfg: dict[str, Any]) -> None:
    validate_repo(cfg["upstream_repo"])
    content = dump_config(cfg)
    # Round-trip parse verification before writing.
    tomllib.loads(content)
    tmp_path: str | None = None
    try:
        with tempfile.NamedTemporaryFile(
            mode="w",
            encoding="utf-8",
            dir=path.parent,
            prefix=f".{path.name}.",
            suffix=".tmp",
            delete=False,
        ) as tmp_file:
            tmp_path = tmp_file.name
            tmp_file.write(content)
            tmp_file.flush()
            os.fsync(tmp_file.fileno())
        os.replace(tmp_path, path)
        tmp_path = None
    finally:
        if tmp_path is not None:
            try:
                os.unlink(tmp_path)
            except OSError:
                pass


def map_upstream_files(files: list[str], path_map: dict[str, str]) -> list[str]:
    mapped: list[str] = []
    seen: set[str] = set()
    for f in files:
        target = path_map.get(f)
        if target:
            for item in (part.strip() for part in target.split(",")):
                if item and item not in seen:
                    seen.add(item)
                    mapped.append(item)
    return mapped


def collect_status(cfg: dict[str, Any], gh: GitHubClient, max_commits: int = 40) -> dict[str, Any]:
    repo = validate_repo(cfg["upstream_repo"])
    branch = cfg["upstream_branch"]
    watermark = cfg["qemu_crate_commit"]
    current_rel = cfg["selkies_release"]
    watched_paths: list[str] = list(cfg.get("watched_paths", []))
    path_map: dict[str, str] = dict(cfg.get("path_map", {}))
    warnings: list[str] = []
    truncated = False

    ported_shas = {item["sha"] for item in cfg.get("ported", [])}
    skipped_shas = {item["sha"] for item in cfg.get("skipped", [])}
    triaged_shas = ported_shas | skipped_shas

    # 1. Check latest upstream release
    release_info: dict[str, Any] = {
        "current": current_rel,
        "latest": current_rel,
        "has_update": False,
        "url": "",
        "published_at": "",
        "name": "",
    }
    try:
        rel = gh.get_json(f"/repos/{repo}/releases/latest")
        latest_tag = str(rel.get("tag_name", "")).strip()
        release_info.update(
            {
                "latest": latest_tag,
                "has_update": is_newer_release(latest_tag, current_rel),
                "url": rel.get("html_url", ""),
                "published_at": rel.get("published_at", ""),
                "name": rel.get("name", latest_tag),
            }
        )
    except RuntimeError as exc:
        release_info["error"] = str(exc)

    # 2. Compare watermark..branch via GitHub Compare API to get exact chronological commits
    #    after the watermark, then intersect with commits touching watched_paths.
    compare = gh.get_json(
        f"/repos/{repo}/compare/{urllib.parse.quote(watermark, safe='')}...{urllib.parse.quote(branch, safe='')}"
    )
    ahead_by = int(compare.get("ahead_by", 0))
    compare_commits = compare.get("commits", [])
    head_sha = str(compare_commits[-1].get("sha", watermark)) if ahead_by > 0 and compare_commits else watermark
    if ahead_by > len(compare_commits) or ahead_by > 250:
        truncated = True
        warnings.append(
            f"GitHub Compare API truncated commit list ({len(compare_commits)} of {ahead_by} commits returned); "
            "advance watermark in smaller increments to avoid missing commits."
        )

    # Collect SHAs touching any watched_path via per-path commits endpoint (paginated when supported)
    watched_shas: set[str] = set()
    since_commit = gh.get_json(f"/repos/{repo}/commits/{urllib.parse.quote(watermark, safe='')}")
    since_date = since_commit.get("commit", {}).get("committer", {}).get("date", "")
    for wp in watched_paths:
        qs = urllib.parse.urlencode(
            {
                "sha": branch,
                "path": wp,
                "since": since_date,
                "per_page": 100,
            }
        )
        commits_path = f"/repos/{repo}/commits?{qs}"
        if hasattr(gh, "get_json_paginated"):
            entries, page_truncated = gh.get_json_paginated(commits_path)
        else:
            entries = gh.get_json(commits_path)
            page_truncated = len(entries) >= 100
        if page_truncated:
            truncated = True
            warnings.append(
                f"Watched path {wp!r} hit pagination/per_page cap ({len(entries)} commits); "
                "some commits may be omitted."
            )
        for entry in entries:
            sha = entry.get("sha", "")
            if sha and sha != watermark:
                watched_shas.add(sha)

    pending_commits: list[dict[str, Any]] = []
    for c in compare.get("commits", []):
        sha = c.get("sha", "")
        if sha not in watched_shas or sha in triaged_shas:
            continue
        detail = gh.get_json(f"/repos/{repo}/commits/{sha}")
        changed_files = [
            f["filename"]
            for f in detail.get("files", [])
            if any(
                f["filename"] == wp or f["filename"].startswith(wp.rstrip("/") + "/")
                for wp in watched_paths
            )
        ]
        if not changed_files:
            continue
        title = detail.get("commit", {}).get("message", "").splitlines()[0].strip()
        date = detail.get("commit", {}).get("author", {}).get("date", "")[:10]
        author = (detail.get("author") or {}).get("login") or detail.get("commit", {}).get(
            "author", {}
        ).get("name", "")
        pending_commits.append(
            {
                "sha": sha,
                "short_sha": sha[:10],
                "date": date,
                "author": author,
                "title": title,
                "url": detail.get("html_url", f"https://github.com/{repo}/commit/{sha}"),
                "upstream_files": changed_files,
                "local_targets": map_upstream_files(changed_files, path_map),
            }
        )
        if len(pending_commits) >= max_commits:
            break

    return {
        "upstream_repo": repo,
        "upstream_branch": branch,
        "watermark": watermark,
        "head_sha": head_sha,
        "ahead_by_total": ahead_by,
        "release": release_info,
        "pending_commits": pending_commits,
        "warnings": warnings,
        "truncated": truncated,
        "has_updates": bool(release_info.get("has_update") or pending_commits),
    }


def format_text(report: dict[str, Any]) -> str:
    rel = report["release"]
    lines = [
        f"Upstream:  {report['upstream_repo']} ({report['upstream_branch']})",
        f"Watermark: {report['watermark'][:10]}  (upstream ahead by {report['ahead_by_total']} total commits)",
        f"Release:   pinned {rel['current']} -> latest {rel['latest']}"
        + (" [UPDATE AVAILABLE]" if rel.get("has_update") else " [up to date]"),
        "",
    ]
    for warning in report.get("warnings", []):
        lines.append(f"WARNING: {warning}")
    if report.get("warnings"):
        lines.append("")
    commits = report["pending_commits"]
    if not commits:
        lines.append("Watched QEMU commits: up to date (0 un-triaged commits).")
    else:
        lines.append(f"Un-triaged watched QEMU commits ({len(commits)}):")
        for c in commits:
            targets = ", ".join(c["local_targets"]) if c["local_targets"] else "(review manually)"
            lines.append(f"  - {c['short_sha']}  {c['date']}  {c['title']}")
            lines.append(f"      upstream: {', '.join(c['upstream_files'])}")
            lines.append(f"      local:    {targets}")
        lines.append("")
        lines.append("Next steps:")
        lines.append("  ./scripts/upstream-sync.sh diff <sha>")
        lines.append("  ./scripts/upstream-sync.sh mark-ported <sha> \"<note>\"")
        lines.append("  ./scripts/upstream-sync.sh mark-skipped <sha> \"<reason>\"")
    return "\n".join(lines)


def format_markdown(report: dict[str, Any]) -> str:
    rel = report["release"]
    repo = report["upstream_repo"]
    lines = [
        "<!-- upstream-sync-digest -->",
        f"Automated upstream tracking digest for [`{repo}`](https://github.com/{repo}).",
        "",
        f"- **Pinned Selkies release**: `{rel['current']}`"
        + (
            f" -> **new release [`{rel['latest']}`]({rel['url']}) available** ({rel['published_at'][:10]})"
            if rel.get("has_update")
            else f" (up to date with `{rel['latest']}`)"
        ),
        f"- **Audited `crates/selkies-qemu` watermark**: [`{report['watermark'][:10]}`](https://github.com/{repo}/commit/{report['watermark']})",
        "",
    ]
    for warning in report.get("warnings", []):
        lines.append(f"> **Warning:** {warning}")
    if report.get("warnings"):
        lines.append("")
    commits = report["pending_commits"]
    if commits:
        lines.append(f"### Un-triaged Upstream QEMU Commits ({len(commits)})")
        lines.append("")
        lines.append("| Commit | Date | Summary | Upstream Files | Local Targets |")
        lines.append("| :--- | :--- | :--- | :--- | :--- |")
        for c in commits:
            u_files = ", ".join(f"`{f.removeprefix('crates/selkies-qemu/src/')}`" for f in c["upstream_files"])
            l_files = (
                ", ".join(f"`{f}`" for f in c["local_targets"])
                if c["local_targets"]
                else "_manual review_"
            )
            safe_title = c["title"].replace("|", "\\|")
            lines.append(
                f"| [`{c['short_sha']}`]({c['url']}) | {c['date']} | {safe_title} | {u_files} | {l_files} |"
            )
        lines.append("")
    else:
        lines.append("No un-triaged commits in `crates/selkies-qemu` since the watermark.")
        lines.append("")

    lines.extend(
        [
            "### Local Triage Commands",
            "```bash",
            "./scripts/upstream-sync.sh status",
            "./scripts/upstream-sync.sh diff <sha>",
            './scripts/upstream-sync.sh mark-ported <sha> "backported in ..."',
            './scripts/upstream-sync.sh mark-skipped <sha> "upstream-only ..."',
            "./scripts/upstream-sync.sh advance <full-or-short-sha>",
            "./scripts/upstream-sync.sh set-release <tag>",
            "```",
        ]
    )
    return "\n".join(lines)


def filter_unified_diff(diff_text: str, watched_paths: list[str]) -> str:
    sections = re.split(r"(?=^diff --git )", diff_text, flags=re.MULTILINE)
    kept: list[str] = []
    for sec in sections:
        if not sec.startswith("diff --git "):
            continue
        header = sec.splitlines()[0]
        m = re.match(r"^diff --git a/(.+?) b/(.+)$", header)
        if not m:
            continue
        a_path, b_path = m.group(1), m.group(2)
        if any(
            p == wp or p.startswith(wp.rstrip("/") + "/")
            for p in (a_path, b_path)
            for wp in watched_paths
        ):
            kept.append(sec)
    return "".join(kept)


def resolve_full_sha(cfg: dict[str, Any], gh: GitHubClient, sha_or_prefix: str) -> str:
    repo = validate_repo(cfg["upstream_repo"])
    if not HEX_SHA_RE.match(sha_or_prefix):
        raise ValueError(f"invalid commit SHA: {sha_or_prefix!r}")
    if len(sha_or_prefix) == 40:
        return sha_or_prefix
    detail = gh.get_json(
        f"/repos/{repo}/commits/{urllib.parse.quote(sha_or_prefix, safe='')}"
    )
    full = str(detail.get("sha", ""))
    if len(full) != 40:
        raise RuntimeError(f"could not resolve full SHA for {sha_or_prefix!r}")
    return full


def advance_watermark(cfg: dict[str, Any], gh: GitHubClient, sha_or_prefix: str) -> str:
    repo = validate_repo(cfg["upstream_repo"])
    branch = cfg["upstream_branch"]
    watermark = cfg["qemu_crate_commit"]
    full = resolve_full_sha(cfg, gh, sha_or_prefix)

    # 1. Verify target SHA is an ancestor of (or equal to) upstream_branch
    to_branch = gh.get_json(
        f"/repos/{repo}/compare/{urllib.parse.quote(full, safe='')}...{urllib.parse.quote(branch, safe='')}"
    )
    branch_status = str(to_branch.get("status", ""))
    if branch_status not in ("ahead", "identical"):
        raise ValueError(
            f"commit {full[:10]} is not on branch {branch!r} (compare status={branch_status!r})"
        )

    # 2. Verify target SHA is not behind or diverged from the current watermark
    from_wm = gh.get_json(
        f"/repos/{repo}/compare/{urllib.parse.quote(watermark, safe='')}...{urllib.parse.quote(full, safe='')}"
    )
    wm_status = str(from_wm.get("status", ""))
    if wm_status not in ("ahead", "identical"):
        raise ValueError(
            f"commit {full[:10]} is behind or diverged from watermark {watermark[:10]} "
            f"(compare status={wm_status!r})"
        )

    cfg["qemu_crate_commit"] = full
    cfg["ported"] = [x for x in cfg.get("ported", []) if x["sha"] != full]
    cfg["skipped"] = [x for x in cfg.get("skipped", []) if x["sha"] != full]
    return full


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Track upstream selkies-project/selkies changes")
    parser.add_argument("--config", type=Path, default=DEFAULT_CONFIG, help="Path to UPSTREAM_SYNC.toml")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_st = sub.add_parser("status", help="Show pending upstream releases and watched QEMU commits")
    p_st.add_argument("--format", choices=("text", "markdown", "json"), default="text")
    p_st.add_argument("--out", type=Path, help="Write rendered output to file")
    p_st.add_argument("--json-out", type=Path, help="Also write raw JSON report to file")
    p_st.add_argument("--exit-code", action="store_true", help="Exit 2 when updates are pending")

    p_diff = sub.add_parser("diff", help="Show unified diff for an upstream commit")
    p_diff.add_argument("sha", help="Upstream commit SHA (short or full)")
    p_diff.add_argument("--all", action="store_true", help="Show full commit diff (not filtered to watched paths)")

    p_port = sub.add_parser("mark-ported", help="Record an upstream commit as ported")
    p_port.add_argument("sha", help="Upstream commit SHA")
    p_port.add_argument("note", nargs="?", default="", help="Optional backport note")

    p_skip = sub.add_parser("mark-skipped", help="Record an upstream commit as intentionally skipped")
    p_skip.add_argument("sha", help="Upstream commit SHA")
    p_skip.add_argument("reason", help="Reason for skipping")

    p_adv = sub.add_parser("advance", help="Advance qemu_crate_commit watermark to a newer SHA")
    p_adv.add_argument("sha", help="Upstream commit SHA to become the new watermark")

    p_rel = sub.add_parser("set-release", help="Update pinned selkies_release watermark")
    p_rel.add_argument("tag", help="Release tag (e.g. 2.3.1)")

    args = parser.parse_args(argv)
    cfg = load_config(args.config)
    gh = GitHubClient(resolve_github_token())

    if args.cmd == "status":
        report = collect_status(cfg, gh)
        if args.format == "json":
            rendered = json.dumps(report, indent=2) + "\n"
        elif args.format == "markdown":
            rendered = format_markdown(report) + "\n"
        else:
            rendered = format_text(report) + "\n"
        if args.out:
            args.out.write_text(rendered, encoding="utf-8")
        else:
            sys.stdout.write(rendered)
        if args.json_out:
            args.json_out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        if args.exit_code and report["has_updates"]:
            return 2
        return 0

    if args.cmd == "diff":
        if not HEX_SHA_RE.match(args.sha):
            raise SystemExit(f"error: invalid SHA {args.sha!r}")
        raw = gh.get_diff(cfg["upstream_repo"], args.sha)
        out = raw if args.all else filter_unified_diff(raw, cfg.get("watched_paths", []))
        sys.stdout.write(out or "(no diff in watched_paths; pass --all to view full commit diff)\n")
        return 0

    if args.cmd == "mark-ported":
        full = resolve_full_sha(cfg, gh, args.sha)
        ported = [x for x in cfg.get("ported", []) if x["sha"] != full]
        ported.append({"sha": full, "note": args.note})
        cfg["ported"] = ported
        cfg["skipped"] = [x for x in cfg.get("skipped", []) if x["sha"] != full]
        save_config(args.config, cfg)
        print(f"Marked ported: {full[:10]} ({args.note})")
        return 0

    if args.cmd == "mark-skipped":
        full = resolve_full_sha(cfg, gh, args.sha)
        skipped = [x for x in cfg.get("skipped", []) if x["sha"] != full]
        skipped.append({"sha": full, "reason": args.reason})
        cfg["skipped"] = skipped
        cfg["ported"] = [x for x in cfg.get("ported", []) if x["sha"] != full]
        save_config(args.config, cfg)
        print(f"Marked skipped: {full[:10]} ({args.reason})")
        return 0

    if args.cmd == "advance":
        full = advance_watermark(cfg, gh, args.sha)
        save_config(args.config, cfg)
        print(f"Advanced qemu_crate_commit watermark to {full}")
        return 0

    if args.cmd == "set-release":
        tag = args.tag.strip().lstrip("vV")
        if not tag:
            raise SystemExit("error: release tag cannot be empty")
        cfg["selkies_release"] = tag
        save_config(args.config, cfg)
        print(f"Updated selkies_release watermark to {tag}")
        return 0

    return 1


if __name__ == "__main__":
    raise SystemExit(main())
