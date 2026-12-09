#!/usr/bin/env bash
# Explicit, user-run setup. Does not build or launch FilmCraft or process media.
set -euo pipefail
SOURCE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [ "$(uname -s)" != Darwin ] || [ "$(uname -m)" != arm64 ]; then
  echo 'This preparation script targets an Apple-silicon Mac.' >&2
  exit 1
fi
TOOLS_ROOT="${FILMCRAFT_CLEANUP_TOOLS_DIR:-${FILMCRAFT_DATA_DIR:-$HOME/Library/Application Support/FilmCraft}/audio-cleanup}"
case "$TOOLS_ROOT" in /*) ;; *) echo 'FILMCRAFT_CLEANUP_TOOLS_DIR must be an absolute path.' >&2; exit 1 ;; esac
PYTHON="${FILMCRAFT_CLEANUP_PYTHON:-}"
if [ -z "$PYTHON" ]; then
  for candidate in python3.11 python3.10 "$HOME/.local/bin/python3.11" "$HOME/.local/bin/python3.10" \
      /opt/homebrew/opt/python@3.11/bin/python3.11 /opt/homebrew/opt/python@3.10/bin/python3.10 python3; do
    if command -v "$candidate" >/dev/null 2>&1 && "$candidate" -c 'import sys; sys.exit(0 if sys.version_info[:2] in ((3, 10), (3, 11)) else 1)'; then
      PYTHON="$(command -v "$candidate")"
      break
    fi
  done
fi
if [ -z "$PYTHON" ] || ! "$PYTHON" -c 'import platform,sys; sys.exit(0 if sys.version_info[:2] in ((3, 10), (3, 11)) and platform.machine() == "arm64" else 1)'; then
  echo 'Install native arm64 Python 3.11 (or 3.10), then set FILMCRAFT_CLEANUP_PYTHON to its absolute executable path.' >&2
  exit 1
fi
mkdir -p "$TOOLS_ROOT/venvs" "$TOOLS_ROOT/models"
export PYTHONNOUSERSITE=1
export DS_ACCELERATOR=cpu
export DS_BUILD_OPS=0
export CUDA_VISIBLE_DEVICES=""
# Prevent an unrelated shell configuration from requesting native DeepSpeed kernels.
while IFS='=' read -r key value; do
  case "$key" in DS_BUILD_*) export "$key=0" ;; esac
done < <(env)
for env_name in deepfilternet resemble; do
  ENV_DIR="$TOOLS_ROOT/venvs/$env_name"
  if [ ! -x "$ENV_DIR/bin/python" ]; then
    "$PYTHON" -m venv "$ENV_DIR"
  fi
  "$ENV_DIR/bin/python" -c 'import platform,sys; sys.exit(0 if sys.version_info[:2] in ((3, 10), (3, 11)) and platform.machine() == "arm64" else 1)' || {
    echo "Existing environment is incompatible: $ENV_DIR. Choose a new FILMCRAFT_CLEANUP_TOOLS_DIR." >&2; exit 1;
  }
  "$ENV_DIR/bin/python" -m pip install --upgrade 'pip==25.0.1' 'setuptools==75.8.0' 'wheel==0.45.1'
  "$ENV_DIR/bin/python" -m pip install --only-binary=torch,torchaudio,torchvision,numpy,scipy,pandas,matplotlib,deepfilterlib -r "$SOURCE_DIR/requirements-$env_name.txt"
done
# Upstream's 0.12.4 pin requires legacy accelerator handling; newer CPU support avoids that.
"$TOOLS_ROOT/venvs/resemble/bin/python" -m pip install --no-build-isolation --no-deps 'deepspeed==0.16.9'
"$TOOLS_ROOT/venvs/resemble/bin/python" -m pip install --no-deps --no-build-isolation \
  'git+https://github.com/resemble-ai/resemble-enhance.git@8e978149bfe8abab3eb77d965d579a111afdb0ff'
"$PYTHON" "$SOURCE_DIR/prepare_models.py" "$TOOLS_ROOT"
cp "$SOURCE_DIR/cleanup.py" "$TOOLS_ROOT/cleanup.py"
cp "$SOURCE_DIR/run-cleanup" "$TOOLS_ROOT/run-cleanup"
cp "$SOURCE_DIR/README.md" "$TOOLS_ROOT/README.md"
chmod 755 "$TOOLS_ROOT/run-cleanup"
printf 'Ready: %s\nFilmCraft was not built or launched. No audio was processed.\n' "$TOOLS_ROOT"
