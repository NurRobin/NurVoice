//! whisper.cpp through whisper-rs, for ggml model files.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow};
use nurvoice_base::asr_proto::{Aborted, AsrParams, Caps, Engine, Raw, Segment};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperVadParams};

pub struct Whisper {
    ctx: WhisperContext,
    /// runs on a GPU (a GPU build asked to use it); else on the processor
    on_gpu: bool,
}

impl Whisper {
    pub fn load(model: &Path, use_gpu: bool) -> Result<Self> {
        let mut cp = WhisperContextParameters::default();
        cp.use_gpu(use_gpu).flash_attn(use_gpu);
        #[cfg(feature = "vulkan")]
        let device = cp.gpu_device;
        let ctx = WhisperContext::new_with_params(model, cp)
            .with_context(|| format!("loading whisper model {}", model.display()))?;
        let on_gpu = use_gpu && cfg!(any(feature = "cuda", feature = "vulkan"));
        #[cfg(feature = "vulkan")]
        if on_gpu {
            log_vulkan_devices(device);
        }
        Ok(Self { ctx, on_gpu })
    }
}

/// One line naming the Vulkan device Whisper runs on, and the others it saw
/// (ggml lists discrete cards before integrated ones). whisper.cpp says the
/// same only at a level the log filter drops.
#[cfg(feature = "vulkan")]
fn log_vulkan_devices(used: i32) {
    let devices = whisper_rs::vulkan::list_devices();
    let mb = |b: usize| b / (1024 * 1024);
    match devices.iter().find(|d| d.id == used) {
        Some(d) => log::info!("whisper on vulkan device {}: {} ({} MB, {} MB free)", d.id, d.name, mb(d.vram.total), mb(d.vram.free)),
        None => log::warn!("whisper: no vulkan device {used}, ggml found {}", devices.len()),
    }
    for d in devices.iter().filter(|d| d.id != used) {
        log::info!("vulkan device {} not used: {} ({} MB)", d.id, d.name, mb(d.vram.total));
    }
}

impl Engine for Whisper {
    fn caps(&self) -> Caps {
        // whisper.cpp slides its 30 s window over audio of any length
        Caps { language_select: true, prompt: true, beam: true, timestamps: true, translate: true, max_secs: None }
    }

    fn transcribe(&mut self, samples: &[f32], p: &AsrParams, abort: &AtomicBool) -> Result<Raw> {
        let strategy = if p.beam_size > 1 {
            SamplingStrategy::BeamSearch { beam_size: p.beam_size as i32, patience: -1.0 }
        } else {
            SamplingStrategy::Greedy { best_of: 1 }
        };
        let mut fp = FullParams::new(strategy);
        fp.set_n_threads(nurvoice_base::asr_proto::effective_threads(p.threads, self.on_gpu) as i32);
        fp.set_language(p.language.as_deref());
        fp.set_translate(false);
        fp.set_print_progress(false);
        fp.set_print_realtime(false);
        fp.set_print_special(false);
        fp.set_print_timestamps(false);
        fp.set_no_context(true);
        if let Some(prompt) = &p.initial_prompt {
            fp.set_initial_prompt(prompt);
        }
        if let Some(vad) = &p.vad_model {
            fp.set_vad_model_path(Some(vad));
            fp.set_vad_params(WhisperVadParams::new());
            fp.enable_vad(true);
        }

        // whisper-rs 0.16 set_abort_callback_safe passes a Box<Box<dyn FnMut>> to a
        // trampoline that reads it as the bare closure (UB, spurious aborts), so the
        // raw setters are used with a pointer to the flag. `abort` outlives `full()`.
        unsafe extern "C" fn check(user_data: *mut std::ffi::c_void) -> bool {
            unsafe { (*(user_data as *const AtomicBool)).load(Ordering::Relaxed) }
        }
        unsafe {
            fp.set_abort_callback(Some(check));
            fp.set_abort_callback_user_data(abort as *const AtomicBool as *mut std::ffi::c_void);
        }

        let mut state = self.ctx.create_state().map_err(|e| anyhow!("create_state: {e}"))?;
        let res = state.full(fp, samples);
        if abort.load(Ordering::Relaxed) {
            return Err(Aborted.into());
        }
        res.map_err(|e| anyhow!("whisper full: {e}"))?;

        let mut segments = Vec::new();
        for seg in state.as_iter() {
            let text = seg.to_str_lossy().map_err(|e| anyhow!("segment text: {e}"))?;
            segments.push(Segment {
                // whisper timestamps are centiseconds
                start_ms: seg.start_timestamp() * 10,
                end_ms: seg.end_timestamp() * 10,
                text: text.trim().to_string(),
                speaker: None,
            });
        }
        let text = segments.iter().map(|s| s.text.as_str()).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
        Ok(Raw { text, segments })
    }
}
