import argparse
import os
import shutil
import subprocess
import tempfile
from pathlib import Path


def scan(root, mode):
    environment = {
        key: value
        for key, value in os.environ.items()
        if not key.startswith(("BETTERLEAKS_", "GITLEAKS_"))
    }
    with tempfile.TemporaryDirectory(prefix="slimetrail-secrets-") as directory:
        temporary = Path(directory)
        flags = ["--no-allow-signatures", "--redact", "--silent", "--no-color"]
        if mode == "history":
            command = [
                "betterleaks",
                "git",
                str(root),
                "--allow-external-objects",
                "--include=merges",
                *flags,
            ]
        else:
            source = temporary / "source"
            source.mkdir()
            if mode == "staged":
                entries = subprocess.check_output(
                    ["git", "ls-files", "--stage", "-z"], cwd=root, timeout=30
                )
                for entry in filter(None, entries.split(b"\0")):
                    metadata, name = entry.split(b"\t", 1)
                    kind, blob, stage = metadata.split()
                    if stage != b"0":
                        raise RuntimeError("cannot scan an unmerged index")
                    if kind not in (b"100644", b"100755"):
                        continue
                    target = source / os.fsdecode(name)
                    target.parent.mkdir(parents=True, exist_ok=True)
                    target.write_bytes(
                        subprocess.check_output(
                            ["git", "cat-file", "blob", os.fsdecode(blob)],
                            cwd=root,
                            timeout=30,
                        )
                    )
            else:
                names = subprocess.check_output(
                    [
                        "git",
                        "ls-files",
                        "--cached",
                        "--others",
                        "--exclude-standard",
                        "-z",
                    ],
                    cwd=root,
                    timeout=30,
                )
                for name in set(filter(None, names.split(b"\0"))):
                    relative = Path(os.fsdecode(name))
                    path = root / relative
                    if any(
                        (root / part).is_symlink()
                        for part in [relative, *relative.parents]
                    ):
                        continue
                    if not path.is_file():
                        continue
                    target = source / relative
                    target.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copyfile(path, target)
            command = ["betterleaks", "filesystem", str(source), *flags]
        result = subprocess.run(
            command,
            env=environment,
            cwd=temporary,
            timeout=240,
            check=False,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        if result.returncode:
            print(f"secret scan failed (exit {result.returncode}); output suppressed")
        return result.returncode


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("mode", choices=["worktree", "staged", "history"])
    args = parser.parse_args()
    raise SystemExit(scan(Path(__file__).resolve().parents[1], args.mode))
