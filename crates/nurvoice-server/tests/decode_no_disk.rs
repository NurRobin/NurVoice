//! An Ogg/Opus upload is decoded from memory: with `[processor]` the audio
//! must not reach the disk, not even for a moment.
#![cfg(feature = "opus")]

#[test]
fn an_ogg_opus_upload_is_decoded_without_a_temporary_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.opus");
    nurvoice_base::opusfile::write(&path, &vec![0.1; 32_000]).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    // a temporary directory that cannot be written to: a decoder that
    // staged the upload there fails
    let nowhere = dir.path().join("no-such-dir");
    // SAFETY: this test binary has one test, so no other thread reads the environment
    unsafe { std::env::set_var("TMPDIR", &nowhere) };
    let samples = nurvoice_server::decode::to_16k_mono(&bytes, None).unwrap();
    assert_eq!(samples.len(), 32_000);
    assert!(!nowhere.exists());
}
