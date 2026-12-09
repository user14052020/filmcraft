#!/usr/bin/env python3
"""Explicit setup-time download of pinned, checksummed official model assets."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import sys
import tempfile
import urllib.request
import zipfile

DF_REV = "978576aa8400552a4ce9730838c635aa30db5e61"
RESEMBLE_REV = "4e3510ce4a8391159f665903544c5150bee7b2cb"
DF_URL = f"https://raw.githubusercontent.com/Rikorose/DeepFilterNet/{DF_REV}/models/DeepFilterNet3.zip"
DF_SHA = "49c52edc8947ae1f9bf50d81530beaf3a2c3245aeaf34b6f31ff535cd22284d2"
RESEMBLE = [
    ("hparams.yaml", 717, "80c3f15bc5a5b2cacf2c698699a0f6599d62911c0d53e1d6dee895c0d7cbaeac"),
    ("ds/G/latest", 7, "37a8eec1ce19687d132fe29051dca629d164e2c4958ba141d5f4133a33f0688f"),
    ("ds/G/default/mp_rank_00_model_states.pt", 713176232, "f9d035f318de3e6d919bc70cf7ad7d32b4fe92ec5cbe0b30029a27f5db07d9d6"),
]


def digest(path):
    h = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            h.update(block)
    return h.hexdigest()


def download(url, destination, size, sha):
    destination.parent.mkdir(parents=True, exist_ok=True)
    if destination.is_file() and destination.stat().st_size == size and digest(destination) == sha:
        return
    fd, part = tempfile.mkstemp(prefix=".download-", dir=destination.parent)
    try:
        request = urllib.request.Request(url, headers={"User-Agent": "FilmCraft-audio-cleanup-setup"})
        print(f"Downloading {destination.name} ({size / 1_000_000:.1f} MB)", flush=True)
        with os.fdopen(fd, "wb") as output, urllib.request.urlopen(request, timeout=60) as response:
            received = 0
            for block in iter(lambda: response.read(1024 * 1024), b""):
                received += len(block)
                if received > size:
                    raise RuntimeError(f"Unexpected download size: {destination.name}")
                output.write(block)
        if received != size or digest(Path(part)) != sha:
            raise RuntimeError(f"Checksum mismatch: {destination.name}; existing model was preserved")
        os.replace(part, destination)
    finally:
        if os.path.exists(part):
            os.unlink(part)


def main():
    root = Path(sys.argv[1]).resolve()
    models = root / "models"
    models.mkdir(parents=True, exist_ok=True)
    manifest = {"schema": 1, "deepfilternet": {}, "resemble": {}}
    # Extract only these two known regular files; never extract archive paths wholesale.
    with tempfile.TemporaryDirectory(prefix=".deepfilter-", dir=models) as work:
        archive = Path(work) / "DeepFilterNet3.zip"
        download(DF_URL, archive, 7986207, DF_SHA)
        with zipfile.ZipFile(archive) as source:
            for rel, size in [("config.ini", 2067), ("checkpoints/model_120.ckpt.best", 8714073)]:
                member = source.getinfo("DeepFilterNet3/" + rel)
                if member.file_size != size:
                    raise RuntimeError("Unexpected DeepFilterNet model archive")
                dest = models / "DeepFilterNet3" / rel
                dest.parent.mkdir(parents=True, exist_ok=True)
                staged = Path(work) / Path(rel).name
                with source.open(member) as inp, staged.open("wb") as out:
                    shutil.copyfileobj(inp, out)
                sha = digest(staged)
                os.replace(staged, dest)
                manifest["deepfilternet"][str(dest.relative_to(models))] = {"size": size, "sha256": sha}
    for rel, size, sha in RESEMBLE:
        destination = models / "resemble" / rel
        url = f"https://huggingface.co/ResembleAI/resemble-enhance/resolve/{RESEMBLE_REV}/enhancer_stage2/{rel}"
        download(url, destination, size, sha)
        manifest["resemble"][str(destination.relative_to(models))] = {"size": size, "sha256": sha}
    # A complete manifest is the readiness marker. Processing never downloads missing files.
    manifest["sources"] = {
        "deepfilternet": {"url": DF_URL, "license": "MIT OR Apache-2.0", "author": "Hendrik Schroeter and contributors"},
        "resemble": {"url": f"https://huggingface.co/ResembleAI/resemble-enhance/tree/{RESEMBLE_REV}", "license": "MIT", "author": "Resemble AI"},
    }
    temporary = models / ".manifest.json.tmp"
    temporary.write_text(json.dumps(manifest, indent=2) + "\n")
    os.replace(temporary, models / "manifest.json")
    print("Official model downloads complete and SHA-256 verified.", flush=True)


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        print(f"Model preparation failed: {error}", file=sys.stderr)
        sys.exit(1)
