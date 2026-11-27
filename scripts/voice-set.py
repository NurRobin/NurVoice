"""Synthesizes the voice test set in tests/voice with Kokoro-82M (kokoro-onnx); see tests/voice/SOURCE.txt."""
import json, pathlib, subprocess, sys, tempfile
import soundfile as sf
from kokoro_onnx import Kokoro

models, out = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
SENTENCES = [
    ("af_heart", "Tomorrow we need to compare the shipping costs for the garden furniture and pick one of the three offers."),
    ("am_michael", "Could you check whether the backup server is still running? I think the health check reports a timeout."),
    ("bf_emma", "We should put the new search behind a feature flag and roll it out to everyone next week."),
    ("am_michael", "Remind me to shut down the computer tonight, but only after all the backups have finished."),
    ("af_heart", "Okay, the main problem is that the connection drops, and then the client does not reconnect cleanly."),
    ("bm_george", "The second screen of the onboarding is basically empty, so we have to fill it before the release."),
    ("bf_emma", "After lunch I want to write a short summary of the workshop and send the action items to the team."),
    ("bm_george", "The new release is almost ready, but the build pipeline is still red because one unit test keeps failing."),
    ("af_heart", "Please move the dentist appointment from Tuesday to Thursday morning and let me know if that works."),
    ("am_michael", "Let us deploy the update tonight, but please keep a rollback plan in case the database migration fails."),
]
k = Kokoro(str(models / "kokoro-v1.0.onnx"), str(models / "voices-v1.0.bin"))
(out / "wav").mkdir(parents=True, exist_ok=True)
with tempfile.TemporaryDirectory() as tmp:
    for i, (voice, text) in enumerate(SENTENCES):
        samples, rate = k.create(text, voice=voice, speed=1.0, lang="en-us" if voice[0] == "a" else "en-gb")
        raw = pathlib.Path(tmp) / f"s{i:02}.wav"
        sf.write(raw, samples, rate)
        dst = out / "wav" / f"s{i:02}.wav"
        flt = ("silenceremove=start_periods=1:start_threshold=-50dB,areverse,"
               "silenceremove=start_periods=1:start_threshold=-50dB,areverse,"
               "adelay=300:all=1,apad=pad_dur=0.4")
        subprocess.run(["ffmpeg", "-loglevel", "error", "-y", "-i", str(raw), "-af", flt,
                        "-ar", "16000", "-ac", "1", "-sample_fmt", "s16", "-bitexact", str(dst)], check=True)
        print(dst.name, voice, round(sf.info(dst).duration, 2))
(out / "sentences.json").write_text(json.dumps([t for _, t in SENTENCES], ensure_ascii=False, indent=1) + "\n")
