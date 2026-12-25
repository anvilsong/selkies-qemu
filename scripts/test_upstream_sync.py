#!/usr/bin/env python3
"""Unit tests for scripts/upstream_sync.py (zero network calls)."""

from __future__ import annotations

import tempfile
import unittest
from pathlib import Path

import upstream_sync


class UpstreamSyncTests(unittest.TestCase):
    def test_semver_comparison(self) -> None:
        self.assertTrue(upstream_sync.is_newer_release("2.3.1", "2.3.0"))
        self.assertTrue(upstream_sync.is_newer_release("v2.4.0", "2.3.1"))
        self.assertFalse(upstream_sync.is_newer_release("2.3.0", "2.3.0"))
        self.assertFalse(upstream_sync.is_newer_release("2.2.9", "2.3.0"))

    def test_config_roundtrip(self) -> None:
        cfg = upstream_sync.load_config(upstream_sync.DEFAULT_CONFIG)
        self.assertEqual(cfg["upstream_repo"], "selkies-project/selkies")
        self.assertEqual(len(cfg["qemu_crate_commit"]), 40)
        with tempfile.TemporaryDirectory() as td:
            out = Path(td) / "UPSTREAM_SYNC.toml"
            cfg["ported"] = [{"sha": "a" * 40, "note": 'backported "cleanly"'}]
            cfg["skipped"] = [{"sha": "b" * 40, "reason": "monorepo CLI only"}]
            upstream_sync.save_config(out, cfg)
            reloaded = upstream_sync.load_config(out)
            self.assertEqual(reloaded["ported"], cfg["ported"])
            self.assertEqual(reloaded["skipped"], cfg["skipped"])
            self.assertEqual(reloaded["path_map"], cfg["path_map"])

    def test_filter_unified_diff(self) -> None:
        sample = (
            "diff --git a/crates/pixelflux/src/lib.rs b/crates/pixelflux/src/lib.rs\n"
            "--- a/crates/pixelflux/src/lib.rs\n+++ b/crates/pixelflux/src/lib.rs\n+x\n"
            "diff --git a/crates/selkies-qemu/src/dbus/audio.rs b/crates/selkies-qemu/src/dbus/audio.rs\n"
            "--- a/crates/selkies-qemu/src/dbus/audio.rs\n+++ b/crates/selkies-qemu/src/dbus/audio.rs\n+y\n"
        )
        filtered = upstream_sync.filter_unified_diff(sample, ["crates/selkies-qemu"])
        self.assertIn("crates/selkies-qemu/src/dbus/audio.rs", filtered)
        self.assertNotIn("crates/pixelflux/src/lib.rs", filtered)

    def test_collect_status_and_markdown_rendering(self) -> None:
        watermark = "1" * 40
        c1 = "2" * 40
        c2 = "3" * 40

        class FakeGH:
            def get_json(self, path: str):
                if path.endswith("/releases/latest"):
                    return {
                        "tag_name": "2.3.1",
                        "html_url": "https://github.com/selkies-project/selkies/releases/tag/2.3.1",
                        "published_at": "2026-12-19T18:13:39Z",
                        "name": "2.3.1",
                    }
                if f"/compare/{watermark}...main" in path:
                    return {
                        "ahead_by": 2,
                        "commits": [{"sha": c1}, {"sha": c2}],
                    }
                if path.endswith(f"/commits/{watermark}"):
                    return {"commit": {"committer": {"date": "2026-12-24T21:59:21Z"}}}
                if "/commits?" in path:
                    return [{"sha": c1}, {"sha": c2}]
                if path.endswith(f"/commits/{c1}"):
                    return {
                        "sha": c1,
                        "html_url": f"https://github.com/selkies-project/selkies/commit/{c1}",
                        "commit": {
                            "message": "fix(qemu): audio fix",
                            "author": {"date": "2026-12-25T10:00:00Z", "name": "dev"},
                        },
                        "files": [{"filename": "crates/selkies-qemu/src/dbus/audio.rs"}],
                    }
                if path.endswith(f"/commits/{c2}"):
                    return {
                        "sha": c2,
                        "html_url": f"https://github.com/selkies-project/selkies/commit/{c2}",
                        "commit": {
                            "message": "skip me",
                            "author": {"date": "2026-12-25T11:00:00Z", "name": "dev"},
                        },
                        "files": [{"filename": "crates/selkies-qemu/src/qmp.rs"}],
                    }
                raise AssertionError(f"unexpected path: {path}")

        cfg = {
            "upstream_repo": "selkies-project/selkies",
            "upstream_branch": "main",
            "watched_paths": ["crates/selkies-qemu"],
            "selkies_release": "2.3.0",
            "qemu_crate_commit": watermark,
            "path_map": {"crates/selkies-qemu/src/dbus/audio.rs": "src/dbus/audio.rs"},
            "ported": [],
            "skipped": [{"sha": c2, "reason": "not applicable"}],
        }
        report = upstream_sync.collect_status(cfg, FakeGH())  # type: ignore[arg-type]
        self.assertTrue(report["has_updates"])
        self.assertTrue(report["release"]["has_update"])
        self.assertEqual(len(report["pending_commits"]), 1)
        self.assertEqual(report["pending_commits"][0]["local_targets"], ["src/dbus/audio.rs"])
        md = upstream_sync.format_markdown(report)
        self.assertIn("2.3.1", md)
        self.assertIn("src/dbus/audio.rs", md)
        self.assertNotIn(c2[:10], md)


if __name__ == "__main__":
    unittest.main()
