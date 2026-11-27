//! Upload plans: content hashes, the multipart body of a transcription
//! upload, and the pieces of a resumable blob upload. Everything is written
//! to files, because iOS background `URLSession` uploads only from a file.

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use nurvoice_proto::api::{TranscriptionRequest, form};
use nurvoice_proto::sync::{BlobHash, BlobHasher};

/// Size of one blob upload piece (8 MiB): small enough that a broken
/// transfer loses little, large enough to keep the request count low.
pub const BLOB_CHUNK: u64 = 8 * 1024 * 1024;

/// SHA-256 and size of a file, read in pieces.
pub fn hash_file(path: &Path) -> std::io::Result<(BlobHash, u64)> {
    let mut f = BufReader::with_capacity(1 << 16, File::open(path)?);
    let mut h = BlobHasher::default();
    let mut buf = vec![0u8; 1 << 16];
    let mut size = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        size += n as u64;
    }
    Ok((h.finish(), size))
}

/// The byte ranges of a blob upload from `offset` on, each at most
/// [`BLOB_CHUNK`].
pub fn chunks_from(offset: u64, size: u64) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    let mut at = offset.min(size);
    while at < size {
        let end = (at + BLOB_CHUNK).min(size);
        out.push((at, end));
        at = end;
    }
    out
}

/// Copies `[start, end)` of `src` into `dst` (the body of one PUT).
pub fn write_chunk(src: &Path, start: u64, end: u64, dst: &Path) -> std::io::Result<u64> {
    let mut f = File::open(src)?;
    f.seek(SeekFrom::Start(start))?;
    let mut out = BufWriter::new(File::create(dst)?);
    let n = std::io::copy(&mut f.take(end - start), &mut out)?;
    out.flush()?;
    Ok(n)
}

/// A multipart body on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Multipart {
    pub content_type: String,
    pub length: u64,
}

fn boundary_for(seed: &str) -> String {
    let clean: String = seed.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    format!("nurvoice-{clean}")
}

/// Writes `multipart/form-data` for `POST /v1/audio/transcriptions`: the
/// request's form fields, then the file part with the audio.
pub fn write_multipart(
    req: &TranscriptionRequest,
    audio: &Path,
    file_name: &str,
    mime: &str,
    dst: &Path,
) -> std::io::Result<Multipart> {
    let boundary = boundary_for(&req.job_id.map(|j| j.to_string()).unwrap_or_default());
    let mut out = BufWriter::new(File::create(dst)?);
    let put = |out: &mut BufWriter<File>, b: &[u8]| out.write_all(b);
    for (name, value) in req.to_form_fields() {
        put(
            &mut out,
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        )?;
    }
    let safe_name: String = file_name
        .chars()
        .map(|c| if c == '"' || c.is_control() { '_' } else { c })
        .collect();
    put(
        &mut out,
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"; filename=\"{safe_name}\"\r\nContent-Type: {mime}\r\n\r\n",
            form::FILE
        )
        .as_bytes(),
    )?;
    std::io::copy(&mut File::open(audio)?, &mut out)?;
    put(&mut out, format!("\r\n--{boundary}--\r\n").as_bytes())?;
    out.flush()?;
    drop(out);
    Ok(Multipart {
        content_type: format!("multipart/form-data; boundary={boundary}"),
        length: std::fs::metadata(dst)?.len(),
    })
}

/// File extension for a media type, for the archive file name.
pub fn extension_for(mime: &str) -> &'static str {
    let m = mime.split(';').next().unwrap_or("").trim();
    match m {
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" | "audio/aac" => "m4a",
        "audio/ogg" | "audio/opus" => "ogg",
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/wav" | "audio/x-wav" | "audio/wave" => "wav",
        "audio/flac" => "flac",
        "audio/webm" => "webm",
        "video/mp4" => "mp4",
        "video/quicktime" => "mov",
        "audio/amr" => "amr",
        _ => "bin",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoice_proto::api::{JobId, ResponseFormat};

    #[test]
    fn hash_matches_in_memory_hash() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a");
        let data: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
        std::fs::write(&p, &data).unwrap();
        let (h, n) = hash_file(&p).unwrap();
        assert_eq!((h, n), (BlobHash::of(&data), data.len() as u64));
    }

    #[test]
    fn chunk_plan() {
        assert!(chunks_from(0, 0).is_empty());
        assert_eq!(chunks_from(0, 10), vec![(0, 10)]);
        let c = chunks_from(5, 2 * BLOB_CHUNK + 1);
        assert_eq!(
            c,
            vec![(5, BLOB_CHUNK + 5), (BLOB_CHUNK + 5, 2 * BLOB_CHUNK + 1)]
        );
        assert!(chunks_from(99, 10).is_empty());
    }

    #[test]
    fn chunk_file_and_multipart() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("a.m4a");
        std::fs::write(&audio, b"0123456789").unwrap();
        let c = dir.path().join("c");
        assert_eq!(write_chunk(&audio, 3, 7, &c).unwrap(), 4);
        assert_eq!(std::fs::read(&c).unwrap(), b"3456");

        let req = TranscriptionRequest {
            response_format: ResponseFormat::VerboseJson,
            job_id: Some(JobId::new()),
            source: Some("ios".into()),
            r#async: true,
            ..Default::default()
        };
        let body = dir.path().join("m");
        let m = write_multipart(&req, &audio, "a\".m4a", "audio/mp4", &body).unwrap();
        let text = String::from_utf8(std::fs::read(&body).unwrap()).unwrap();
        assert_eq!(m.length, text.len() as u64);
        let boundary = m.content_type.split("boundary=").nth(1).unwrap();
        assert!(text.starts_with(&format!("--{boundary}\r\n")));
        assert!(text.ends_with(&format!("\r\n--{boundary}--\r\n")));
        assert!(text.contains("name=\"async\"\r\n\r\ntrue\r\n"));
        assert!(text.contains("filename=\"a_.m4a\""));
        assert!(text.contains("\r\n\r\n0123456789\r\n"));
    }
}
