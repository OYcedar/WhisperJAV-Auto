"""Ephemeral WhisperJAV 1.10.4 adapter, embedded in the Rust executable.

Only the spawned ensemble worker changes. The engine still owns scene cuts,
timing offsets, stitching, sanitization, merging and its final quality gates.
"""
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import tempfile


def regular(path, directory=False):
    try:
        info = path.lstat()
        test = stat.S_ISDIR if directory else stat.S_ISREG
        return test(info.st_mode) and not (
            getattr(info, "st_file_attributes", 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT
        )
    except OSError:
        return False


def digest(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True, ensure_ascii=False,
                                     allow_nan=False).encode()).hexdigest()


def audio_hash(path):
    if not regular(path) or not path.stat().st_size:
        raise ValueError("missing audio")
    result = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            result.update(block)
    return result.hexdigest()


def read_text(path):
    if not regular(path) or path.stat().st_size > 16 * 1024 * 1024:
        raise ValueError("invalid scene file")
    return path.read_text(encoding="utf-8")


def store(path, key, text, vad):
    # No partial record is ever a resume point, even if the process is killed.
    data = [key, text, vad]
    if os.path.lexists(path) and not regular(path):
        raise ValueError("unsafe checkpoint")
    stream = tempfile.NamedTemporaryFile("w", dir=path.parent, prefix=".pending-",
                                         encoding="utf-8", delete=False)
    temporary = Path(stream.name)
    try:
        with stream:
            json.dump([digest(data), data], stream, ensure_ascii=False, allow_nan=False)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
    finally:
        temporary.unlink(missing_ok=True)


def load(path, key):
    checksum, data = json.loads(read_text(path))
    saved, text, vad = data
    if (saved != key or not isinstance(text, str) or not isinstance(vad, list)
            or checksum != digest(data)):
        raise ValueError("checkpoint mismatch")
    return text, vad


def legacy_fidelity(worker, audio, fingerprint, recognizer):
    """Recover 2.0.0 only with matching audio AND a complete post-write report.

    Reapply this engine's own segment filters. This also distinguishes real
    empty output from an SRT that was truncated when closing the console.
    """
    import datetime
    import srt

    previous = worker / "scenes" / audio.name
    if audio_hash(previous) != fingerprint:
        return None
    subtitle = worker / "scene_srts" / (audio.stem + ".srt")
    groups = json.loads(read_text(subtitle.with_suffix(".transcribe.json")))
    if not isinstance(groups, list) or not groups:
        return None
    cues = []
    for group in groups:
        raw = group["result"]["segments"]
        if not isinstance(raw, list):
            return None
        for seg in recognizer._process_segments(raw, float(group["group_start_sec"])):
            cues.append(srt.Subtitle(
                index=len(cues) + 1, content=seg["text"],
                start=datetime.timedelta(seconds=seg["start"]),
                end=datetime.timedelta(seconds=seg["end"])))
    text = read_text(subtitle)
    if srt.compose(cues) == text:
        return text, []
    return None


class SceneCache:
    def __init__(self, job, number, pipeline):
        self.job = job
        self.number = number
        self.pipeline = pipeline
        self.root = job / "scenes-v1"
        self.root.mkdir(exist_ok=True)
        if not regular(self.root, directory=True):
            raise ValueError("unsafe cache directory")
        self.old = []
        if pipeline == "fidelity":
            for stage in job.iterdir():
                if not re.fullmatch(r"asr-[a-zA-Z0-9_-]{6}", stage.name):
                    continue
                tmp = stage / "tmp"
                worker = tmp / f"pass{number}_worker"
                if all(regular(p, directory=True) for p in (
                        stage, tmp, worker, worker / "scenes", worker / "scene_srts")):
                    self.old.append(worker)
        self.reused = self.fresh = self.imported = 0
        self.warned = False

    def report(self):
        print(f"\nWJA-RESUME {self.number} 已复用 {self.reused} 段"
              f"（含旧版 {self.imported} 段），新识别 {self.fresh} 段", flush=True)

    def warn(self, error):
        if not self.warned:
            print(f"\nWJA-RESUME {self.number} 无法保存断点，继续识别 "
                  f"({type(error).__name__})", flush=True)
            self.warned = True

    def wrap(self, original):
        def transcribe(asr, audio_path, output_srt_path, **kwargs):
            audio, output = Path(audio_path), Path(output_srt_path)
            match = re.search(r"_scene_([0-9]{4,9})$", audio.stem)
            if not match or output.stem != audio.stem:
                return original(asr, audio_path, output_srt_path, **kwargs)
            try:
                wav = audio_hash(audio)
                vad_input = kwargs.get("vad_audio_path")
                vad_hash = audio_hash(Path(vad_input)) if vad_input else None
                key = digest([self.job.name, self.number, self.pipeline,
                              match[1], kwargs.get("task"), wav, vad_hash])
                path = self.root / f"p{self.number}-{match[1]}.json"
            except (OSError, ValueError, TypeError) as error:
                self.warn(error)
                return original(asr, audio_path, output_srt_path, **kwargs)

            cached = None
            try:
                cached = load(path, key)
            except (OSError, ValueError, TypeError, RecursionError):
                pass
            imported = False
            if cached is None and not vad_input:
                for worker in self.old:
                    try:
                        cached = legacy_fidelity(worker, audio, wav, asr)
                    except (OSError, ValueError, TypeError, LookupError, AttributeError,
                            ArithmeticError, RecursionError):
                        continue
                    if cached is not None:
                        imported = True
                        break
            if cached is not None:
                text, vad = cached
                output.parent.mkdir(parents=True, exist_ok=True)
                output.write_text(text, encoding="utf-8")
                # Balanced reads these immediately after every call. Do not
                # attach the last decoded scene's speech regions to this one.
                asr._last_vad_segments = vad
                asr._last_full_results = []
                asr._last_decode_stats = []
                self.reused += 1
                self.imported += int(imported)
                result = output
            else:
                result = original(asr, audio_path, output_srt_path, **kwargs)
                self.fresh += 1

            if (cached is None or imported) and not getattr(asr, "last_segmenter_error", None):
                try:
                    vad = asr.get_last_vad_segments() if hasattr(asr, "get_last_vad_segments") else []
                    store(path, key, read_text(output), vad)
                except (OSError, TypeError, ValueError) as error:
                    self.warn(error)
            self.report()
            return result
        return transcribe


def resume_worker(payload, result_file):
    # A module-level target is required for Python's multiprocessing "spawn".
    from whisperjav.ensemble.pass_worker import run_pass_worker

    pipeline = payload.pass_config.get("pipeline")
    if pipeline in ("fidelity", "balanced"):
        try:
            cache = SceneCache(Path(__file__).parent.parent, payload.pass_number, pipeline)
            if pipeline == "fidelity":
                from whisperjav.modules.whisper_pro_asr import WhisperProASR
                types = (WhisperProASR,)
            else:
                from whisperjav.modules.faster_whisper_pro_asr import FasterWhisperProASR
                from whisperjav.modules.asr_worker_proxy import RemoteFasterWhisperASR
                types = (FasterWhisperProASR, RemoteFasterWhisperASR)
            for cls in types:
                cls.transcribe_to_srt = cache.wrap(cls.transcribe_to_srt)
        except (ImportError, AttributeError, ValueError, OSError) as error:
            print(f"WJA-RESUME {payload.pass_number} 断点不可用，正常识别 "
                  f"({type(error).__name__})", flush=True)
    return run_pass_worker(payload, result_file)


if __name__ == "__main__":
    from whisperjav.main import main
    from whisperjav.ensemble import orchestrator

    orchestrator.run_pass_worker = resume_worker
    raise SystemExit(main())
