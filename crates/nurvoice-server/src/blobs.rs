//! Content-addressed blobs in a directory: `<hash>` when complete and
//! verified, `<hash>.<length>.part` while an upload is under way.
//!
//! The store never looks inside a blob. A client that encrypts its audio
//! end to end uploads the ciphertext under the ciphertext's hash, and this
//! store checks exactly that hash and nothing else.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use bytes::Bytes;
use nurvoice_node::{BlobStat, BlobStore, BoxFuture};
use nurvoice_proto::api::{ApiError, ErrorCode};
use nurvoice_proto::sync::{BlobHash, BlobHasher};

/// Called once per blob when it became complete and verified.
pub type OnComplete = Box<dyn Fn(&BlobHash) + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub length: u64,
    pub received: u64,
    /// When the first byte arrived (Unix ms), for age limits.
    pub stored_ms: u64,
}

impl Entry {
    pub fn complete(&self) -> bool {
        self.received == self.length
    }
}

pub struct FileBlobs {
    dir: PathBuf,
    index: Mutex<HashMap<BlobHash, Entry>>,
    on_complete: Mutex<Option<OnComplete>>,
}

impl std::fmt::Debug for FileBlobs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileBlobs")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

fn io_err(e: std::io::Error) -> ApiError {
    log::warn!("blob storage: {e}");
    ApiError::new(ErrorCode::Internal, "blob storage failed")
}

fn mtime_ms(p: &Path) -> u64 {
    fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64)
}

impl FileBlobs {
    /// Opens (and creates) the directory and indexes what is in it.
    pub fn open(dir: &Path) -> std::io::Result<Self> {
        fs::create_dir_all(dir)?;
        let mut index = HashMap::new();
        for e in fs::read_dir(dir)? {
            let e = e?;
            let name = e.file_name();
            let Some(name) = name.to_str() else { continue };
            let path = e.path();
            let mut parts = name.split('.');
            let Some(hash) = parts.next().and_then(|h| BlobHash::parse(h).ok()) else {
                continue;
            };
            let size = e.metadata()?.len();
            match (parts.next(), parts.next(), parts.next()) {
                (None, _, _) => {
                    index.insert(
                        hash,
                        Entry {
                            length: size,
                            received: size,
                            stored_ms: mtime_ms(&path),
                        },
                    );
                }
                (Some(len), Some("part"), None) => {
                    let Ok(length) = len.parse::<u64>() else {
                        continue;
                    };
                    if size > length {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    let stored_ms = mtime_ms(&path);
                    if size == length {
                        // every byte arrived, but the upload ended before it
                        // was verified and renamed: do that now, or the blob
                        // would count as complete without a file to read
                        if hash_file(&path)? != hash {
                            let _ = fs::remove_file(&path);
                            continue;
                        }
                        fs::rename(&path, dir.join(hash.to_string()))?;
                    }
                    index.entry(hash).or_insert(Entry {
                        length,
                        received: size,
                        stored_ms,
                    });
                }
                _ => {}
            }
        }
        Ok(Self {
            dir: dir.to_path_buf(),
            index: Mutex::new(index),
            on_complete: Mutex::new(None),
        })
    }

    pub fn set_on_complete(&self, f: OnComplete) {
        *self.on_complete.lock().unwrap_or_else(|p| p.into_inner()) = Some(f);
    }

    fn final_path(&self, h: &BlobHash) -> PathBuf {
        self.dir.join(h.to_string())
    }

    fn part_path(&self, h: &BlobHash, length: u64) -> PathBuf {
        self.dir.join(format!("{h}.{length}.part"))
    }

    pub fn entry(&self, h: &BlobHash) -> Option<Entry> {
        self.index
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(h)
            .copied()
    }

    pub fn is_complete(&self, h: &BlobHash) -> bool {
        self.entry(h).is_some_and(|e| e.complete())
    }

    /// Every blob, complete or partial.
    pub fn list(&self) -> Vec<(BlobHash, Entry)> {
        self.index
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(h, e)| (*h, *e))
            .collect()
    }

    /// Bytes on disk, partial uploads included.
    pub fn total_bytes(&self) -> u64 {
        self.index
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .map(|e| e.received)
            .sum()
    }

    /// Deletes a blob or a partial upload; returns the bytes freed.
    pub fn remove(&self, h: &BlobHash) -> u64 {
        let e = self
            .index
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(h);
        match e {
            Some(e) => {
                let p = if e.complete() {
                    self.final_path(h)
                } else {
                    self.part_path(h, e.length)
                };
                if let Err(err) = fs::remove_file(&p)
                    && err.kind() != std::io::ErrorKind::NotFound
                {
                    log::warn!("removing blob {h}: {err}");
                }
                e.received
            }
            None => 0,
        }
    }

    fn append_sync(
        &self,
        hash: &BlobHash,
        offset: u64,
        length: u64,
        data: &[u8],
    ) -> Result<BlobStat, ApiError> {
        let conflict = || ApiError::new(ErrorCode::Conflict, "offset or length does not match");
        let mut index = self.index.lock().unwrap_or_else(|p| p.into_inner());
        let entry = index.get(hash).copied();
        if let Some(e) = entry {
            if e.complete() {
                return Ok(BlobStat {
                    received: e.received,
                    length: Some(e.length),
                });
            }
            if e.length != length || e.received != offset {
                return Err(conflict());
            }
        } else if offset != 0 {
            return Err(conflict());
        }
        let received = offset + data.len() as u64;
        if received > length {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                "more bytes than Upload-Length",
            ));
        }
        let part = self.part_path(hash, length);
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&part)
            .map_err(io_err)?;
        f.write_all(data).map_err(io_err)?;
        let stored_ms = entry.map_or_else(nurvoice_sync::now_ms, |e| e.stored_ms);
        let e = Entry {
            length,
            received,
            stored_ms,
        };
        if !e.complete() {
            index.insert(*hash, e);
            return Ok(BlobStat {
                received,
                length: Some(length),
            });
        }
        f.sync_all().map_err(io_err)?;
        drop(f);
        // the index stays locked while hashing: a second upload of the same
        // blob must not append to a file that is being verified
        if hash_file(&part).map_err(io_err)? != *hash {
            let _ = fs::remove_file(&part);
            index.remove(hash);
            return Err(ApiError::new(
                ErrorCode::Conflict,
                "content does not match the hash",
            ));
        }
        fs::rename(&part, self.final_path(hash)).map_err(io_err)?;
        index.insert(*hash, e);
        drop(index);
        if let Some(cb) = &*self.on_complete.lock().unwrap_or_else(|p| p.into_inner()) {
            cb(hash);
        }
        Ok(BlobStat {
            received,
            length: Some(length),
        })
    }

    /// Stores a whole blob at once (an archived upload); a partial upload
    /// of it is replaced.
    pub fn put_whole(&self, hash: &BlobHash, data: &[u8]) -> Result<(), ApiError> {
        match self.entry(hash) {
            Some(e) if e.complete() => return Ok(()),
            Some(_) => {
                self.remove(hash);
            }
            None => {}
        }
        self.append_sync(hash, 0, data.len() as u64, data)
            .map(|_| ())
    }

    fn read_sync(&self, hash: &BlobHash, offset: u64, max: usize) -> Result<Bytes, ApiError> {
        if !self.is_complete(hash) {
            return Err(ApiError::new(ErrorCode::NotFound, "blob not found"));
        }
        let mut f = File::open(self.final_path(hash)).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                ApiError::new(ErrorCode::NotFound, "blob not found")
            } else {
                io_err(e)
            }
        })?;
        f.seek(SeekFrom::Start(offset)).map_err(io_err)?;
        let mut buf = Vec::with_capacity(max.min(1 << 20));
        f.take(max as u64).read_to_end(&mut buf).map_err(io_err)?;
        Ok(Bytes::from(buf))
    }
}

/// File work inside an async call: on a multi-thread runtime the worker
/// hands its other tasks off first, elsewhere it simply runs.
pub(crate) fn blocking<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor()) {
        Ok(tokio::runtime::RuntimeFlavor::MultiThread) => tokio::task::block_in_place(f),
        _ => f(),
    }
}

fn hash_file(p: &Path) -> std::io::Result<BlobHash> {
    let mut f = File::open(p)?;
    let mut h = BlobHasher::default();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok(h.finish());
        }
        h.update(&buf[..n]);
    }
}

impl BlobStore for FileBlobs {
    fn stat<'a>(&'a self, hash: &'a BlobHash) -> BoxFuture<'a, Result<Option<BlobStat>, ApiError>> {
        let s = self.entry(hash).map(|e| BlobStat {
            received: e.received,
            length: Some(e.length),
        });
        Box::pin(async move { Ok(s) })
    }

    fn append<'a>(
        &'a self,
        hash: &'a BlobHash,
        offset: u64,
        length: u64,
        data: Bytes,
    ) -> BoxFuture<'a, Result<BlobStat, ApiError>> {
        // pieces are at most 1 MiB; the last one hashes the whole file, which
        // blocks this worker thread for as long as reading the file takes
        Box::pin(async move { blocking(|| self.append_sync(hash, offset, length, &data)) })
    }

    fn read<'a>(
        &'a self,
        hash: &'a BlobHash,
        offset: u64,
        max: usize,
    ) -> BoxFuture<'a, Result<Bytes, ApiError>> {
        Box::pin(async move { blocking(|| self.read_sync(hash, offset, max)) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resumable_and_verified() {
        let dir = tempfile::tempdir().unwrap();
        let b = FileBlobs::open(dir.path()).unwrap();
        let data = b"ciphertext the store cannot read";
        let h = BlobHash::of(data);
        b.append_sync(&h, 0, data.len() as u64, &data[..10])
            .unwrap();
        // reopened: the partial upload is still there
        let b = FileBlobs::open(dir.path()).unwrap();
        assert_eq!(b.entry(&h).unwrap().received, 10);
        assert!(b.append_sync(&h, 5, data.len() as u64, b"x").is_err());
        let s = b
            .append_sync(&h, 10, data.len() as u64, &data[10..])
            .unwrap();
        assert!(s.complete());
        assert_eq!(&b.read_sync(&h, 4, 6).unwrap()[..], &data[4..10]);
        assert_eq!(b.total_bytes(), data.len() as u64);
        // a wrong hash is refused and dropped
        let bad = BlobHash::of(b"other");
        assert!(b.append_sync(&bad, 0, 3, b"abc").is_err());
        assert!(b.entry(&bad).is_none());
        assert_eq!(b.remove(&h), data.len() as u64);
        assert!(!b.is_complete(&h));
    }

    #[test]
    fn a_full_upload_left_unverified_is_settled_on_open() {
        let dir = tempfile::tempdir().unwrap();
        // the process ended after the last byte and before the rename
        let data = b"all of it arrived";
        let h = BlobHash::of(data);
        fs::write(dir.path().join(format!("{h}.{}.part", data.len())), data).unwrap();
        // the same, but the bytes are not what the name says
        let wrong = BlobHash::of(b"something else");
        let wrong_part = dir.path().join(format!("{wrong}.5.part"));
        fs::write(&wrong_part, b"12345").unwrap();

        let b = FileBlobs::open(dir.path()).unwrap();
        assert!(b.is_complete(&h));
        assert_eq!(&b.read_sync(&h, 0, 100).unwrap()[..], data);
        assert!(b.entry(&wrong).is_none(), "an upload can start over");
        assert!(!wrong_part.exists());
        b.append_sync(&wrong, 0, 14, b"something else").unwrap();
        assert!(b.is_complete(&wrong));
    }
}
