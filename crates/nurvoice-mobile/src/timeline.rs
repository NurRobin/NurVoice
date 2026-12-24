//! Local projection with one-way snapshots to own desktops. Never a sync op.
use crate::MobileError;
use crate::app::{NurVoiceCore, conn, storage};
use crate::types::{NetworkConditions, NetworkKind, PathKind, PreviewStep, Via};
use nurvoice_proto::api::{Job, JobState};
use nurvoice_proto::sync::{DeviceId, PhoneTimeline, TIMELINE_BATCH, Uid};
use nurvoice_proto::timeline::{Network, Reason, Route, Station, Timeline, Transfer};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

fn read(db: &Connection, key: &str) -> Result<Timeline, MobileError> {
    let json: String = db
        .query_row(
            "SELECT timeline FROM m_recordings WHERE uid = ?1",
            [key],
            |r| r.get(0),
        )
        .map_err(storage)?;
    serde_json::from_str(&json).map_err(storage)
}

/// The replica lock serializes changes. Missing diagnostics must not cost
/// the user their recording or force another upload.
pub(crate) fn update(db: &Connection, key: &str, change: impl FnOnce(&mut Timeline)) {
    let write = || -> Result<(), MobileError> {
        let mut t = read(db, key)?;
        let before = t.clone();
        change(&mut t);
        if t != before {
            db.execute(
                "UPDATE m_recordings SET timeline = ?2 WHERE uid = ?1",
                params![key, serde_json::to_string(&t).map_err(storage)?],
            )
            .map_err(storage)?;
        }
        Ok(())
    };
    if let Err(e) = write() {
        log::warn!("timeline: {e}");
    }
}

/// Called only after an authenticated sync round advertised support. A
/// concurrent change keeps its row dirty, including a late job response.
pub(crate) fn outgoing(
    db: &Connection,
    to: DeviceId,
    offset_ms: i64,
) -> rusqlite::Result<Vec<PhoneTimeline>> {
    let mut statement = db.prepare(
        "SELECT uid, timeline FROM m_recordings WHERE deleted = 0 AND timeline != '[]'
         AND (origin IS NULL OR origin NOT LIKE ?3)
         AND NOT EXISTS (SELECT 1 FROM m_timeline_sent WHERE recording = m_recordings.uid AND device = ?1)
         ORDER BY started_ms DESC LIMIT ?2",
    )?;
    let rows = statement.query_map(params![to.to_string(), TIMELINE_BATCH as i64, crate::store::KEPT_HERE], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (key, json) = row?;
        if let (Ok(recording), Ok(events)) = (Uid::parse(&key), serde_json::from_str(&json)) {
            out.push(PhoneTimeline {
                recording,
                events,
                offset_ms,
            });
        }
    }
    Ok(out)
}

pub(crate) fn sent(db: &Connection, to: DeviceId, snapshots: &[PhoneTimeline]) {
    for snapshot in snapshots {
        if let Ok(json) = serde_json::to_string(&snapshot.events) {
            let _ = db.execute(
                "INSERT OR IGNORE INTO m_timeline_sent(recording, device)
                 SELECT uid, ?1 FROM m_recordings WHERE uid = ?2 AND timeline = ?3
                 AND EXISTS (SELECT 1 FROM m_nodes WHERE device = ?1)",
                params![to.to_string(), snapshot.recording.to_string(), json],
            );
        }
    }
}

/// Per queue item, not per recording: pieces can upload concurrently over
/// different paths. Kept across background suspension and app restarts.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Timing {
    route: Option<Route>,
    start: Option<Station>,
    ack: Option<u64>,
    delivered: Option<u64>,
    anchor: Option<Anchor>,
    pub(crate) via_sync: bool,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Anchor {
    pc: u64,
    phone: u64,
    reliable: bool,
}

impl Timing {
    pub(crate) fn load(db: &Connection, item: i64) -> Self {
        db.query_row("SELECT timing FROM m_queue WHERE id=?1", [item], |r| {
            r.get::<_, String>(0)
        })
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
    }

    pub(crate) fn save(&self, db: &Connection, item: i64) {
        if let Ok(json) = serde_json::to_string(self)
            && let Err(e) = db.execute(
                "UPDATE m_queue SET timing=?2 WHERE id=?1",
                params![item, json],
            )
        {
            log::warn!("job timing: {e}");
        }
    }

    /// When the upload's first bytes moved (phone clock), if they did.
    pub(crate) fn started_ms(&self) -> Option<u64> {
        self.start.map(|s| s.at_ms)
    }

    pub(crate) fn planned(event: Station) -> Self {
        Self {
            route: event.transfer.map(|t| t.route),
            ..Self::default()
        }
    }

    pub(crate) fn start(&mut self, t: &mut Timeline, mut event: Station) {
        if self.start.is_some() || self.ack.is_some() {
            return;
        }
        if let (Some(route), Some(transfer)) = (self.route, &mut event.transfer) {
            transfer.route = route;
        }
        self.start = Some(event);
        t.push(event);
    }

    pub(crate) fn uploaded(&mut self, t: &mut Timeline, fallback: Station) {
        if self.ack.is_some() {
            return;
        }
        // A background task may finish without a progress callback.
        self.start(t, fallback);
        let mut ack = Station::now(Reason::Uploaded);
        ack.transfer = self.start.and_then(|s| s.transfer);
        self.ack = Some(ack.at_ms);
        t.push(ack);
    }

    pub(crate) fn deliver(&mut self, t: &mut Timeline, via_sync: bool) {
        if self.delivered.is_none() {
            let event = Station::now(Reason::Delivered);
            self.delivered = Some(event.at_ms);
            self.via_sync = via_sync;
            t.push(event);
        }
    }

    /// Estimate when the PC accepted the job, bounded by the request and its
    /// answer minus known processing time. Keep that mapping for later polls.
    /// A mailbox acknowledgement does not bound when the PC saw the job.
    pub(crate) fn merge_job(&mut self, t: &mut Timeline, job: &Job, received: u64) {
        let mut events = job.timeline.events().to_vec();
        if events.is_empty() {
            events.push(Station::at(Reason::Arrived, job.created_ms));
            if let Some(ms) = job.started_ms {
                events.push(Station::at(Reason::Transcribing, ms));
            }
            if let Some(ms) = job.finished_ms {
                let reason = match job.state {
                    JobState::Done => Reason::Done,
                    JobState::Cancelled => Reason::Cancelled,
                    _ => Reason::Failed,
                };
                events.push(Station::at(reason, ms));
            }
        }
        events.retain(|s| s.reason != Reason::Delivered);
        let limit = self.delivered.unwrap_or(received);
        let end = events
            .iter()
            .map(|s| s.at_ms)
            .max()
            .unwrap_or(job.created_ms);
        let latest = limit.saturating_sub(end.saturating_sub(job.created_ms));
        if self.anchor.is_none_or(|a| a.pc != job.created_ms) {
            let direct = self.route != Some(Route::Bridge);
            let earliest = self.start.map(|s| s.at_ms);
            let upper = self.ack.filter(|_| direct).unwrap_or(latest).min(latest);
            let reliable = direct
                && self.ack.is_some()
                && earliest.is_some_and(|start| {
                    upper >= start && upper - start <= 2000 && self.ack != Some(start)
                });
            let phone = if reliable {
                earliest.unwrap().midpoint(upper)
            } else {
                upper
            };
            self.anchor = Some(Anchor {
                pc: job.created_ms,
                phone,
                reliable,
            });
        }
        let anchor = self.anchor.unwrap();
        for event in &mut events {
            let adjusted =
                i128::from(anchor.phone) + i128::from(event.at_ms) - i128::from(anchor.pc);
            event.pc_at_ms = Some(event.at_ms);
            event.at_ms = adjusted.clamp(0, i128::from(limit)) as u64;
            event.pc_clock_reliable = Some(anchor.reliable && adjusted <= i128::from(limit));
        }
        t.merge(&events.into());
    }
}

impl NurVoiceCore {
    pub(crate) fn upload_station(
        &self,
        via: Option<Via>,
        conditions: Option<&NetworkConditions>,
    ) -> Station {
        let route = if via == Some(Via::Bridge) {
            Route::Bridge
        } else {
            match self.route().map(|r| (r.path, r.iroh_direct)) {
                Some((PathKind::HomeNetwork, _)) => Route::Lan,
                Some((PathKind::Iroh, Some(false))) => Route::Relay,
                Some((PathKind::Iroh, None)) | None => Route::Unknown,
                _ => Route::Direct,
            }
        };
        let guard = self.conditions.lock().unwrap_or_else(|e| e.into_inner());
        let c = conditions.or(guard.as_ref());
        let network = match c.map(|n| n.network) {
            Some(NetworkKind::Wifi) => Network::Wifi,
            Some(NetworkKind::Cellular) => Network::Cellular,
            Some(NetworkKind::Wired) => Network::Wired,
            _ => Network::Other,
        };
        let mut event = Station::now(Reason::Upload);
        event.transfer = Some(Transfer {
            route,
            network,
            expensive: c.is_some_and(|n| n.expensive),
            constrained: c.is_some_and(|n| n.constrained),
        });
        event
    }
}

#[uniffi::export]
impl NurVoiceCore {
    /// A nil key selects the last non-trashed recording, independently of
    /// the current archive filters. Only the closed wire type is returned.
    pub fn recording_timeline(&self, recording: Option<String>) -> Result<String, MobileError> {
        let r = self.lock();
        let db = conn(&r);
        let key = match recording {
            Some(id) => id,
            None => match db.query_row("SELECT uid FROM m_recordings WHERE deleted = 0 ORDER BY started_ms DESC LIMIT 1", [], |row| row.get::<_, String>(0)).optional().map_err(storage)? {
                Some(key) => key,
                None => return Ok("[]".into()),
            },
        };
        serde_json::to_string(&read(db, &key)?).map_err(storage)
    }

    pub fn preview_station(&self, recording: String, step: PreviewStep) {
        let reason = match step {
            PreviewStep::Started => Reason::Preview,
            PreviewStep::Saved => Reason::PreviewDone,
            PreviewStep::Skipped => Reason::PreviewSkipped,
            PreviewStep::Failed => Reason::PreviewFailed,
            PreviewStep::Cancelled => Reason::PreviewCancelled,
        };
        update(conn(&self.lock()), &recording, |t| t.mark(reason));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoice_proto::api::JobId;

    #[test]
    fn snapshot_acknowledgements_are_per_device_and_version() {
        let mut db = Connection::open_in_memory().unwrap();
        crate::store::migrate(&mut db).unwrap();
        let key = Uid::new().to_string();
        let (a, b) = (DeviceId::new(), DeviceId::new());
        for device in [a, b] {
            db.execute(
                "INSERT INTO m_nodes(device, ticket, paired_ms) VALUES (?1, '', 0)",
                [device.to_string()],
            )
            .unwrap();
        }
        db.execute("INSERT INTO m_recordings(uid) VALUES (?1)", [&key])
            .unwrap();
        update(&db, &key, |t| t.mark(Reason::Saved));
        let pending = |device| outgoing(&db, device, 0).unwrap();
        let first = pending(a);
        assert_eq!(first.len(), 1);
        sent(&db, a, &first);
        assert_eq!(pending(b).len(), 1);
        sent(&db, b, &pending(b));
        assert!(pending(a).is_empty() && pending(b).is_empty());
        update(&db, &key, |t| t.mark(Reason::Delivered));
        sent(&db, a, &first); // stale acknowledgement after a local change
        assert_eq!((pending(a).len(), pending(b).len()), (1, 1));
        sent(&db, a, &pending(a));
        sent(&db, b, &pending(b));
        db.execute("DELETE FROM m_nodes WHERE device=?1", [a.to_string()])
            .unwrap();
        assert_eq!((pending(a).len(), pending(b).len()), (1, 0));
        db.execute("DELETE FROM m_recordings WHERE uid=?1", [key])
            .unwrap();
        let count: i64 = db
            .query_row("SELECT count(*) FROM m_timeline_sent", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn a_late_upload_then_polls_keep_the_first_clock_correction() {
        let mut timing = Timing {
            start: Some(Station::at(Reason::Upload, 1000)),
            ack: Some(2000),
            ..Default::default()
        };
        let mut report: Job = serde_json::from_value(serde_json::json!({
            "id": JobId::new(), "state": "queued", "class": "own", "created_ms": 600000
        }))
        .unwrap();
        let mut history = Timeline::default();
        timing.merge_job(&mut history, &report, 2000);
        report.started_ms = Some(601000);
        report.state = JobState::Running;
        timing.merge_job(&mut history, &report, 2100); // adjusted start would be 2500
        let before = history.clone();
        assert_eq!(before.events()[1].at_ms, 2100);
        timing.merge_job(&mut history, &report, 3500);
        assert_eq!(history, before);
        report.timeline = vec![
            Station::at(Reason::Arrived, 600000),
            Station::at(Reason::Transcribing, 601000),
        ]
        .into();
        timing.merge_job(&mut history, &report, 4100);
        assert_eq!(history, before);
    }

    #[test]
    fn skew_in_either_direction_does_not_change_peer_durations_or_repeat_reports() {
        for pc in [1_400_000_u64, 2_600_000] {
            for old in [false, true] {
                let mut timing = Timing {
                    start: Some(Station::at(Reason::Upload, 2_000_000)),
                    ack: Some(2_000_100),
                    ..Default::default()
                };
                let mut report: Job = serde_json::from_value(serde_json::json!({
                    "id": JobId::new(), "state": "done", "class": "own", "created_ms": pc,
                    "started_ms": pc+10, "finished_ms": pc+40
                }))
                .unwrap();
                if !old {
                    report.timeline = vec![
                        Station::at(Reason::Arrived, pc),
                        Station::at(Reason::Transcribing, pc + 10),
                        Station::at(Reason::Done, pc + 40),
                    ]
                    .into();
                }
                let mut timeline = Timeline::default();
                timing.merge_job(&mut timeline, &report, 2_000_100);
                timing.merge_job(&mut timeline, &report, 2_200_000);
                let events = timeline.events();
                assert_eq!(events.len(), 3);
                assert_eq!(events[0].at_ms, 2_000_030);
                assert_eq!(events[2].at_ms - events[1].at_ms, 30);
                assert!(events.iter().all(|e| e.pc_clock_reliable == Some(true)));
            }
        }
    }
}
