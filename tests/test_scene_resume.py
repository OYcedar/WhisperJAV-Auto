"""Run with the WhisperJAV environment's Python. No model or API is used."""
import contextlib
import importlib.util
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

source = Path(__file__).resolve().parents[1] / "src" / "scene_resume.py"
spec = importlib.util.spec_from_file_location("scene_resume", source)
resume = importlib.util.module_from_spec(spec)
spec.loader.exec_module(resume)

CUE = "1\n00:00:00,000 --> 00:00:01,000\nTest\n\n"


class Recognizer:
    def __init__(self):
        self.calls = 0
        self._last_vad_segments = []
        self.text = CUE

    def recognize(self, audio, output, **kwargs):
        self.calls += 1
        self._last_vad_segments = [{"start_sec": 0, "end_sec": 1}]
        output.write_text(self.text, encoding="utf-8")
        return output

    def get_last_vad_segments(self):
        return self._last_vad_segments

    def _process_segments(self, segments, offset):
        return segments


class ResumeTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.job = Path(folder.name) / "wj-test"
        self.job.mkdir()
        self.audio = self.job / "input_scene_0000.wav"
        self.audio.write_bytes(b"sample")
        self.output = self.audio.with_suffix(".srt")
        self.record = self.job / "scenes-v1/p1-0000.json"
        self.asr = Recognizer()
        self.enterContext(contextlib.redirect_stdout(io.StringIO()))

    def transcribe(self, number=1, pipeline="fidelity", **kwargs):
        cache = resume.SceneCache(self.job, number, pipeline)
        run = cache.wrap(Recognizer.recognize)
        self.output.unlink(missing_ok=True)
        self.assertEqual(run(self.asr, self.audio, self.output, **kwargs), self.output)
        self.assertEqual(self.output.read_text(encoding="utf-8"), self.asr.text)
        return cache

    def test_restart_both_passes_with_vad(self):
        for number, pipeline in [(1, "fidelity"), (2, "balanced")]:
            self.assertEqual(self.transcribe(number, pipeline).fresh, 1)
            self.asr._last_vad_segments = []
            self.assertEqual(self.transcribe(number, pipeline).reused, 1)
            self.assertEqual(self.asr.get_last_vad_segments(), [{"start_sec": 0, "end_sec": 1}])
        self.assertEqual(self.asr.calls, 2)

    def test_changed_audio_task_or_vad_is_not_reused(self):
        self.transcribe()
        self.audio.write_bytes(b"changed")
        self.transcribe()
        self.transcribe(task="translate")
        vad = self.job / "vad.wav"
        vad.write_bytes(b"first")
        self.transcribe(task="translate", vad_audio_path=vad)
        vad.write_bytes(b"other")
        self.transcribe(task="translate", vad_audio_path=vad)
        self.assertEqual(self.asr.calls, 5)

    def test_corruption_or_failed_atomic_commit_forces_recompute(self):
        self.transcribe()
        self.record.write_text("{", encoding="utf-8")
        self.transcribe()
        item = json.loads(self.record.read_text(encoding="utf-8"))
        item[1][1] = "other"
        self.record.write_text(json.dumps(item), encoding="utf-8")
        self.transcribe()
        self.record.unlink()
        with patch.object(resume.os, "replace", side_effect=OSError("interrupted")):
            self.assertTrue(self.transcribe().warned)
        self.assertFalse(list(self.record.parent.iterdir()))
        self.transcribe()
        self.assertEqual(self.asr.calls, 5)

    def test_empty_accepted_only_after_success(self):
        self.asr.text = ""
        self.asr.last_segmenter_error = "failed"
        self.transcribe()
        self.assertFalse(self.record.exists())
        self.asr.last_segmenter_error = None
        self.transcribe()
        self.assertEqual(self.transcribe().reused, 1)
        self.assertEqual(self.asr.calls, 2)

    def test_legacy_needs_matching_audio_report_and_filtered_text(self):
        old = self.job / "asr-AbcD12/tmp/pass1_worker"
        for name in ["scenes", "scene_srts"]:
            (old / name).mkdir(parents=True)
        wav = old / "scenes" / self.audio.name
        wav.write_bytes(self.audio.read_bytes())
        srt = old / "scene_srts" / self.output.name
        srt.write_text(CUE, encoding="utf-8")
        report = srt.with_suffix(".transcribe.json")
        self.assertEqual(self.transcribe().imported, 0)
        self.record.unlink()
        report.write_text(json.dumps([{"group_start_sec": 0, "result": {
            "segments": [{"start": 0, "end": 1, "text": "Test"}]}}]), encoding="utf-8")
        self.assertEqual(self.transcribe().imported, 1)
        self.assertEqual(self.transcribe().reused, 1)
        self.record.unlink()
        srt.write_text("", encoding="utf-8")
        self.assertEqual(self.transcribe().imported, 0)
        self.record.unlink()
        srt.write_text(CUE, encoding="utf-8")
        wav.write_bytes(b"another scene")
        self.assertEqual(self.transcribe().imported, 0)
        self.assertTrue(report.is_file())


if __name__ == "__main__":
    unittest.main()
