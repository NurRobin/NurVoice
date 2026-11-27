use std::path::{Path, PathBuf};

use crate::catalog::{Catalog, Engine, Model, Role};

/// What of a catalog model is on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Missing,
    /// Some files (or `.part` pieces) are there; a download resumes from
    /// `have` of [`Model::disk_bytes`].
    Partial { have: u64 },
    /// Every file is there with its catalog size. Checksums are verified when
    /// a download finishes, not on every look, so a model put there by hand
    /// counts as installed without being re-read.
    Installed,
}

#[derive(Clone, Debug)]
pub struct Installed<'a> {
    pub model: &'a Model,
    pub state: State,
    /// What the daemon's `model` setting would point at.
    pub path: PathBuf,
}

/// A model in the directory that is not in the catalog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalModel {
    /// File or directory name.
    pub name: String,
    pub path: PathBuf,
    pub engine: Engine,
    pub bytes: u64,
}

fn size(p: &Path) -> Option<u64> {
    std::fs::metadata(p).ok().filter(|m| m.is_file()).map(|m| m.len())
}

pub(crate) fn part_path(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

/// Bytes of each file already on disk: a finished file counts fully when its
/// size matches, otherwise its `.part` counts up to the catalog size.
pub(crate) fn have_per_file(model: &Model, models_dir: &Path) -> Vec<(u64, bool)> {
    model
        .files
        .iter()
        .map(|f| {
            let p = model.file_path(models_dir, f);
            if size(&p) == Some(f.size) {
                (f.size, true)
            } else {
                (size(&part_path(&p)).unwrap_or(0).min(f.size), false)
            }
        })
        .collect()
}

pub fn state(model: &Model, models_dir: &Path) -> State {
    let have = have_per_file(model, models_dir);
    if have.iter().all(|(_, done)| *done) {
        return State::Installed;
    }
    let bytes: u64 = have.iter().map(|(b, _)| b).sum();
    if bytes > 0 || have.iter().any(|(_, done)| *done) { State::Partial { have: bytes } } else { State::Missing }
}

/// Every catalog model with its state, in catalog order.
pub fn scan<'a>(catalog: &'a Catalog, models_dir: &Path) -> Vec<Installed<'a>> {
    catalog.models.iter().map(|m| Installed { model: m, state: state(m, models_dir), path: m.path_in(models_dir) }).collect()
}

fn dir_bytes(p: &Path) -> u64 {
    std::fs::read_dir(p).map(|d| d.filter_map(|e| size(&e.ok()?.path())).sum()).unwrap_or(0)
}

/// The engine a model on disk needs, from its files alone: a `ggml-*.bin`
/// file is Whisper (the Silero VAD is not a speech model and gives `None`), a
/// directory is recognised by the ONNX files transcribe-rs expects.
pub fn detect_engine(path: &Path) -> Option<Engine> {
    let name = path.file_name()?.to_str()?;
    let meta = std::fs::metadata(path).ok()?;
    if meta.is_file() {
        return (name.starts_with("ggml-") && name.ends_with(".bin") && !name.contains("silero"))
            .then_some(Engine::Whisper);
    }
    if !meta.is_dir() {
        return None;
    }
    let files: Vec<String> = std::fs::read_dir(path)
        .map(|d| d.flatten().filter_map(|e| e.file_name().to_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let has = |pre: &str| files.iter().any(|f| f.starts_with(pre) && f.ends_with(".onnx"));
    if has("encoder-model") && files.iter().any(|f| f == "vocab.txt") {
        // transcribe-rs tells the two apart the same way: parakeet has
        // a joint decoder, canary an autoregressive one
        Some(if has("decoder_joint-model") { Engine::Parakeet } else { Engine::Canary })
    } else if has("cohere-encoder") && files.iter().any(|f| f == "tokens.txt") {
        Some(Engine::Cohere)
    } else {
        None
    }
}

/// The engine for the daemon's `model` setting: the catalog entry installed
/// at that path, else what [`detect_engine`] sees on disk.
pub fn engine_of(catalog: &Catalog, models_dir: &Path, model: &Path) -> Option<Engine> {
    catalog
        .models
        .iter()
        .find(|m| m.role == Role::Asr && m.path_in(models_dir) == model)
        .map(|m| m.engine.clone())
        .or_else(|| detect_engine(model))
}

/// Models the user put there by hand: `ggml-*.bin` files (Whisper; the
/// Silero VAD is skipped) and ONNX directories, recognised by their files.
pub fn unknown_models(catalog: &Catalog, models_dir: &Path) -> Vec<LocalModel> {
    let Ok(dir) = std::fs::read_dir(models_dir) else { return vec![] };
    let known_file = |n: &str| catalog.models.iter().any(|m| m.is_single_file() && m.files[0].name == n);
    let known_dir = |n: &str| catalog.models.iter().any(|m| !m.is_single_file() && m.id == n);
    let mut out = vec![];
    for e in dir.flatten() {
        let path = e.path();
        let Some(name) = e.file_name().to_str().map(str::to_string) else { continue };
        // follows a symbolic link, as `state` does: a linked catalog file is
        // that catalog model, not an own one of the link's size
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        if (meta.is_file() && known_file(&name)) || (meta.is_dir() && known_dir(&name)) {
            continue;
        }
        let Some(engine) = detect_engine(&path) else { continue };
        let bytes = if meta.is_dir() { dir_bytes(&path) } else { meta.len() };
        out.push(LocalModel { name, path, engine, bytes });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::FileSpec;

    fn model(id: &str, engine: Engine, files: &[(&str, u64)]) -> Model {
        Model {
            id: id.into(),
            label: id.into(),
            engine,
            role: Default::default(),
            repo: "r/r".into(),
            revision: "x".into(),
            languages: String::new(),
            note: String::new(),
            license: String::new(),
            author: String::new(),
            origin: String::new(),
            vram_mb: None,
            files: files.iter().map(|(n, s)| FileSpec { name: (*n).into(), size: *s, sha256: None, git_sha1: None, repo: None, revision: None, path: None }).collect(),
        }
    }

    #[test]
    fn detects_installed_partial_and_unknown() {
        let d = std::env::temp_dir().join(format!("nvm-local-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let cat = Catalog {
            models: vec![
                model("w", Engine::Whisper, &[("ggml-w.bin", 4)]),
                model("p", Engine::Parakeet, &[("encoder-model.int8.onnx", 3), ("vocab.txt", 2)]),
                Model { role: Role::Vad, ..model("silero", Engine::Silero, &[("ggml-silero-v5.bin", 1)]) },
            ],
        };
        assert_eq!(state(&cat.models[0], &d), State::Missing);
        std::fs::write(d.join("ggml-w.bin"), b"1234").unwrap();
        assert_eq!(state(&cat.models[0], &d), State::Installed, "a file of the right size counts without download");

        std::fs::create_dir(d.join("p")).unwrap();
        std::fs::write(d.join("p/vocab.txt"), b"ab").unwrap();
        std::fs::write(d.join("p/encoder-model.int8.onnx.part"), b"x").unwrap();
        assert_eq!(state(&cat.models[1], &d), State::Partial { have: 3 });
        std::fs::write(d.join("p/encoder-model.int8.onnx"), b"xyz").unwrap();
        assert_eq!(state(&cat.models[1], &d), State::Installed);

        // own models: an extra whisper file and two ONNX directories
        std::fs::write(d.join("ggml-medium.bin"), b"12").unwrap();
        std::fs::write(d.join("ggml-silero-v6.bin"), b"1").unwrap();
        std::fs::write(d.join("notes.txt"), b"1").unwrap();
        std::fs::create_dir(d.join("mein-parakeet")).unwrap();
        for f in ["encoder-model.onnx", "decoder_joint-model.onnx", "vocab.txt"] {
            std::fs::write(d.join("mein-parakeet").join(f), b"1").unwrap();
        }
        std::fs::create_dir(d.join("mein-canary")).unwrap();
        for f in ["encoder-model.int8.onnx", "decoder-model.int8.onnx", "vocab.txt", "nemo128.onnx"] {
            std::fs::write(d.join("mein-canary").join(f), b"1").unwrap();
        }
        std::fs::create_dir(d.join("leer")).unwrap();
        let u = unknown_models(&cat, &d);
        let names: Vec<(&str, &Engine)> = u.iter().map(|m| (m.name.as_str(), &m.engine)).collect();
        assert_eq!(names, [("ggml-medium.bin", &Engine::Whisper), ("mein-canary", &Engine::Canary), ("mein-parakeet", &Engine::Parakeet)]);
        assert_eq!(u[1].bytes, 4);

        // the engine the transcription child picks for the `model` setting
        assert_eq!(engine_of(&cat, &d, &d.join("ggml-w.bin")), Some(Engine::Whisper));
        assert_eq!(engine_of(&cat, &d, &d.join("p")), Some(Engine::Parakeet), "catalog entry");
        assert_eq!(engine_of(&cat, &d, &d.join("mein-canary")), Some(Engine::Canary), "detected on disk");
        assert_eq!(engine_of(&cat, &d, &d.join("ggml-medium.bin")), Some(Engine::Whisper));
        assert_eq!(engine_of(&cat, &d, &d.join("ggml-silero-v5.bin")), None, "the VAD is no speech model");
        assert_eq!(engine_of(&cat, &d, &d.join("leer")), None);
        assert_eq!(engine_of(&cat, &d, &d.join("fehlt.bin")), None);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_catalog_file_is_that_model() {
        let d = std::env::temp_dir().join(format!("nvm-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("models")).unwrap();
        let cat = Catalog { models: vec![model("w", Engine::Whisper, &[("ggml-w.bin", 4)])] };
        std::fs::write(d.join("elsewhere.bin"), b"1234").unwrap();
        std::os::unix::fs::symlink(d.join("elsewhere.bin"), d.join("models/ggml-w.bin")).unwrap();
        std::fs::write(d.join("own.bin"), b"12").unwrap();
        std::os::unix::fs::symlink(d.join("own.bin"), d.join("models/ggml-own.bin")).unwrap();
        let m = d.join("models");
        assert_eq!(state(&cat.models[0], &m), State::Installed);
        let u = unknown_models(&cat, &m);
        let names: Vec<(&str, u64)> = u.iter().map(|l| (l.name.as_str(), l.bytes)).collect();
        assert_eq!(names, [("ggml-own.bin", 2)], "the linked catalog file is no own model; a linked own one has its target's size");
        std::fs::remove_dir_all(d).unwrap();
    }
}
