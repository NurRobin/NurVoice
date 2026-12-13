//! The collection role: a full replica of the archive on the server
//! (nurvoice-sync over SQLite plus the blob directory), off by default.
//!
//! Sync rounds go to the replica ([`nurvoice_node::ReplicaSync`]); a blob
//! that finished uploading is reported to it, so it stops asking for it.
//! Jobs with `archive=true` become a recording with the audio as its track
//! and the result as a transcript version; jobs with `recording=<uid>` add
//! a transcript version to that recording.

use std::path::Path;
use std::sync::{Arc, Mutex};

use nurvoice_node::{ArchiveHook, ArchiveItem, BoxFuture, ReplicaSync};
use nurvoice_proto::api::{ApiError, ErrorCode};
use nurvoice_proto::sync::{BlobRef, DeviceId, OpBody, RecordingKind, TimedText, TrackRole, Uid};
use nurvoice_sync::{Replica, SqliteStore};

use crate::blobs::FileBlobs;

pub type SharedReplica = Arc<Mutex<Replica<SqliteStore>>>;

pub struct Collection {
    replica: SharedReplica,
    blobs: Arc<FileBlobs>,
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
        Ok(Self { replica, blobs })
    }

    pub fn replica(&self) -> &SharedReplica {
        &self.replica
    }

    pub fn sync_store(&self) -> ReplicaSync<SqliteStore> {
        ReplicaSync::shared(self.replica.clone())
    }

    fn store_sync(&self, item: &ArchiveItem<'_>) -> Result<Option<Uid>, ApiError> {
        let job = item.job;
        if job.foreign_client().is_some() && job.request.recording.is_some() {
            return Err(ApiError::new(
                ErrorCode::Forbidden,
                "only the user's own devices may add to a recording",
            ));
        }
        self.file(item).map_err(|e| {
            log::warn!("collection: storing job {}: {e}", job.id);
            ApiError::new(ErrorCode::Internal, "the collection could not store the job")
        })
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
        if new_recording {
            // before the replica is locked: a finished blob reports to it
            self.blobs
                .put_whole(&job.audio.hash, &job.audio.bytes)
                .map_err(|e| e.message)?;
        }
        let mut r = self.replica.lock().unwrap_or_else(|p| p.into_inner());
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

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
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

    async fn store(c: &Collection, j: &TranscribeJob, text: &str) -> Result<Option<Uid>, ApiError> {
        let res = said(text);
        c.store(ArchiveItem { job: j, result: &res }).await
    }
}
