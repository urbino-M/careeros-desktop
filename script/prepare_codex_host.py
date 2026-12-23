"""Prepare the official CLI and its matching helpers for both local and CI builds."""
import hashlib
import json
import os
import platform
import shutil
import subprocess
import tarfile
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
RUNTIME = ROOT / "src-tauri/resources/runtime"
PIN = json.loads(Path(__file__).with_name("codex-runtime.json").read_text())
NOTICES = {
    "codex-resources/NOTICE": ROOT / "licenses/openai-codex-NOTICE.txt",
    "codex-resources/ripgrep-LICENSE-MIT.txt": ROOT / "licenses/ripgrep-LICENSE-MIT.txt",
}


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def verify(directory, spec):
    expected = {**spec["files"], **{name: sha256(src) for name, src in NOTICES.items()}}
    if directory.is_symlink() or not directory.is_dir():
        return False
    for path in directory.rglob("*"):
        if path.is_symlink() or (not path.is_dir() and path.relative_to(directory).as_posix() not in expected):
            return False
    for name, digest in expected.items():
        path = directory / name
        if not path.is_file() or sha256(path) != digest:
            return False
        if os.name != "nt" and name.startswith(("bin/", "codex-path/")) and not os.access(path, os.X_OK):
            return False
    return True


def prepare(target=None, archive=None, runtime=RUNTIME):
    if target is None:
        target = {("Darwin", "arm64"): "darwin", ("Windows", "amd64"): "win32",
                  ("Windows", "x86_64"): "win32"}.get((platform.system(), platform.machine().lower()))
    if target not in PIN["targets"]:
        raise RuntimeError("No pinned Codex runtime for this build platform")
    spec = PIN["targets"][target]
    destination = runtime / f"codex-{target}"
    if verify(destination, spec):
        return destination
    if destination.is_symlink():
        raise RuntimeError(f"Refusing to replace a symlink: {destination}")
    asset = f'codex-package-{spec["target"]}.tar.gz'
    runtime.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=".codex-stage-", dir=runtime) as directory:
        work = Path(directory)
        if archive is None:
            archive = work / asset
            url = f'https://github.com/openai/codex/releases/download/rust-v{PIN["version"]}/{asset}'
            subprocess.run(["curl.exe" if os.name == "nt" else "curl", "-fsSL", "--retry", "3",
                            "--connect-timeout", "30", url, "-o", str(archive)], check=True)
        if sha256(archive) != spec["archiveSha256"]:
            raise RuntimeError(f"Codex archive SHA256 mismatch: {asset}")
        staged = work / "package"
        # Only materialize pinned entries. The upstream package also contains
        # optional voice assets that CareerOS does not use.
        with tarfile.open(archive, "r|gz") as package:
            for member in package:
                if member.name not in spec["files"]:
                    continue
                if not member.isfile():
                    raise RuntimeError(f"Expected a regular file: {member.name}")
                path = staged / member.name
                path.parent.mkdir(parents=True, exist_ok=True)
                with package.extractfile(member) as source, path.open("xb") as output:
                    shutil.copyfileobj(source, output)
                if member.name != "codex-package.json":
                    path.chmod(0o755)
        for name, source in NOTICES.items():
            (staged / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(source, staged / name)
        if not verify(staged, spec):
            raise RuntimeError(f"Codex {target} package missing files or failed SHA256 verification")
        previous = work / "previous"
        if destination.exists():
            destination.rename(previous)
        try:
            staged.rename(destination)
        except OSError:
            if previous.exists():
                previous.rename(destination)
            raise
    print(f'Prepared Codex {PIN["version"]} ({spec["target"]})')
    return destination


if __name__ == "__main__":
    prepare()
