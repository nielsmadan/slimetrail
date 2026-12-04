import hashlib
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("build-release.sh")
TARGET = "x86_64-unknown-linux-gnu"


class BuildReleaseTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.repo = Path(self.temp.name)
        (self.repo / "scripts").mkdir()
        (self.repo / "scripts" / "build-release.sh").write_bytes(SCRIPT.read_bytes())
        (self.repo / "dist").mkdir()
        (self.repo / "dist" / "existing").write_text("keep")
        self.bin = self.repo / "bin"
        self.bin.mkdir()

    def tearDown(self):
        self.temp.cleanup()

    def command(self, name, body):
        path = self.bin / name
        path.write_text(f"#!/bin/bash\nset -euo pipefail\n{body}\n")
        path.chmod(0o755)

    def run_script(self, *args):
        env = os.environ.copy()
        env["PATH"] = f"{self.bin}:{env['PATH']}"
        return subprocess.run(
            [
                "bash",
                str(self.repo / "scripts" / "build-release.sh"),
                *(args or (TARGET,)),
            ],
            cwd=self.repo,
            env=env,
            text=True,
            capture_output=True,
        )

    def test_unsupported_target_preserves_existing_dist(self):
        result = self.run_script("unsupported-target")

        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((self.repo / "dist" / "existing").read_text(), "keep")

    def test_build_failure_preserves_existing_dist(self):
        self.command("rustup", f'echo "{TARGET}"')
        self.command("cargo", "exit 1")

        result = self.run_script()

        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((self.repo / "dist" / "existing").read_text(), "keep")

    def test_success_replaces_dist_after_artifacts_are_ready(self):
        self.command("rustup", f'echo "{TARGET}"')
        self.command(
            "cargo",
            """
target=""
while [ "$#" -gt 0 ]; do
    if [ "$1" = "--target" ]; then
        target="$2"
        break
    fi
    shift
done
mkdir -p "$PWD/target/$target/release"
printf new >"$PWD/target/$target/release/slimetrail"
""",
        )

        result = self.run_script()

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            (self.repo / "dist" / "slimetrail-linux-x86_64").read_text(),
            "new",
        )
        digest, name = (self.repo / "dist" / "SHA256SUMS").read_text().split()
        self.assertEqual(name, "slimetrail-linux-x86_64")
        self.assertEqual(digest, hashlib.sha256(b"new").hexdigest())

    def stub_binaries(self, targets):
        binaries = self.repo / "binaries"
        for target in targets:
            path = binaries / f"binary-{target}" / "slimetrail"
            path.parent.mkdir(parents=True)
            path.write_text(f"binary {target}")
            path.chmod(0o644)
        return binaries

    def test_assemble_mode_produces_release_files_without_building(self):
        targets = [
            "aarch64-apple-darwin",
            "x86_64-apple-darwin",
            "aarch64-unknown-linux-gnu",
            "x86_64-unknown-linux-gnu",
        ]
        binaries = self.stub_binaries(targets)
        self.command("rustup", "exit 1")
        self.command("cargo", "exit 1")
        self.command(
            "lipo",
            """
if [ "$1" = "-create" ]; then
    out="$3"
    shift 3
    cat "$@" >"$out"
fi
""",
        )

        result = self.run_script("--binaries", str(binaries))

        self.assertEqual(result.returncode, 0, result.stderr)
        dist = self.repo / "dist"
        names = sorted(path.name for path in dist.iterdir())
        self.assertEqual(
            names,
            [
                "SHA256SUMS",
                "slimetrail-linux-aarch64",
                "slimetrail-linux-x86_64",
                "slimetrail-macos-universal",
            ],
        )
        contents = {
            "slimetrail-linux-aarch64": b"binary aarch64-unknown-linux-gnu",
            "slimetrail-linux-x86_64": b"binary x86_64-unknown-linux-gnu",
            "slimetrail-macos-universal": b"binary aarch64-apple-darwinbinary x86_64-apple-darwin",
        }
        for name, data in contents.items():
            self.assertEqual((dist / name).read_bytes(), data)
            self.assertTrue(os.access(dist / name, os.X_OK), name)
        expected = "".join(
            f"{hashlib.sha256(data).hexdigest()}  {name}\n"
            for name, data in sorted(contents.items())
        )
        self.assertEqual((dist / "SHA256SUMS").read_text(), expected)
        self.assertFalse((dist / "existing").exists())

    def test_assemble_mode_rejects_a_missing_directory(self):
        result = self.run_script("--binaries", str(self.repo / "nope"))

        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((self.repo / "dist" / "existing").read_text(), "keep")


if __name__ == "__main__":
    unittest.main()
