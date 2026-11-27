//! Speech recognition engines for the `nurvoice-asr` child process. They run
//! only there, never in nurvoiced, so the daemon maps no CUDA (or other engine)
//! libraries.
//!
//! An engine implements [`Engine`]. The trait and the child loop
//! ([`nurvoice_base::asr_proto::serve`]) live in nurvoice-base so that the
//! protocol stub in the nurvoiced tests runs the same loop without linking an
//! engine. Adding an engine means: a module here, a variant of [`EngineKind`]
//! and its arm in [`EngineKind::from_catalog`] and [`EngineKind::load`].

use std::path::Path;

use anyhow::{Result, bail};
pub use nurvoice_base::asr_proto::{Aborted, AsrParams, Caps, Engine, Raw, Segment};
use nurvoice_models::{Catalog, Engine as Family};

#[cfg(feature = "onnx")]
pub mod diar;
#[cfg(feature = "onnx")]
pub mod onnx;
pub mod pieces;
pub mod whisper;

/// The build variant (Cargo feature) of this child: "cuda", "vulkan" or
/// "cpu". nurvoiced installs and picks it as `nurvoice-asr-<variant>`.
pub const VARIANT: &str = if cfg!(feature = "cuda") {
    "cuda"
} else if cfg!(feature = "vulkan") {
    "vulkan"
} else {
    "cpu"
};

/// The engines this build of the child can load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineKind {
    Whisper,
    /// Parakeet TDT through transcribe-rs (ONNX).
    Parakeet,
    /// Canary 1B v2 through transcribe-rs (ONNX).
    Canary,
    /// Cohere Transcribe through transcribe-rs (ONNX).
    Cohere,
    /// Speaker separation of a gespräch (Sortformer, ONNX): segments with
    /// a speaker number instead of text.
    Sortformer,
}

impl EngineKind {
    #[cfg(feature = "onnx")]
    pub const NAMES: &[&str] = &["whisper", "parakeet", "canary", "cohere", "sortformer"];
    #[cfg(not(feature = "onnx"))]
    pub const NAMES: &[&str] = &["whisper"];

    /// The engine for `model`: the `engine` setting if given, else the model
    /// catalog (built-in plus the user's models.toml) or the files on disk.
    pub fn resolve(model: &Path, explicit: Option<&str>) -> Result<Self> {
        if let Some(name) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
            return Self::from_catalog(&Family::from_name(name), name);
        }
        let (catalog, err) = Catalog::load();
        if let Some(e) = err {
            log::warn!("model catalog: {e}");
        }
        Self::detect(&catalog, &nurvoice_models::models_dir(), model)
    }

    /// [`EngineKind::resolve`] without the `engine` setting, on a given catalog.
    pub fn detect(catalog: &Catalog, models_dir: &Path, model: &Path) -> Result<Self> {
        match nurvoice_models::engine_of(catalog, models_dir, model) {
            Some(family) => Self::from_catalog(&family, family.name()),
            None if !model.exists() => bail!("model {} not found", model.display()),
            // configs from before the catalog name any file; Whisper was the only engine then
            None if model.is_file() => {
                log::warn!("engine of {} unknown, loading it with whisper; set engine in config.toml", model.display());
                Ok(Self::Whisper)
            }
            None => bail!(
                "cannot tell the engine of model {}; set engine in config.toml (known: {})",
                model.display(),
                Self::NAMES.join(", ")
            ),
        }
    }

    /// Maps a catalog engine family to an engine of this build. `name` is what
    /// the user or the catalog called it, for the error message.
    pub fn from_catalog(family: &Family, name: &str) -> Result<Self> {
        match family {
            Family::Whisper => Ok(Self::Whisper),
            #[cfg(feature = "onnx")]
            Family::Parakeet => Ok(Self::Parakeet),
            #[cfg(feature = "onnx")]
            Family::Canary => Ok(Self::Canary),
            #[cfg(feature = "onnx")]
            Family::Cohere => Ok(Self::Cohere),
            #[cfg(feature = "onnx")]
            Family::Sortformer => Ok(Self::Sortformer),
            #[allow(unreachable_patterns)]
            Family::Parakeet | Family::Canary | Family::Cohere | Family::Sortformer | Family::Moonshine | Family::Sensevoice => bail!(
                "engine \"{name}\" is not available in this nurvoice-asr yet (available: {})",
                Self::NAMES.join(", ")
            ),
            Family::Silero => bail!("\"{name}\" is a voice activity model, not a speech model"),
            Family::Other => bail!("unknown engine \"{name}\" (known: {})", Self::NAMES.join(", ")),
        }
    }

    pub fn family(self) -> Family {
        match self {
            Self::Whisper => Family::Whisper,
            Self::Parakeet => Family::Parakeet,
            Self::Canary => Family::Canary,
            Self::Cohere => Family::Cohere,
            Self::Sortformer => Family::Sortformer,
        }
    }

    pub fn load(self, model: &Path, use_gpu: bool) -> Result<Box<dyn Engine>> {
        self.load_with(model, use_gpu, false)
    }

    /// `require_gpu`: an ONNX model fails to load when the GPU provider
    /// cannot run, instead of falling back to the processor (the self-test
    /// must time the graphics card, not the processor under its name).
    pub fn load_with(self, model: &Path, use_gpu: bool, require_gpu: bool) -> Result<Box<dyn Engine>> {
        let _ = require_gpu;
        match self {
            Self::Whisper => Ok(Box::new(whisper::Whisper::load(model, use_gpu)?)),
            #[cfg(feature = "onnx")]
            Self::Parakeet | Self::Canary | Self::Cohere => {
                let (catalog, _) = Catalog::load();
                let vad = onnx::vad_path(&catalog, &nurvoice_models::models_dir());
                Ok(Box::new(onnx::Onnx::load(self.family(), model, use_gpu, require_gpu, vad.as_deref())?))
            }
            #[cfg(feature = "onnx")]
            Self::Sortformer => Ok(Box::new(diar::Diar::load(model)?)),
            #[cfg(not(feature = "onnx"))]
            Self::Parakeet | Self::Canary | Self::Cohere | Self::Sortformer => bail!("this nurvoice-asr is built without onnx"),
        }
    }
}

/// Folder next to the `nurvoice-asr` executable for shared libraries the ONNX
/// CUDA provider needs and the system may lack (cuDNN 9). scripts/install.sh
/// fills it; on Windows the DLLs lie next to the exe instead, where the
/// loader looks first.
pub const LIB_DIR: &str = "nurvoice-libs";

/// The `LD_LIBRARY_PATH` the child needs when [`LIB_DIR`] exists next to
/// `exe` and is not on `current` yet; `None` when nothing has to change.
pub fn lib_path_for(exe: &Path, current: Option<&std::ffi::OsStr>) -> Option<std::ffi::OsString> {
    let dir = exe.parent()?.join(LIB_DIR);
    if !dir.is_dir() {
        return None;
    }
    let current: Vec<std::path::PathBuf> = current.map(|c| std::env::split_paths(c).collect()).unwrap_or_default();
    if current.contains(&dir) {
        return None;
    }
    std::env::join_paths(std::iter::once(dir).chain(current)).ok()
}

/// Starts this program again with [`LIB_DIR`] on `LD_LIBRARY_PATH` if it is
/// missing there. The ORT CUDA provider is loaded with dlopen and finds
/// cuDNN only through the loader's search path (its RUNPATH points at the
/// build machine), and the variable counts only from process start.
#[cfg(target_os = "linux")]
pub fn reexec_with_libs() -> Result<()> {
    use std::os::unix::process::CommandExt;
    let exe = std::env::current_exe()?;
    let Some(path) = lib_path_for(&exe, std::env::var_os("LD_LIBRARY_PATH").as_deref()) else { return Ok(()) };
    let err = std::process::Command::new(&exe).args(std::env::args_os().skip(1)).env("LD_LIBRARY_PATH", path).exec();
    Err(anyhow::anyhow!("restarting {} with {LIB_DIR}: {err}", exe.display()))
}

/// Command line of the child: `--model PATH [--engine NAME] [--cpu | --require-gpu]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    pub model: std::path::PathBuf,
    pub engine: Option<String>,
    pub use_gpu: bool,
    /// An ONNX model fails to load when its GPU provider cannot run (the self-test).
    pub require_gpu: bool,
}

const USAGE: &str = "usage: nurvoice-asr --model PATH [--engine NAME] [--cpu | --require-gpu]";

impl Args {
    pub fn parse(mut args: impl Iterator<Item = std::ffi::OsString>) -> Result<Self> {
        let (mut model, mut engine, mut use_gpu, mut require_gpu) = (None, None, true, false);
        while let Some(a) = args.next() {
            match a.to_str() {
                Some("--model") => model = args.next().map(Into::into),
                Some("--engine") => engine = args.next().map(|e| e.to_string_lossy().into_owned()),
                Some("--cpu") => use_gpu = false,
                Some("--require-gpu") => require_gpu = true,
                _ => bail!("unexpected argument {a:?}; {USAGE}"),
            }
        }
        let Some(model) = model else { bail!("{USAGE}") };
        if require_gpu && !use_gpu {
            bail!("--cpu and --require-gpu exclude each other");
        }
        Ok(Self { model, engine, use_gpu, require_gpu })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_from_setting() {
        let any = Path::new("/nowhere/model");
        assert_eq!(EngineKind::resolve(any, Some("Whisper")).unwrap(), EngineKind::Whisper);
        assert_eq!(EngineKind::resolve(any, Some("parakeet")).unwrap(), EngineKind::Parakeet);
        assert_eq!(EngineKind::resolve(any, Some("canary")).unwrap(), EngineKind::Canary);
        assert_eq!(EngineKind::resolve(any, Some("cohere")).unwrap(), EngineKind::Cohere);
        assert_eq!(EngineKind::resolve(any, Some("sortformer")).unwrap(), EngineKind::Sortformer);
        let e = EngineKind::resolve(any, Some("moonshine")).unwrap_err().to_string();
        assert!(e.contains("\"moonshine\" is not available"), "{e}");
        let e = EngineKind::resolve(any, Some("zukunft")).unwrap_err().to_string();
        assert!(e.contains("unknown engine \"zukunft\""), "{e}");
    }

    #[test]
    fn engine_from_catalog_or_disk() {
        let d = std::env::temp_dir().join(format!("nv-asr-engine-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let catalog = Catalog::builtin();
        let detect = |p: &Path| EngineKind::detect(&catalog, &d, p).map_err(|e| e.to_string());

        let turbo = catalog.get("whisper-turbo-q8").unwrap().path_in(&d);
        assert_eq!(detect(&turbo).unwrap(), EngineKind::Whisper, "catalog path, file not needed");
        let parakeet = catalog.get("parakeet-v3-int8").unwrap().path_in(&d);
        assert_eq!(detect(&parakeet).unwrap(), EngineKind::Parakeet);
        let cohere = catalog.get("cohere-transcribe-int8").unwrap().path_in(&d);
        assert_eq!(detect(&cohere).unwrap(), EngineKind::Cohere);

        let own = d.join("ggml-eigenes.bin");
        std::fs::write(&own, b"x").unwrap();
        assert_eq!(detect(&own).unwrap(), EngineKind::Whisper, "own ggml file");
        let odd = d.join("modell.gguf");
        std::fs::write(&odd, b"x").unwrap();
        assert_eq!(detect(&odd).unwrap(), EngineKind::Whisper, "any file of an old config stays whisper");
        let odd_dir = d.join("unbekannt");
        std::fs::create_dir(&odd_dir).unwrap();
        assert!(detect(&odd_dir).unwrap_err().contains("cannot tell the engine"));
        assert!(detect(&d.join("fehlt.bin")).unwrap_err().contains("not found"));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn lib_dir_goes_first_once() {
        let d = std::env::temp_dir().join(format!("nv-asr-libdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let exe = d.join("nurvoice-asr");
        assert_eq!(lib_path_for(&exe, None), None, "no folder, nothing to do");
        std::fs::create_dir(d.join(LIB_DIR)).unwrap();
        let p = lib_path_for(&exe, Some("/opt/x".as_ref())).unwrap();
        let parts: Vec<_> = std::env::split_paths(&p).collect();
        assert_eq!(parts, vec![d.join(LIB_DIR), "/opt/x".into()]);
        assert_eq!(lib_path_for(&exe, Some(&p)), None, "already there: no second exec");
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn args() {
        let a = |v: &[&str]| Args::parse(v.iter().map(Into::into));
        assert_eq!(
            a(&["--model", "/m/ggml-a.bin", "--cpu"]).unwrap(),
            Args { model: "/m/ggml-a.bin".into(), engine: None, use_gpu: false, require_gpu: false }
        );
        assert_eq!(a(&["--engine", "whisper", "--model", "m"]).unwrap().engine.as_deref(), Some("whisper"));
        let strict = a(&["--model", "m", "--require-gpu"]).unwrap();
        assert!(strict.use_gpu && strict.require_gpu);
        assert!(a(&["--model", "m", "--cpu", "--require-gpu"]).is_err());
        assert!(a(&[]).is_err());
        assert!(a(&["--model", "m", "--bogus"]).is_err());
    }
}
