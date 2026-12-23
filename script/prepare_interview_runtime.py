#!/usr/bin/env python3
"""Prepare pinned, offline interview embeddings and the official ONNX runtime."""
import hashlib
import json
import os
import platform
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import zipfile

ROOT = Path(__file__).resolve().parents[1]
RUNTIME = ROOT / "src-tauri/resources/runtime"
MODEL = RUNTIME / "interview-semantic"
REVISION = "faf4aa4225822f3bc6376869cb1164e8e3feedd0"
REPOSITORY = "Qdrant/paraphrase-multilingual-MiniLM-L12-v2-onnx-Q"
VERSION = "1.23.2"


def download(url, destination):
    destination.parent.mkdir(parents=True, exist_ok=True)
    if not destination.is_file():
        temporary = destination.with_name(destination.name + ".download")
        subprocess.run(["curl", "--fail", "--location", "--retry", "3", "--connect-timeout", "30",
                        "--output", str(temporary), url], check=True)
        temporary.replace(destination)
    return {"file": str(destination.relative_to(RUNTIME)), "url": url,
            "sha256": hashlib.file_digest(destination.open("rb"), "sha256").hexdigest(),
            "bytes": destination.stat().st_size}


def main():
    RUNTIME.mkdir(parents=True, exist_ok=True)
    entries = []
    for name in ["model_optimized.onnx", "tokenizer.json", "config.json", "special_tokens_map.json", "tokenizer_config.json", "README.md"]:
        entries.append(download(f"https://huggingface.co/{REPOSITORY}/resolve/{REVISION}/{name}", MODEL / name))
    entries.append(download("https://www.apache.org/licenses/LICENSE-2.0.txt", MODEL / "LICENSE"))
    machine = platform.machine().lower()
    arch = "arm64" if machine in ("arm64", "aarch64") else "x64"
    system = platform.system()
    if system == "Darwin":
        asset, library = f"onnxruntime-osx-{arch}-{VERSION}.tgz", f"libonnxruntime.{VERSION}.dylib"
    elif system == "Linux":
        asset, library = f"onnxruntime-linux-{'aarch64' if arch == 'arm64' else 'x64'}-{VERSION}.tgz", f"libonnxruntime.so.{VERSION}"
    elif system == "Windows":
        asset, library = f"onnxruntime-win-{arch}-{VERSION}.zip", "onnxruntime.dll"
    else:
        raise RuntimeError(f"Unsupported platform: {system}")
    destination = RUNTIME / library
    url = f"https://github.com/microsoft/onnxruntime/releases/download/v{VERSION}/{asset}"
    if not destination.is_file():
        with tempfile.TemporaryDirectory(prefix="careeros-onnx-") as directory:
            archive = Path(directory) / asset
            subprocess.run(["curl", "--fail", "--location", "--retry", "3", "--output", str(archive), url], check=True)
            if asset.endswith(".zip"):
                with zipfile.ZipFile(archive) as bundle:
                    member = next(name for name in bundle.namelist() if Path(name).name == library)
                    with bundle.open(member) as source, destination.open("xb") as target:
                        shutil.copyfileobj(source, target)
            else:
                with tarfile.open(archive) as bundle:
                    member = next(item for item in bundle.getmembers() if Path(item.name).name == library and item.isfile())
                    with bundle.extractfile(member) as source, destination.open("xb") as target:
                        shutil.copyfileobj(source, target)
        if system == "Darwin":
            subprocess.run(["codesign", "--force", "--sign", "-", str(destination)], check=True)
    entries.append({"file": library, "url": url, "sha256": hashlib.file_digest(destination.open("rb"), "sha256").hexdigest(), "bytes": destination.stat().st_size})
    entries.append(download(f"https://raw.githubusercontent.com/microsoft/onnxruntime/v{VERSION}/LICENSE", RUNTIME / "INTERVIEW-ONNX-LICENSE"))
    manifest = {"model": REPOSITORY, "revision": REVISION, "runtimeVersion": VERSION, "platform": system, "architecture": arch, "files": entries}
    (MODEL / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    print(json.dumps({"model": REPOSITORY, "files": len(entries), "totalBytes": sum(item["bytes"] for item in entries)}))


if __name__ == "__main__":
    main()
