//! The top-level keys of `config.toml`. The daemon reads the file strictly
//! (an unknown key is an error, see `nurvoiced::config`), and the app edits
//! the same file, so both must agree on what may be in it.
//!
//! `nurvoiced` has a test that this list is exactly what its reader accepts;
//! the app's settings check every key they write against it.

/// What the daemon acts on (`nurvoiced::config::Config`), without the old
/// spellings it still reads (`note_now_max_secs`, `min_short_ms`).
pub const DAEMON: &[&str] = &[
    "model", "engine", "vad_model", "speaker_model", "use_gpu", "vulkan", "onnx_gpu", "language", "ui_language", "beam_size", "threads",
    "unload_after_secs", "gpu_wait", "gpu_idle_threshold_pct", "gpu_idle_minutes", "gpu_min_free_vram_mb", "gpu_poll_secs",
    "memo_now_max_secs", "min_snippet_ms", "notify", "sounds", "sound_volume", "overlay", "tray", "reduce_motion", "mic", "mic_gain_db",
    "mic_denoise", "hotkey_snippet", "hotkey_memo", "hotkey_meeting", "meeting_sink", "my_name", "meeting_echo_cancel", "snippet_paste",
    "memo_clipboard", "paste_keys", "keyboards", "keyboards_when_locked", "replacements", "vocabulary", "ai", "vault", "snippet_audio_days", "vault_dir",
    "vault_audio", "node",
];

/// What only the app reads and writes (first-run assistant, update check,
/// one-time hints). The daemon accepts them and does nothing with them.
pub const APP: &[&str] = &[
    "setup_done",
    "update_check",
    "update_auto",
    "update_channel",
    "update_url",
    "meeting_consent_seen",
    "gesture_demo_seen",
    "vulkan_auto_tested",
];

/// Keys that were removed; the daemon still reads them, ignores them and
/// logs a warning. Nothing writes them any more.
pub const REMOVED: &[&str] = &["dbus"];

/// The same inside `[node]` (Wake-on-LAN, `[[node.wake_on_lan]]`, was removed).
pub const REMOVED_NODE: &[&str] = &["wake_on_lan"];

/// Whether `key` is one the daemon's reader accepts at the top level.
pub fn known(key: &str) -> bool {
    DAEMON.contains(&key) || APP.contains(&key) || REMOVED.contains(&key)
}
