"""Builds the synthetic conversation set for the diarization measurement.

  dialog-set.py <tts-dir> <out-dir> [spec.json]

spec.json defaults to tests/voice/dialogs.json. <tts-dir> holds kokoro/ (kokoro-v1.0.onnx,
voices-v1.0.bin) and piper/ (<voice>.onnx with <voice>.onnx.json); tests/voice/SOURCE.txt
says where they come from. Writes into <out-dir>: clips/ (one trimmed 16 kHz clip per voice and
sentence, reused on the next run), <id>.wav (16 kHz mono s16), <id>.rttm (reference) and
manifest.json. Everything is seeded: the same spec gives the same conversations.

Per language and speaker count (2 to 5) there is one conversation without and one with overlap.
Both have the same turns in the same order; the overlap variant starts a share of the turns
before the previous one ends. The reference marks speech per clip by energy (10 ms frames,
pauses under 0.3 s bridged), so pauses inside a sentence are not counted as speech.
"""
import json, pathlib, random, subprocess, sys, tempfile
import numpy as np
import soundfile as sf

SR = 16000
tts_dir, out = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
spec_path = pathlib.Path(sys.argv[3]) if len(sys.argv) > 3 else pathlib.Path(__file__).resolve().parent.parent / "tests/voice/dialogs.json"
spec = json.loads(spec_path.read_text())
(out / "clips").mkdir(parents=True, exist_ok=True)

_engines = {}


def synth(voice, text):
    """Raw TTS samples and their rate."""
    if voice["tts"] == "kokoro":
        if "kokoro" not in _engines:
            from kokoro_onnx import Kokoro
            _engines["kokoro"] = Kokoro(str(tts_dir / "kokoro/kokoro-v1.0.onnx"), str(tts_dir / "kokoro/voices-v1.0.bin"))
        return _engines["kokoro"].create(text, voice=voice["voice"], speed=1.0, lang=voice["lang"])
    key = "piper:" + voice["voice"]
    if key not in _engines:
        from piper import PiperVoice
        _engines[key] = PiperVoice.load(str(tts_dir / "piper" / (voice["voice"] + ".onnx")))
    from piper import SynthesisConfig
    v = _engines[key]
    chunks = list(v.synthesize(text, SynthesisConfig(speaker_id=voice.get("speaker_id"))))
    return np.concatenate([c.audio_float_array for c in chunks]), chunks[0].sample_rate


def clip(lang, vi, si):
    """One sentence by one voice: silence trimmed, 16 kHz float."""
    dst = out / "clips" / f"{lang}-v{vi}-s{si:02}.wav"
    if not dst.exists():
        samples, rate = synth(spec["voices"][lang][vi], spec["sentences"][lang][si])
        with tempfile.TemporaryDirectory() as tmp:
            raw = pathlib.Path(tmp) / "raw.wav"
            sf.write(raw, samples, rate)
            flt = ("silenceremove=start_periods=1:start_threshold=-50dB,areverse,"
                   "silenceremove=start_periods=1:start_threshold=-50dB,areverse")
            subprocess.run(["ffmpeg", "-loglevel", "error", "-y", "-i", str(raw), "-af", flt,
                            "-ar", str(SR), "-ac", "1", "-c:a", "pcm_f32le", "-bitexact", str(dst)], check=True)
    x, _ = sf.read(dst, dtype="float32")
    return x


def speech_regions(x):
    """(start, end) in seconds where the clip has speech: 10 ms frames above -45 dBFS,
    gaps under 0.3 s bridged, pieces under 0.1 s dropped."""
    hop = SR // 100
    n = len(x) // hop
    db = 10 * np.log10(np.array([np.mean(x[i * hop:(i + 1) * hop] ** 2) for i in range(n)]) + 1e-12)
    on = db > -45
    regions, start = [], None
    for i, v in enumerate(list(on) + [False]):
        if v and start is None:
            start = i
        elif not v and start is not None:
            regions.append([start, i])
            start = None
    merged = []
    for a, b in regions:
        if merged and a - merged[-1][1] < 30:
            merged[-1][1] = b
        else:
            merged.append([a, b])
    return [(a / 100, b / 100) for a, b in merged if b - a >= 10]


def turn_order(rng, k, per):
    """Every speaker `per` times, never twice in a row."""
    while True:
        seq = [s for s in range(k) for _ in range(per)]
        rng.shuffle(seq)
        if all(a != b for a, b in zip(seq, seq[1:])):
            return seq


manifest = []
for lang in ("de", "en"):
    n_sent = len(spec["sentences"][lang])
    for k in (2, 3, 4, 5):
        rng = random.Random(f"{spec['seed']}-{lang}-{k}")
        order = turn_order(rng, k, spec["turns_per_speaker"])
        first = rng.randrange(n_sent)
        gains = [10 ** (rng.uniform(*spec["speaker_gain_db"]) / 20) for _ in range(k)]
        gaps = [rng.uniform(*spec["gap_s"]) for _ in order]
        overlaps = [rng.random() < spec["overlap_share"] for _ in order]
        overlap_len = [rng.uniform(*spec["overlap_s"]) for _ in order]
        clips = []
        for i, spk in enumerate(order):
            x = clip(lang, spk, (first + i) % n_sent)
            rms = np.sqrt(np.mean(x ** 2)) + 1e-9
            clips.append(x / rms * 10 ** (-23 / 20) * gains[spk])
        for overlap in (False, True):
            cid = f"{lang}-{k}spk-{'overlap' if overlap else 'plain'}"
            t, starts = 0.5, []
            for i, x in enumerate(clips):
                if i > 0:
                    prev_len = len(clips[i - 1]) / SR
                    if overlap and overlaps[i]:
                        t = starts[-1] + prev_len - min(overlap_len[i], 0.5 * prev_len, 0.5 * len(x) / SR)
                    else:
                        t = starts[-1] + prev_len + gaps[i]
                starts.append(t)
            total = int((starts[-1] + len(clips[-1]) / SR + 0.5) * SR)
            mix = np.zeros(total, dtype=np.float64)
            rttm = []
            for i, (x, t0) in enumerate(zip(clips, starts)):
                a = int(round(t0 * SR))
                mix[a:a + len(x)] += x
                for s, e in speech_regions(x / gains[order[i]]):
                    rttm.append((t0 + s, e - s, f"{lang}{order[i]}"))
            noise = np.random.default_rng(spec["seed"] + k).normal(0, 10 ** (-65 / 20), total)
            mix = np.clip(mix + noise, -1, 1)
            sf.write(out / f"{cid}.wav", (mix * 32767).astype(np.int16), SR, subtype="PCM_16")
            rttm.sort()
            (out / f"{cid}.rttm").write_text("".join(
                f"SPEAKER {cid} 1 {s:.3f} {d:.3f} <NA> <NA> {spk} <NA> <NA>\n" for s, d, spk in rttm))
            ov = 0.0
            if overlap:
                ends = [t0 + len(x) / SR for x, t0 in zip(clips, starts)]
                ov = sum(max(0.0, ends[i - 1] - starts[i]) for i in range(1, len(starts)))
            manifest.append({"id": cid, "lang": lang, "speakers": k, "overlap": overlap, "turns": len(order),
                             "duration_s": round(total / SR, 2), "overlap_s": round(ov, 2),
                             "wav": f"{cid}.wav", "rttm": f"{cid}.rttm"})
            print(cid, len(order), "turns", round(total / SR, 1), "s", "overlap", round(ov, 1), "s")
(out / "manifest.json").write_text(json.dumps(manifest, indent=1) + "\n")
