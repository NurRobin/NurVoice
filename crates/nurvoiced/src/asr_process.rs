//! Parent side of the transcription child process (`nurvoice-asr`, next to the
//! nurvoiced binary; protocol in nurvoice_base::asr_proto). Dropping a whisper
//! context does not release the CUDA context, which keeps a few hundred MB of
//! VRAM until the process exits; ending the child after the idle timeout frees
//! all of it. It also keeps an engine crash away from the keyboard grab.

use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use nurvoice_base::asr_proto::{
    Aborted, AsrParams, Caps, Request, Response, Transcript, read_msg, transcript_from, write_msg, write_samples,
};
use nurvoice_base::i18n::trf;
use nurvoice_gpu::OwnLoad;

/// Overrides the child binary (tests use a stub without model and GPU).
pub const BIN_ENV: &str = "NURVOICE_ASR_BIN";

/// Forces one build of the child for every model ("cpu", "cuda", "vulkan"),
/// e.g. a run on the processor on a machine with an NVIDIA card.
pub const VARIANT_ENV: &str = "NURVOICE_ASR_VARIANT";

/// Build of the transcription child, installed next to nurvoiced as
/// `nurvoice-asr-<name>` (scripts/build-asr.sh). The daemon links none of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Variant {
    /// Whisper and the ONNX models on the processor; needs no GPU library.
    Cpu,
    /// NVIDIA: whisper.cpp and ONNX Runtime with CUDA.
    Cuda,
    /// Any card with a Vulkan driver (AMD, Intel, NVIDIA without the CUDA
    /// build): whisper.cpp through Vulkan, the ONNX models on the processor.
    Vulkan,
}

impl Variant {
    pub const ALL: [Variant; 3] = [Variant::Cpu, Variant::Cuda, Variant::Vulkan];

    pub fn name(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Cuda => "cuda",
            Self::Vulkan => "vulkan",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.name().eq_ignore_ascii_case(s.trim()))
    }

    pub fn file_name(self) -> String {
        format!("nurvoice-asr-{}{}", self.name(), std::env::consts::EXE_SUFFIX)
    }
}

/// Which build of the child a [`ChildSpec`] asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Accel {
    /// cuda when the NVIDIA driver is there, else cpu.
    #[default]
    Auto,
    /// Like `Auto`, but vulkan before cpu: Vulkan was switched on after its
    /// self-test passed.
    Vulkan,
    /// Exactly this build, without falling back (the self-test).
    Only(Variant),
}

/// The builds to try, best first. `None` stands for the plain `nurvoice-asr`
/// of older installs and development builds, whatever it was built with.
pub fn candidates(accel: Accel, use_gpu: bool, nvidia: bool) -> Vec<Option<Variant>> {
    let list = match accel {
        Accel::Only(v) => return vec![Some(v)],
        _ if !use_gpu => vec![Variant::Cpu],
        // without the CUDA build (the Windows setup ships Vulkan only) the
        // switched-on Vulkan build serves an NVIDIA card too
        _ if nvidia && accel == Accel::Vulkan => vec![Variant::Cuda, Variant::Vulkan, Variant::Cpu],
        _ if nvidia => vec![Variant::Cuda, Variant::Cpu],
        Accel::Vulkan => vec![Variant::Vulkan, Variant::Cpu],
        Accel::Auto => vec![Variant::Cpu],
    };
    list.into_iter().map(Some).chain([None]).collect()
}

/// Whether the child may use the graphics card. Whisper does whenever
/// `use_gpu` allows it; the ONNX models (Parakeet, Canary, Cohere) only with
/// `onnx_gpu`, which the settings set after the self-test found the card
/// faster than the processor (Parakeet on an RTX 3070 Ti: 426 ms with CUDA,
/// 171 ms on the processor). A self-test of a GPU build always does.
pub fn gpu_wanted(use_gpu: bool, onnx_gpu: bool, accel: Accel, whisper: bool) -> bool {
    use_gpu && (whisper || onnx_gpu || matches!(accel, Accel::Only(v) if v != Variant::Cpu))
}

/// The first of `candidates` that exists in `dir`, with its variant.
pub fn pick_child(
    dir: &Path,
    candidates: &[Option<Variant>],
    exists: impl Fn(&Path) -> bool,
) -> Result<(PathBuf, Option<Variant>)> {
    let path = |v: &Option<Variant>| {
        dir.join(v.map_or_else(|| format!("nurvoice-asr{}", std::env::consts::EXE_SUFFIX), Variant::file_name))
    };
    candidates.iter().map(|v| (path(v), *v)).find(|(p, _)| exists(p)).ok_or_else(|| {
        let names: Vec<String> = candidates.iter().map(|v| path(v).file_name().unwrap().to_string_lossy().into_owned()).collect();
        anyhow!("no transcription program in {} (looked for {})", dir.display(), names.join(", "))
    })
}

/// The builds of the child installed next to the running daemon.
pub fn installed_variants() -> Vec<Variant> {
    let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) else { return vec![] };
    Variant::ALL.into_iter().filter(|v| dir.join(v.file_name()).exists()).collect()
}

type Pipe = Arc<Mutex<Option<BufWriter<ChildStdin>>>>;

/// What the child loads; one process serves one model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildSpec {
    pub model: PathBuf,
    /// Engine name from the config; `None`: the child derives it from the model path.
    pub engine: Option<String>,
    pub use_gpu: bool,
    pub accel: Accel,
    /// An ONNX model may run on the graphics card ([`gpu_wanted`]).
    pub onnx_gpu: bool,
}

impl ChildSpec {
    /// Whether this child runs on the graphics card ([`gpu_wanted`]).
    pub fn on_gpu(&self) -> bool {
        self.use_gpu && gpu_wanted(self.use_gpu, self.onnx_gpu, self.accel, self.whisper())
    }

    fn whisper(&self) -> bool {
        let (catalog, _) = nurvoice_models::Catalog::load();
        self.is_whisper(&catalog, &nurvoice_models::models_dir())
    }

    /// Name stored with each transcript version: the file stem of a model
    /// file, the directory name (the catalog id) of an ONNX model.
    pub fn model_name(&self) -> String {
        self.model.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
    }

    /// Languages the model transcribes; `None` when its engine is not known.
    pub fn languages(&self) -> Option<Vec<&'static str>> {
        let engine = match self.engine.as_deref().map(str::trim).filter(|e| !e.is_empty()) {
            Some(name) => nurvoice_models::Engine::from_name(name),
            None => {
                let (catalog, _) = nurvoice_models::Catalog::load();
                nurvoice_models::engine_of(&catalog, &nurvoice_models::models_dir(), &self.model)?
            }
        };
        engine.languages()
    }

    /// `params` with a language this model cannot transcribe replaced by
    /// detection, so a system language outside the model's list never fails a job.
    pub fn fit_language(&self, params: &AsrParams) -> AsrParams {
        let Some(lang) = params.language.as_deref() else { return params.clone() };
        let language = nurvoice_base::lang::effective(Some(lang), None, self.languages().as_deref());
        if language.is_none() {
            log::info!("model {} cannot transcribe {lang:?}, detecting the language instead", self.model_name());
        }
        AsrParams { language, ..params.clone() }
    }

    /// The child for a model the user picked: a catalog id or a path in the
    /// model directory (`in_folder`). A catalog model brings its engine, so a fixed `engine`
    /// in the config does not apply to it.
    pub fn for_model(
        catalog: &nurvoice_models::Catalog,
        models_dir: &Path,
        model: &str,
        engine: Option<&str>,
        use_gpu: bool,
        accel: Accel,
    ) -> Result<Self, String> {
        let explicit = engine.map(str::trim).filter(|e| !e.is_empty()).map(str::to_string);
        if let Some(m) = catalog.get(model) {
            if m.role != nurvoice_models::Role::Asr || !m.engine.daemon_supports() {
                return Err(trf("model {model} cannot transcribe.", &[("model", &model)]));
            }
            if nurvoice_models::state(m, models_dir) != nurvoice_models::State::Installed {
                return Err(trf("model {model} is not (fully) downloaded.", &[("model", &model)]));
            }
            let engine = explicit.or_else(|| Some(m.engine.name().to_string()));
            return Ok(Self { model: m.path_in(models_dir), engine, use_gpu, accel, onnx_gpu: false });
        }
        let path = PathBuf::from(model);
        if !path.is_absolute() || !path.exists() {
            return Err(trf("model {model} is neither in the catalog nor a path.", &[("model", &model)]));
        }
        // whisper.cpp and ONNX Runtime parse what they are given: a request
        // must not point them at a file anywhere on the disk
        if !in_folder(&path, models_dir) {
            return Err(trf("model {model} is not in the model folder.", &[("model", &model)]));
        }
        let engine = explicit.or_else(|| nurvoice_models::engine_of(catalog, models_dir, &path).map(|e| e.name().to_string()));
        Ok(Self { model: path, engine, use_gpu, accel, onnx_gpu: false })
    }

    /// Whether the model runs on whisper.cpp (the engine the Vulkan build accelerates).
    pub fn is_whisper(&self, catalog: &nurvoice_models::Catalog, models_dir: &Path) -> bool {
        match self.engine.as_deref().map(str::trim).filter(|e| !e.is_empty()) {
            Some(e) => nurvoice_models::Engine::from_name(e) == nurvoice_models::Engine::Whisper,
            None => match nurvoice_models::engine_of(catalog, models_dir, &self.model) {
                Some(e) => e == nurvoice_models::Engine::Whisper,
                // a single file of an old config is a ggml file
                None => self.model.is_file(),
            },
        }
    }
}

/// Lets the control loop stop a long transcription so a dictation gets the GPU.
/// The worker brackets each long job with `begin`/`end`; a request during the
/// job (also while the model still loads) makes it end with [`Aborted`].
#[derive(Clone, Default)]
pub struct AbortSignal(Arc<Mutex<AbortState>>);

#[derive(Default)]
struct AbortState {
    active: bool,
    requested: bool,
    cancelled: bool,
    /// Set once the job's Transcribe is fully written, so Abort always follows it.
    pipe: Option<Pipe>,
}

impl AbortSignal {
    /// Returns whether a long job was running.
    pub fn request(&self) -> bool {
        self.stop(false)
    }

    /// The caller left: unlike yielding to a dictation, this is final.
    pub(crate) fn cancel(&self) -> bool {
        self.stop(true)
    }

    fn stop(&self, cancelled: bool) -> bool {
        let mut s = self.0.lock().unwrap();
        if !s.active {
            return false;
        }
        s.requested = true;
        s.cancelled |= cancelled;
        if let Some(p) = &s.pipe {
            send_abort(p);
        }
        true
    }

    pub fn begin(&self) {
        *self.0.lock().unwrap() = AbortState { active: true, ..Default::default() };
    }

    pub fn end(&self) {
        *self.0.lock().unwrap() = AbortState::default();
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.0.lock().unwrap().cancelled
    }

    pub(crate) fn requested(&self) -> bool {
        self.0.lock().unwrap().requested
    }

    fn attach(&self, pipe: &Pipe) {
        let mut s = self.0.lock().unwrap();
        if !s.active {
            return;
        }
        if s.requested {
            send_abort(pipe);
        }
        s.pipe = Some(pipe.clone());
    }

    fn detach(&self) {
        self.0.lock().unwrap().pipe = None;
    }
}

fn send_abort(pipe: &Pipe) {
    if let Some(w) = pipe.lock().unwrap().as_mut() {
        // a dead child answers nothing anyway; the reader sees EOF
        let _ = write_msg(w, &Request::Abort).and_then(|_| Ok(w.flush()?));
    }
}

/// Handle on the running child; dropping it ends the child.
pub struct AsrProcess {
    child: Child,
    stdin: Pipe,
    stdout: BufReader<ChildStdout>,
    caps: Option<Caps>,
    /// Where its work on the graphics card is noted; `None` on the processor.
    own: Option<OwnLoad>,
}

/// `CREATE_NO_WINDOW` from the Windows API.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The child's stderr (whisper.cpp and engine messages): inherited where a
/// journal collects it, its own log file elsewhere.
fn child_stderr() -> Stdio {
    let Some(dir) = nurvoice_base::paths::log_dir() else { return Stdio::inherit() };
    match nurvoice_platform::logfile::open(&dir, "nurvoice-asr.log") {
        Ok(f) => f.into(),
        Err(e) => {
            log::warn!("log file for nurvoice-asr: {e}");
            Stdio::null()
        }
    }
}

/// Whether `path` lies in `dir`, with `..` and links in the folders above it
/// resolved. The last part may be a link: who can put one into the model
/// folder can put a file there as well.
pub fn in_folder(path: &Path, dir: &Path) -> bool {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else { return false };
    match (parent.canonicalize(), dir.canonicalize()) {
        (Ok(parent), Ok(dir)) => parent.join(name).starts_with(&dir),
        _ => false,
    }
}

impl AsrProcess {
    /// `NURVOICE_ASR_BIN`, else the build of `nurvoice-asr` next to the
    /// running binary that fits `spec` and this machine ([`candidates`]);
    /// `NURVOICE_ASR_VARIANT` forces one unless the spec names one itself.
    pub fn child_path(spec: &ChildSpec) -> Result<PathBuf> {
        if let Some(p) = std::env::var_os(BIN_ENV).filter(|p| !p.is_empty()) {
            return Ok(p.into());
        }
        let exe = std::env::current_exe()?;
        let dir = exe.parent().ok_or_else(|| anyhow!("{} has no folder", exe.display()))?;
        let mut accel = spec.accel;
        if !matches!(accel, Accel::Only(_))
            && let Some(v) = std::env::var(VARIANT_ENV).ok().filter(|v| !v.trim().is_empty())
        {
            accel = Accel::Only(Variant::parse(&v).ok_or_else(|| anyhow!("{VARIANT_ENV}={v}: expected cpu, cuda or vulkan"))?);
        }
        let (path, variant) = pick_child(dir, &candidates(accel, spec.on_gpu(), nurvoice_platform::nvidia_driver()), |p| p.exists())?;
        log::debug!("transcription program {} ({})", path.display(), variant.map_or("plain build", Variant::name));
        Ok(path)
    }

    pub fn spawn(spec: &ChildSpec) -> Result<Self> {
        Self::spawn_for(spec, false)
    }

    pub fn spawn_for(spec: &ChildSpec, background: bool) -> Result<Self> {
        Self::spawn_child(&Self::child_path(spec)?, spec, background)
    }

    pub fn spawn_at(exe: &Path, spec: &ChildSpec) -> Result<Self> {
        Self::spawn_child(exe, spec, false)
    }

    fn spawn_child(exe: &Path, spec: &ChildSpec, background: bool) -> Result<Self> {
        let mut cmd = Command::new(exe);
        cmd.env(nurvoice_base::asr_proto::BACKGROUND_ENV, if background { "1" } else { "0" });
        cmd.arg("--model").arg(&spec.model);
        if let Some(e) = spec.engine.as_deref().filter(|e| !e.trim().is_empty()) {
            cmd.arg("--engine").arg(e);
        }
        let on_gpu = spec.on_gpu();
        if !on_gpu {
            cmd.arg("--cpu");
        } else if matches!(spec.accel, Accel::Only(v) if v != Variant::Cpu) && !spec.whisper() {
            // the self-test of an ONNX model times the card; a provider that
            // cannot load must not hand it the processor's time
            cmd.arg("--require-gpu");
        }
        // the daemon has no console on Windows: no window for the child either
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut cmd, CREATE_NO_WINDOW);
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(child_stderr())
            .spawn()
            .with_context(|| format!("spawn {}", exe.display()))?;
        let stdin = Arc::new(Mutex::new(Some(BufWriter::new(child.stdin.take().unwrap()))));
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let own = (on_gpu && !nurvoice_gpu::cpu_only(exe)).then(OwnLoad::shared);
        Ok(Self { child, stdin, stdout, caps: None, own })
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// What the loaded engine supports; known after `preload`.
    pub fn caps(&self) -> Option<Caps> {
        self.caps
    }

    fn write(&mut self, req: &Request, samples: &[f32]) -> Result<()> {
        let mut guard = self.stdin.lock().unwrap();
        let w = guard.as_mut().ok_or_else(|| anyhow!("worker closed"))?;
        write_msg(w, req)?;
        write_samples(w, samples)?;
        w.flush()?;
        Ok(())
    }

    fn read(&mut self) -> Result<Response> {
        read_msg(&mut self.stdout)?.ok_or_else(|| anyhow!("asr worker exited"))
    }

    /// Loads the model; returns the load time if this call loaded it.
    pub fn preload(&mut self) -> Result<Option<Duration>> {
        let _run = self.own.as_ref().map(OwnLoad::begin);
        self.write(&Request::Preload, &[])?;
        match self.read()? {
            Response::Loaded { load_ms, caps } => {
                self.caps = Some(caps);
                Ok((load_ms > 0).then(|| Duration::from_millis(load_ms)))
            }
            Response::Error(e) => bail!(e),
            r => bail!("unexpected response {r:?}"),
        }
    }

    /// `abort`: the job may be stopped through this signal (long jobs only).
    pub fn transcribe(&mut self, samples: &[f32], params: &AsrParams, abort: Option<&AbortSignal>) -> Result<Transcript> {
        if abort.is_some_and(|a| a.requested()) {
            return Err(Aborted.into());
        }
        let _run = self.own.as_ref().map(OwnLoad::begin);
        self.write(&Request::Transcribe { params: params.clone(), n_samples: samples.len() }, samples)?;
        if let Some(a) = abort {
            a.attach(&self.stdin);
        }
        let resp = self.read();
        if let Some(a) = abort {
            a.detach();
        }
        transcript_from(resp?)
    }
}

impl Drop for AsrProcess {
    fn drop(&mut self) {
        self.stdin.lock().unwrap().take(); // EOF: child exits on its own
        for _ in 0..50 {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_language_the_model_cannot_do_becomes_detection() {
        let spec = |engine: &str| ChildSpec { model: PathBuf::from("/nirgends"), engine: Some(engine.into()), use_gpu: false, accel: Accel::Auto, onnx_gpu: false };
        let p = |l: Option<&str>| AsrParams { language: l.map(str::to_string), ..AsrParams::default() };
        assert_eq!(spec("whisper").fit_language(&p(Some("ja"))).language.as_deref(), Some("ja"));
        assert_eq!(spec("parakeet").fit_language(&p(Some("ja"))).language, None);
        assert_eq!(spec("cohere").fit_language(&p(Some("de"))).language.as_deref(), Some("de"));
        assert_eq!(spec("cohere").fit_language(&p(Some("sv"))).language, None);
        assert_eq!(spec("cohere").fit_language(&p(None)).language, None);
        // an engine without a list passes the language on
        assert_eq!(spec("zukunft").fit_language(&p(Some("sv"))).language.as_deref(), Some("sv"));
    }

    #[test]
    fn model_picked_by_catalog_id_or_path() {
        let d = std::env::temp_dir().join(format!("nv-childspec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let mut catalog = nurvoice_models::Catalog::builtin();
        // a tiny parakeet so "installed" holds without the real files
        let p = catalog.models.iter_mut().find(|m| m.id == "parakeet-v3-int8").unwrap();
        for f in &mut p.files {
            f.size = 1;
        }
        let pick = |m: &str, e: Option<&str>| ChildSpec::for_model(&catalog, &d, m, e, false, Accel::Auto);

        assert!(pick("parakeet-v3-int8", None).unwrap_err().contains("not (fully) downloaded"));
        std::fs::create_dir_all(d.join("parakeet-v3-int8")).unwrap();
        for f in ["encoder-model.int8.onnx", "decoder_joint-model.int8.onnx", "nemo128.onnx", "vocab.txt"] {
            std::fs::write(d.join("parakeet-v3-int8").join(f), b"x").unwrap();
        }
        let s = pick("parakeet-v3-int8", None).unwrap();
        assert_eq!(
            s,
            ChildSpec { model: d.join("parakeet-v3-int8"), engine: Some("parakeet".into()), use_gpu: false, accel: Accel::Auto, onnx_gpu: false }
        );
        assert!(!s.is_whisper(&catalog, &d));
        assert_eq!(s.model_name(), "parakeet-v3-int8");
        assert_eq!(pick("parakeet-v3-int8", Some("canary")).unwrap().engine.as_deref(), Some("canary"));

        assert!(pick("silero-vad", None).unwrap_err().contains("cannot transcribe"));
        assert!(pick("gibtsnicht", None).unwrap_err().contains("neither in the catalog"));
        let own = d.join("ggml-eigen.bin");
        std::fs::write(&own, b"x").unwrap();
        let s = pick(own.to_str().unwrap(), None).unwrap();
        assert_eq!((s.engine.as_deref(), s.model_name().as_str()), (Some("whisper"), "ggml-eigen"));
        assert!(s.is_whisper(&catalog, &d));
        // a file elsewhere on the disk is no model, however it is spelled
        let outside = std::env::temp_dir().join(format!("nv-childspec-outside-{}.bin", std::process::id()));
        std::fs::write(&outside, b"x").unwrap();
        assert!(pick(outside.to_str().unwrap(), None).unwrap_err().contains("not in the model folder"));
        let dotted = d.join("..").join(outside.file_name().unwrap());
        assert!(pick(dotted.to_str().unwrap(), None).unwrap_err().contains("not in the model folder"));
        std::fs::remove_file(outside).unwrap();
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn the_child_build_follows_driver_and_setting() {
        use Variant::*;
        let c = |accel, use_gpu, nvidia| candidates(accel, use_gpu, nvidia);
        assert_eq!(c(Accel::Auto, true, true), vec![Some(Cuda), Some(Cpu), None], "NVIDIA: cuda");
        assert_eq!(c(Accel::Auto, true, false), vec![Some(Cpu), None], "no NVIDIA: cpu");
        assert_eq!(c(Accel::Vulkan, true, false), vec![Some(Vulkan), Some(Cpu), None], "Vulkan switched on");
        assert_eq!(c(Accel::Vulkan, true, true), vec![Some(Cuda), Some(Vulkan), Some(Cpu), None], "NVIDIA: CUDA first, Vulkan without it");
        assert_eq!(c(Accel::Auto, false, true), vec![Some(Cpu), None], "use_gpu = false: the processor build");
        assert_eq!(c(Accel::Only(Vulkan), false, true), vec![Some(Vulkan)], "the self-test takes exactly its build");
        assert_eq!(Variant::parse(" Vulkan"), Some(Vulkan));
        assert_eq!(Variant::parse("rocm"), None);
    }

    #[test]
    fn onnx_models_take_the_processor_unless_the_self_test_put_them_on_the_card() {
        use Variant::*;
        let build = |onnx_gpu, accel, whisper| candidates(accel, gpu_wanted(true, onnx_gpu, accel, whisper), true)[0];
        assert_eq!(build(false, Accel::Auto, true), Some(Cuda), "Whisper on an NVIDIA card: cuda");
        assert_eq!(build(false, Accel::Auto, false), Some(Cpu), "Parakeet by default: the processor build, no cuDNN loaded");
        assert_eq!(build(true, Accel::Auto, false), Some(Cuda), "after a passed self-test: cuda");
        assert_eq!(build(false, Accel::Only(Cuda), false), Some(Cuda), "the self-test itself runs on the card");
        assert!(!gpu_wanted(false, true, Accel::Auto, false), "use_gpu = false overrides everything");
        assert!(!gpu_wanted(true, false, Accel::Only(Cpu), false));
        assert!(gpu_wanted(true, false, Accel::Vulkan, true));
    }

    #[test]
    fn the_first_installed_build_is_taken() {
        let dir = Path::new("/opt/nv");
        let has = |names: &'static [&'static str]| move |p: &Path| names.iter().any(|n| p == dir.join(n));
        let nvidia = candidates(Accel::Auto, true, true);
        let (p, v) = pick_child(dir, &nvidia, has(&["nurvoice-asr-cpu", "nurvoice-asr-cuda"])).unwrap();
        assert_eq!((p, v), (dir.join("nurvoice-asr-cuda"), Some(Variant::Cuda)));
        let (p, v) = pick_child(dir, &nvidia, has(&["nurvoice-asr-cpu"])).unwrap();
        assert_eq!((p, v), (dir.join("nurvoice-asr-cpu"), Some(Variant::Cpu)), "no cuda build packed: cpu");
        let (p, v) = pick_child(dir, &nvidia, has(&["nurvoice-asr"])).unwrap();
        assert_eq!((p, v), (dir.join("nurvoice-asr"), None), "an older install has one plain child");
        let e = pick_child(dir, &[Some(Variant::Vulkan)], has(&["nurvoice-asr", "nurvoice-asr-cpu"])).unwrap_err().to_string();
        assert!(e.contains("nurvoice-asr-vulkan"), "{e}");
    }
}
