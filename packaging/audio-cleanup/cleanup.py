#!/usr/bin/env python3
"""Offline subprocess adapter. Original FilmCraft integration, MIT OR Apache-2.0.

Input/output: absolute paths, WAV, 48 kHz, 1–8 channels, exactly equal frame counts.
The model runs on each channel independently on fixed time intervals. No channel averaging,
per-channel time stretching, auto-download, subprocess shell, or FFmpeg invocation.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import sys
import tempfile

# Set before importing either toolkit; CPU inference must not depend on a user's CUDA setup.
os.environ["DS_ACCELERATOR"] = "cpu"
os.environ["CUDA_VISIBLE_DEVICES"] = ""
os.environ["MPLBACKEND"] = "Agg"
os.environ["HF_HUB_OFFLINE"] = "1"

RATE = 48000
CORE_FRAMES = 20 * RATE
CONTEXT_FRAMES = RATE
ROOT = Path(__file__).resolve().parent


def require_models(backend):
    models = ROOT / "models"
    try:
        manifest = json.loads((models / "manifest.json").read_text())
        group = manifest["deepfilternet" if backend == "deepfilternet" else "resemble"]
        if manifest.get("schema") != 1 or not group:
            raise ValueError("invalid model manifest")
        required = ({"DeepFilterNet3/config.ini", "DeepFilterNet3/checkpoints/model_120.ckpt.best"}
                    if backend == "deepfilternet" else
                    {"resemble/hparams.yaml", "resemble/ds/G/latest", "resemble/ds/G/default/mp_rank_00_model_states.pt"})
        if not isinstance(group, dict) or set(group) != required:
            raise ValueError("incomplete model manifest")
        for rel, expected in group.items():
            path = (models / rel).resolve()
            if not path.is_relative_to(models.resolve()) or not path.is_file() or path.stat().st_size != expected["size"]:
                raise ValueError(f"missing or incomplete model: {rel}")
            h = hashlib.sha256()
            with path.open("rb") as source:
                for block in iter(lambda: source.read(1024 * 1024), b""):
                    h.update(block)
            if h.hexdigest() != expected["sha256"]:
                raise ValueError(f"model checksum mismatch: {rel}")
    except (OSError, ValueError, KeyError, TypeError) as error:
        raise RuntimeError(f"{error}. Run bash packaging/audio-cleanup/prepare.sh from FilmCraft sources.") from error
    return models


def load_processor(backend, models):
    import torch
    from torchaudio.functional import resample

    torch.set_num_threads(min(8, max(1, os.cpu_count() or 1)))
    torch.manual_seed(0)
    if backend == "deepfilternet":
        from df.enhance import enhance, init_df
        model, state, _ = init_df(str(models / "DeepFilterNet3"), log_level="ERROR", log_file=None)
        if state.sr() != RATE:
            raise RuntimeError("DeepFilterNet model must use 48 kHz")
        model.to("cpu")

        def process(samples):
            # pad=True includes STFT/lookahead compensation and returns the original length.
            return enhance(model, state, samples.unsqueeze(0), pad=True).squeeze(0)
        return process

    from resemble_enhance.enhancer.inference import load_enhancer
    from resemble_enhance.inference import inference_chunk, remove_weight_norm_recursively
    model = load_enhancer(models / "resemble", "cpu")
    model.configurate_(nfe=32, solver="midpoint", lambd=0.9, tau=0.5)
    if backend == "resemble-denoise":
        model = model.denoiser
    remove_weight_norm_recursively(model)

    def process(samples):
        # Use the upstream single-chunk API, avoiding its adaptive cross-correlation merge:
        # independently aligning stereo channels would move their timing relative to each other.
        target_rate = int(model.hp.wav_rate)
        if target_rate != 44100:
            raise RuntimeError("Resemble model must use 44.1 kHz")
        converted = resample(samples, RATE, target_rate, lowpass_filter_width=64)
        enhanced = inference_chunk(model, converted, target_rate, "cpu")
        restored = resample(enhanced, target_rate, RATE, lowpass_filter_width=64)
        # Rational resampling may round by one frame. Never time-stretch model output.
        delta = restored.numel() - samples.numel()
        if abs(delta) > 2:
            raise RuntimeError("Resemble changed the audio duration unexpectedly")
        if delta < 0:
            restored = torch.nn.functional.pad(restored, (0, -delta))
        return restored[:samples.numel()]
    return process


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--backend", required=True, choices=["deepfilternet", "resemble-denoise", "resemble-enhance"])
    parser.add_argument("--input", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    if not args.input.is_absolute() or not args.output.is_absolute():
        raise ValueError("Input and output paths must be absolute")
    if args.input.resolve() == args.output.resolve() or args.output.exists():
        raise ValueError("Output must be a new file, distinct from the original audio")
    if not args.output.parent.is_dir():
        raise ValueError("Output directory does not exist")
    models = require_models(args.backend)
    import numpy as np
    import soundfile as sf
    import torch

    process = load_processor(args.backend, models)
    temporary = None
    try:
        with sf.SoundFile(args.input, mode="r") as source:
            frames, channels = len(source), source.channels
            if source.samplerate != RATE or source.format not in ("WAV", "WAVEX"):
                raise ValueError("Cleanup expects a 48 kHz WAV file")
            if not 1 <= channels <= 8 or frames <= 0 or frames * channels * 4 > 0xFFFFFFFF - 1024:
                raise ValueError("Unsupported channel count or audio size (maximum WAV size is 4 GiB)")
            fd, temporary = tempfile.mkstemp(prefix=".cleanup-", suffix=".wav", dir=args.output.parent)
            os.close(fd)
            with sf.SoundFile(temporary, mode="w", samplerate=RATE, channels=channels, format="WAV", subtype="FLOAT") as output:
                with torch.inference_mode():
                    for start in range(0, frames, CORE_FRAMES):
                        end = min(frames, start + CORE_FRAMES)
                        left, right = max(0, start - CONTEXT_FRAMES), min(frames, end + CONTEXT_FRAMES)
                        source.seek(left)
                        raw = source.read(right - left, dtype="float32", always_2d=True)
                        if len(raw) != right - left or not np.isfinite(raw).all():
                            raise ValueError("Input contains incomplete or non-finite audio samples")
                        cleaned = np.empty((end - start, channels), dtype=np.float32)
                        for channel in range(channels):
                            signal = torch.from_numpy(raw[:, channel].copy())
                            if signal.abs().max().item() < 1e-8:
                                result = torch.zeros_like(signal)
                            else:
                                # Equal random seed for identical channels; deterministic sampling.
                                torch.manual_seed(start)
                                result = process(signal).detach().cpu().flatten()
                            if result.numel() != len(raw) or not torch.isfinite(result).all().item():
                                raise RuntimeError("Cleanup model returned invalid samples or changed duration")
                            cleaned[:, channel] = result[start - left:end - left].numpy()
                        output.write(cleaned)
                        print(f"FilmCraft cleanup: {args.backend} {end * 100 // frames}%", file=sys.stderr, flush=True)
            if args.output.exists():
                raise ValueError("Output appeared while processing; it was not overwritten")
            os.replace(temporary, args.output)
            temporary = None
        print(json.dumps({"backend": args.backend, "sampleRate": RATE, "channels": channels, "frames": frames}))
    finally:
        if temporary is not None:
            Path(temporary).unlink(missing_ok=True)


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        print("Audio cleanup cancelled.", file=sys.stderr)
        sys.exit(130)
    except Exception as error:
        print(f"Audio cleanup failed: {error}", file=sys.stderr)
        print("Prepare the external tools with bash packaging/audio-cleanup/prepare.sh; the original media is unchanged.", file=sys.stderr)
        sys.exit(1)
