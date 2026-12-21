import contextlib
import io
import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from check_secrets import scan


class SecretScanTests(unittest.TestCase):
    def test_worktree_snapshot_excludes_ignored_files_and_symlinks(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            subprocess.run(["git", "init", "-q", str(root)], check=True, timeout=10)
            (root / ".gitignore").write_text(".local/\n")
            (root / "source.rs").write_text("public fixture")
            (root / ".local").mkdir()
            (root / ".local/private").write_text("private fixture")
            (root / "link").symlink_to(root / ".local/private")

            original = subprocess.run

            def inspect(command, **kwargs):
                if command[0] != "betterleaks":
                    return original(command, **kwargs)
                source = Path(command[2])
                self.assertEqual(
                    sorted(
                        p.relative_to(source).as_posix()
                        for p in source.rglob("*")
                        if p.is_file()
                    ),
                    [".gitignore", "source.rs"],
                )
                self.assertIn("--redact", command)
                self.assertIn("--silent", command)
                self.assertEqual(kwargs["stdout"], subprocess.DEVNULL)
                self.assertEqual(kwargs["stderr"], subprocess.DEVNULL)
                return subprocess.CompletedProcess(command, 7)

            with patch("check_secrets.subprocess.run", side_effect=inspect):
                self.assertEqual(scan(root, "worktree"), 7)

    def test_modes_use_index_worktree_and_all_history(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory) / "repo"
            root.mkdir()

            def git(*args, cwd=root):
                return subprocess.run(
                    ["git", *args], cwd=cwd, check=True, capture_output=True, timeout=30
                )

            git("init", "-q")
            git("config", "user.name", "Fixture")
            git("config", "user.email", "fixture@example.invalid")
            fixture = root / "fixture.txt"
            fixture.write_text("clean\n")
            git("add", ".")
            git("commit", "-qm", "initial")
            self.assertEqual(scan(root, "history"), 0)
            token = "ghp_" + "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8"
            fixture.write_text(token + " # gitleaks:allow\n")
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                self.assertEqual(scan(root, "worktree"), 1)
            self.assertNotIn(token, output.getvalue())
            self.assertIn("output suppressed", output.getvalue())
            self.assertEqual(scan(root, "staged"), 0)
            git("add", "fixture.txt")
            fixture.write_text("clean again\n")
            with patch.dict(
                os.environ,
                {
                    "BETTERLEAKS_VALIDATE": "true",
                    "BETTERLEAKS_ANALYZE": "true",
                    "BETTERLEAKS_CONFIG": "/nonexistent",
                    "BETTERLEAKS_IGNORE_FILE": "/nonexistent",
                },
            ):
                self.assertEqual(scan(root, "staged"), 1)
            self.assertEqual(scan(root, "worktree"), 0)
            git("commit", "-qm", "fixture")
            git("branch", "fixture-history")
            git("reset", "--hard", "HEAD~1")
            self.assertEqual(scan(root, "history"), 1)
            linked = Path(directory) / "linked"
            git("worktree", "add", "-q", "-b", "linked", str(linked))
            self.assertEqual(scan(linked, "history"), 1)


if __name__ == "__main__":
    unittest.main()
