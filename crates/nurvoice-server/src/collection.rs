//! The collection role: a full replica of the archive on the server
//! (nurvoice-sync over SQLite plus the blob directory), off by default.
//!
//! Sync rounds go to the replica; a blob that finished uploading is reported
//! to it, so it stops asking for it. A blob is stored and handed out only
//! while a recording names it: its file goes with the purge.
//! Jobs with `archive=true` become a recording with the audio as its track
//! and the result as a transcript version; jobs with `recording=<uid>` add
//! a transcript version to that recording.

use std::path::Path;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use nurvoice_node::{ArchiveHook, ArchiveItem, BlobStat, BlobStore, BoxFuture, SyncCaller, SyncStore};
use nurvoice_proto::api::{ApiError, ErrorCode};
use nurvoice_proto::sync::{
    BlobHash, BlobRef, DeviceId, OpBody, RecordingKind, SyncRequest, SyncResponse, TimedText, TrackRole, Uid,
};
use nurvoice_sync::{BlobState, Replica, SqliteError, SqliteStore};

use crate::blobs::FileBlobs;

pub type SharedReplica = Arc<Mutex<Replica<SqliteStore>>>;

pub struct Collection {
    replica: SharedReplica,
    blobs: Arc<FileBlobs>,
    /// Held from storing a job's audio until its recording names it, so
    /// that it is not taken for left over in between.
    filing: Mutex<()>,
    /// Counts what went into the log, for devices that wait here for ops.
    arrived: tokio::sync::watch::Sender<u64>,
}

fn store_failed(e: impl std::fmt::Display) -> ApiError {
    log::warn!("collection: {e}");
    ApiError::new(ErrorCode::Internal, "the replica store failed")
}

impl Collection {
    /// Opens `collection.db` in `dir` with the server's device id, and
    /// connects the blob directory to it.
    pub fn open(dir: &Path, device: DeviceId, blobs: Arc<FileBlobs>) -> anyhow::Result<Self> {
        let store = SqliteStore::open(&dir.join("collection.db"))?;
        let replica = Replica::open_with_device(store, device)?;
        if replica.device() != device {
            log::warn!(
                "collection.db belongs to device {}, the server is {device}",
                replica.device()
            );
        }
        let replica = Arc::new(Mutex::new(replica));
        let r = replica.clone();
        blobs.set_on_complete(Box::new(move |h| {
            let mut r = r.lock().unwrap_or_else(|p| p.into_inner());
            if let Err(e) = r.blob_stored(h) {
                log::warn!("collection: marking blob {h} stored: {e}");
            }
        }));
        let this = Self { replica, blobs, filing: Mutex::new(()), arrived: tokio::sync::watch::Sender::new(0) };
        this.drop_unnamed(this.stored());
        Ok(this)
    }

    pub fn replica(&self) -> &SharedReplica {
        &self.replica
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Replica<SqliteStore>> {
        self.replica.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn stored(&self) -> Vec<BlobHash> {
        self.blobs.list().into_iter().map(|(h, _)| h).collect()
    }

    /// Whether a recording names the blob.
    fn named(&self, hash: &BlobHash) -> Result<bool, ApiError> {
        self.lock().blob_shared(hash).map_err(store_failed)
    }

    /// Deletes those of the blobs, complete or partial, no recording names any
    /// more. The replica forgets that it had them, so it asks for one again
    /// when a new recording names it. A complete file this replica never knew
    /// stays: beside a database that was lost, it may be the only copy of
    /// audio whose recordings are still to come.
    fn drop_unnamed(&self, blobs: impl IntoIterator<Item = BlobHash>) {
        let _filing = self.filing.lock().unwrap_or_else(|p| p.into_inner());
        let mut r = self.lock();
        for h in blobs {
            let left_over = (|| {
                let known = !self.blobs.is_complete(&h) || r.blob_state(&h)? == Some(BlobState::Present);
                Ok::<_, SqliteError>(known && !r.blob_shared(&h)?)
            })();
            let dropped = left_over.and_then(|left| {
                if left {
                    self.blobs.remove(&h);
                    r.blob_lost(&h)?;
                }
                Ok(())
            });
            if let Err(e) = dropped {
                log::warn!("collection: blob {h}: {e}");
            }
        }
    }

    fn sync_round(&self, req: SyncRequest) -> Result<SyncResponse, ApiError> {
        let (resp, purged) = {
            let mut r = self.lock();
            let (resp, report) = r.handle_sync_report(req, nurvoice_sync::now_ms()).map_err(store_failed)?;
            let mut purged = false;
            for rec in &report.changed {
                purged = purged || r.recording(*rec).map_err(store_failed)?.is_some_and(|s| s.is_purged());
            }
            if report.applied > 0 {
                self.arrived.send_modify(|n| *n += 1);
            }
            (resp, purged)
        };
        if purged {
            self.drop_unnamed(self.stored());
        }
        Ok(resp)
    }

    fn store_sync(&self, item: &ArchiveItem<'_>) -> Result<Option<Uid>, ApiError> {
        let job = item.job;
        if job.foreign_client().is_some() && job.request.recording.is_some() {
            return Err(ApiError::new(
                ErrorCode::Forbidden,
                "only the user's own devices may add to a recording",
            ));
        }
        let filed = self.file(item).map_err(|e| {
            log::warn!("collection: storing job {}: {e}", job.id);
            ApiError::new(ErrorCode::Internal, "the collection could not store the job")
        });
        // its recording was purged before, or did not come about
        self.drop_unnamed([job.audio.hash]);
        self.arrived.send_modify(|n| *n += 1);
        filed
    }

    fn file(&self, item: &ArchiveItem<'_>) -> Result<Option<Uid>, String> {
        let job = item.job;
        let res = item.result;
        let now = nurvoice_sync::now_ms();
        let segments: Vec<TimedText> = res
            .segments
            .iter()
            .map(|s| TimedText {
                start_ms: (s.start.max(0.0) * 1000.0) as u64,
                end_ms: (s.end.max(0.0) * 1000.0) as u64,
                text: s.text.trim().to_string(),
                speaker: s.speaker,
                track: None,
            })
            .collect();
        let model = res.model.clone().unwrap_or_else(|| "server".into());
        let language = Some(res.language.clone()).filter(|l| !l.is_empty());
        let new_recording = job.request.recording.is_none() && job.request.archive;
        let _filing = self.filing.lock().unwrap_or_else(|p| p.into_inner());
        if new_recording {
            // before the replica is locked: a finished blob reports to it
            self.blobs
                .put_whole(&job.audio.hash, &job.audio.bytes)
                .map_err(|e| e.message)?;
        }
        let mut r = self.lock();
        // the uids come from the job: filed twice (a router moved the job to
        // another node while this one still ran), it merges into one; a
        // foreign client's jobs in a space of their own
        let scope = job.uid_scope();
        let job_uid = |label: &str| {
            nurvoice_sync::job_uid(Uid::from_bytes(*job.id.as_bytes()), &format!("{scope}{label}"))
        };
        let transcript = job_uid("transcript");
        let (recording, tracks) = match job.request.recording {
            Some(rec) => (rec, Vec::new()),
            None if new_recording => {
                let rec = job_uid("recording");
                let track = job_uid("track0");
                // each op goes in on its own: filed again after a failure
                // between them, only what is missing follows
                let state = r.recording(rec).map_err(|e| e.to_string())?.unwrap_or_default();
                if state.is_purged() {
                    return Ok(Some(rec));
                }
                let audio = &job.audio;
                let len = audio.bytes.len() as u64;
                let duration_ms = (res.duration.max(0.0) * 1000.0) as u64;
                if state.created.is_none() {
                    r.record(
                        rec,
                        OpBody::RecordingCreated {
                            kind: job.request.kind.unwrap_or(RecordingKind::Memo),
                            started_ms: now.saturating_sub(duration_ms),
                            duration_ms,
                            language: None,
                            source: job.source.clone(),
                        },
                        now,
                    )
                    .map_err(|e| e.to_string())?;
                }
                if !state.tracks.contains_key(&track) {
                    let blob = BlobRef {
                        hash: audio.hash,
                        size: len,
                        mime: audio
                            .content_type
                            .clone()
                            .unwrap_or_else(|| "application/octet-stream".into()),
                    };
                    r.record(
                        rec,
                        OpBody::TrackAdded { track, blob, role: TrackRole::Imported, offset_ms: 0, label: None },
                        now,
                    )
                    .map_err(|e| e.to_string())?;
                    // the tag with the track: one removed later is not set again
                    if let Some(tag) = &job.source
                        && !state.has_tag(tag)
                    {
                        r.add_tag(rec, tag, now).map_err(|e| e.to_string())?;
                    }
                }
                (rec, vec![track])
            }
            None => return Ok(None),
        };
        if r
            .recording(recording)
            .map_err(|e| e.to_string())?
            .is_some_and(|s| s.transcripts.contains_key(&transcript))
        {
            return Ok(Some(recording));
        }
        r.record(
            recording,
            OpBody::TranscriptAdded {
                transcript,
                model,
                language,
                text: res.text.clone(),
                segments,
                tracks,
                elapsed_ms: None,
            },
            now,
        )
        .map_err(|e| e.to_string())?;
        Ok(Some(recording))
    }
}

impl ArchiveHook for Collection {
    fn store<'a>(&'a self, item: ArchiveItem<'a>) -> BoxFuture<'a, Result<Option<Uid>, ApiError>> {
        Box::pin(async move { crate::blobs::blocking(|| self.store_sync(&item)) })
    }
}

impl SyncStore for Collection {
    fn sync<'a>(&'a self, _from: &'a SyncCaller, req: SyncRequest) -> BoxFuture<'a, Result<SyncResponse, ApiError>> {
        Box::pin(async move { crate::blobs::blocking(|| self.sync_round(req)) })
    }

    fn arrivals(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        Some(self.arrived.subscribe())
    }
}

/// The blob files of the recordings here; any other hash is not stored.
impl BlobStore for Collection {
    fn stat<'a>(&'a self, hash: &'a BlobHash) -> BoxFuture<'a, Result<Option<BlobStat>, ApiError>> {
        Box::pin(async move {
            let here = crate::blobs::blocking(|| {
                let mut r = self.lock();
                if !r.blob_shared(hash)? {
                    return Ok(false);
                }
                // a file from before this database: nobody uploads it again
                if self.blobs.is_complete(hash) && r.blob_state(hash)? != Some(BlobState::Present) {
                    r.blob_stored(hash)?;
                }
                Ok(true)
            });
            if here.map_err(|e: SqliteError| store_failed(e))? { self.blobs.stat(hash).await } else { Ok(None) }
        })
    }

    fn append<'a>(
        &'a self,
        hash: &'a BlobHash,
        offset: u64,
        length: u64,
        data: Bytes,
    ) -> BoxFuture<'a, Result<BlobStat, ApiError>> {
        Box::pin(async move {
            if !crate::blobs::blocking(|| self.named(hash))? {
                return Err(ApiError::new(ErrorCode::NotFound, "no recording has this audio"));
            }
            let stat = self.blobs.append(hash, offset, length, data).await;
            // the recording may have been purged while the piece was written
            crate::blobs::blocking(|| self.drop_unnamed([*hash]));
            stat
        })
    }

    fn read<'a>(&'a self, hash: &'a BlobHash, offset: u64, max: usize) -> BoxFuture<'a, Result<Bytes, ApiError>> {
        Box::pin(async move {
            if !crate::blobs::blocking(|| self.named(hash))? {
                return Err(ApiError::new(ErrorCode::NotFound, "blob not found"));
            }
            self.blobs.read(hash, offset, max).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoice_node::{Audio, ClientInfo, Progress, TranscribeJob};
    use nurvoice_proto::api::{JobClass, JobId, TranscriptionRequest, TranscriptionVerbose};

    fn job(id: JobId, client: Option<ClientInfo>, recording: Option<Uid>) -> TranscribeJob {
        TranscribeJob {
            id,
            batch: 1,
            class: JobClass::Own,
            request: TranscriptionRequest {
                archive: recording.is_none(),
                recording,
                job_id: Some(id),
                ..Default::default()
            },
            audio: Audio::new(Bytes::from_static(b"audio"), None, Some("audio/ogg".into())),
            source: client.as_ref().map(|c| c.id.clone()),
            progress: Progress::default(),
            client,
            meter: None,
        }
    }

    fn said(text: &str) -> TranscriptionVerbose {
        TranscriptionVerbose {
            task: "transcribe".into(),
            language: "de".into(),
            duration: 1.0,
            text: text.into(),
            segments: Vec::new(),
            words: None,
            model: None,
            job_id: None,
            recording: None,
        }
    }

    #[tokio::test]
    async fn a_foreign_client_files_in_a_uid_space_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = Arc::new(FileBlobs::open(&dir.path().join("blobs")).unwrap());
        let c = Collection::open(dir.path(), DeviceId::from_bytes([9; 16]), blobs).unwrap();
        let id = JobId::new();
        let own = job(id, Some(ClientInfo::own("iphone")), None);
        let mine = store(&c, &own, "meins").await.unwrap().unwrap();

        // the same job id from a foreign service: a recording of its own,
        // under the uid a NurVoice node files the same job with
        let n8n = ClientInfo::foreign("n8n");
        let foreign = job(id, Some(n8n.clone()), None);
        let theirs = store(&c, &foreign, "fremd").await.unwrap().unwrap();
        assert_ne!(theirs, mine, "a chosen job id does not reach another recording");
        let job_uid = Uid::from_bytes(*id.as_bytes());
        assert_eq!(mine, nurvoice_sync::job_uid(job_uid, "recording"));
        assert_eq!(theirs, nurvoice_sync::job_uid(job_uid, "n8n/recording"));

        // nothing goes onto a recording of the user
        let onto = job(JobId::new(), Some(n8n), Some(mine));
        let e = store(&c, &onto, "angehängt").await.unwrap_err();
        assert_eq!(e.code, ErrorCode::Forbidden);
        let own_onto = job(JobId::new(), Some(ClientInfo::own("laptop")), Some(mine));
        assert_eq!(store(&c, &own_onto, "zweite").await.unwrap(), Some(mine));

        let r = c.replica().lock().unwrap_or_else(|p| p.into_inner());
        let texts = |rec: Uid| -> Vec<String> {
            let s = r.recording(rec).unwrap().unwrap();
            let mut t: Vec<String> = s.transcripts.values().map(|t| t.text.clone()).collect();
            t.sort();
            t
        };
        assert_eq!(texts(mine), ["meins", "zweite"]);
        assert_eq!(texts(theirs), ["fremd"]);
    }

    #[tokio::test]
    async fn a_job_filed_again_after_a_half_filing_gets_its_track_and_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = Arc::new(FileBlobs::open(&dir.path().join("blobs")).unwrap());
        let c = Collection::open(dir.path(), DeviceId::from_bytes([9; 16]), blobs).unwrap();
        let id = JobId::new();
        let rec = nurvoice_sync::job_uid(Uid::from_bytes(*id.as_bytes()), "recording");
        // the first filing stopped after the recording itself
        c.replica()
            .lock()
            .unwrap()
            .record(
                rec,
                OpBody::RecordingCreated {
                    kind: RecordingKind::Memo,
                    started_ms: 1,
                    duration_ms: 1000,
                    language: None,
                    source: None,
                },
                nurvoice_sync::now_ms(),
            )
            .unwrap();
        let j = job(id, Some(ClientInfo::own("iphone")), None);
        assert_eq!(store(&c, &j, "endlich").await.unwrap(), Some(rec));
        assert_eq!(store(&c, &j, "endlich").await.unwrap(), Some(rec), "and once more changes nothing");
        let r = c.replica().lock().unwrap();
        let s = r.recording(rec).unwrap().unwrap();
        assert_eq!((s.tracks.len(), s.transcripts.len()), (1, 1));
        assert!(s.has_tag("iphone"));
        assert_eq!(r.version_vector().unwrap().get(&r.device()), 4, "created, track, tag, transcript; nothing twice");
    }

    /// A recording of the device 7 with `audio`, and its purge.
    fn recorded(audio: &[u8]) -> (Uid, BlobHash, Replica<SqliteStore>) {
        let mut r = Replica::open_with_device(SqliteStore::open_in_memory().unwrap(), DeviceId::from_bytes([7; 16])).unwrap();
        let now = nurvoice_sync::now_ms();
        let blob = BlobRef { hash: BlobHash::of(audio), size: audio.len() as u64, mime: "audio/mp4".into() };
        let (rec, _) = r.create_recording(RecordingKind::Memo, now, 1000, None, now).unwrap();
        r.add_track(rec, blob.clone(), TrackRole::Mic, 0, now).unwrap();
        (rec, blob.hash, r)
    }

    async fn upload(c: &Collection, from: &Replica<SqliteStore>) -> SyncResponse {
        let req = from.sync_request(Some(&c.lock().version_vector().unwrap()), None, None).unwrap();
        let from = SyncCaller { caller: nurvoice_node::Caller::Local, device: None };
        c.sync(&from, req).await.unwrap()
    }

    #[tokio::test]
    async fn the_audio_of_a_purged_recording_goes_and_comes_back_with_a_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let open = || {
            let blobs = Arc::new(FileBlobs::open(&dir.path().join("blobs")).unwrap());
            Collection::open(dir.path(), DeviceId::from_bytes([9; 16]), blobs).unwrap()
        };
        let audio = Bytes::from_static(b"the audio of one recording");
        let (len, now) = (audio.len() as u64, nurvoice_sync::now_ms());
        let (rec, hash, mut phone) = recorded(&audio);
        let c = open();
        // nobody named it yet
        assert_eq!(c.append(&hash, 0, len, audio.clone()).await.unwrap_err().code, ErrorCode::NotFound);
        assert_eq!(upload(&c, &phone).await.want_blobs, [hash]);
        assert!(c.append(&hash, 0, len, audio.clone()).await.unwrap().complete());
        assert_eq!(c.read(&hash, 0, 100).await.unwrap(), audio);
        // a second recording with the same audio keeps the file
        let (twin, _) = phone.create_recording(RecordingKind::Memo, now, 1000, None, now).unwrap();
        let blob = BlobRef { hash, size: len, mime: "audio/mp4".into() };
        phone.add_track(twin, blob.clone(), TrackRole::Mic, 0, now).unwrap();
        phone.purge(rec, now).unwrap();
        upload(&c, &phone).await;
        assert!(c.stat(&hash).await.unwrap().is_some());

        phone.purge(twin, now).unwrap();
        assert!(upload(&c, &phone).await.want_blobs.is_empty());
        assert!(c.stat(&hash).await.unwrap().is_none() && c.stored().is_empty());
        assert_eq!(c.read(&hash, 0, 100).await.unwrap_err().code, ErrorCode::NotFound);

        // shared again: asked for and stored anew, half of it this time
        let (again, _) = phone.create_recording(RecordingKind::Memo, now, 1000, None, now).unwrap();
        phone.add_track(again, blob, TrackRole::Mic, 0, now).unwrap();
        assert_eq!(upload(&c, &phone).await.want_blobs, [hash]);
        c.append(&hash, 0, len, audio.slice(..5)).await.unwrap();
        phone.purge(again, now).unwrap();
        upload(&c, &phone).await;
        assert!(c.stored().is_empty(), "a part of it goes too");

        // what an earlier version left behind goes with the next start
        c.blobs.put_whole(&hash, &audio).unwrap();
        drop(c);
        assert!(open().stored().is_empty() && !dir.path().join("blobs").join(hash.to_string()).exists());
    }

    #[tokio::test]
    async fn files_beside_a_lost_database_wait_for_their_recordings() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = Arc::new(FileBlobs::open(&dir.path().join("blobs")).unwrap());
        let audio = b"the only copy";
        let (rec, hash, mut phone) = recorded(audio);
        blobs.put_whole(&hash, audio).unwrap();
        let c = Collection::open(dir.path(), DeviceId::from_bytes([9; 16]), blobs).unwrap();
        // the purge of another recording arrives before its own does
        let (gone, now) = (Uid::new(), nurvoice_sync::now_ms());
        c.lock().add_tag(gone, "x", now).unwrap();
        let mut other = Replica::open_with_device(SqliteStore::open_in_memory().unwrap(), DeviceId::from_bytes([8; 16])).unwrap();
        other.purge(gone, now).unwrap();
        upload(&c, &other).await;
        assert!(c.lock().recording(gone).unwrap().unwrap().is_purged());
        assert!(c.stat(&hash).await.unwrap().is_none(), "nobody named it yet");
        assert_eq!(c.stored(), [hash]);
        upload(&c, &phone).await;
        assert!(c.stat(&hash).await.unwrap().unwrap().complete());
        assert!(upload(&c, &phone).await.want_blobs.is_empty());
        phone.purge(rec, nurvoice_sync::now_ms()).unwrap();
        upload(&c, &phone).await;
        assert!(c.stored().is_empty());
    }

    #[tokio::test]
    async fn a_job_filed_again_after_its_recording_was_purged_leaves_no_audio() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = Arc::new(FileBlobs::open(&dir.path().join("blobs")).unwrap());
        let c = Collection::open(dir.path(), DeviceId::from_bytes([9; 16]), blobs).unwrap();
        let j = job(JobId::new(), Some(ClientInfo::own("iphone")), None);
        let rec = store(&c, &j, "eins").await.unwrap().unwrap();
        assert_eq!(c.stored(), [j.audio.hash]);
        c.lock().purge(rec, nurvoice_sync::now_ms()).unwrap();
        assert_eq!(store(&c, &j, "eins").await.unwrap(), Some(rec));
        assert!(c.stored().is_empty());
    }

    async fn store(c: &Collection, j: &TranscribeJob, text: &str) -> Result<Option<Uid>, ApiError> {
        let res = said(text);
        c.store(ArchiveItem { job: j, result: &res }).await
    }
}
