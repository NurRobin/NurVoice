//! Kept on the local projection, never in the replicated recording.
use crate::MobileError;
use crate::app::{NurVoiceCore, conn, storage};
use crate::types::{NetworkKind, PathKind, Via};
use nurvoice_proto::timeline::{Network, Reason, Route, Station, Timeline, Transfer};
use rusqlite::{Connection, OptionalExtension, params};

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

impl NurVoiceCore {
    pub(crate) fn upload_station(&self, via: Option<Via>) -> Station {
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
        let c = guard.as_ref();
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

    pub fn preview_station(&self, recording: String, success: Option<bool>) {
        let reason = match success {
            None => Reason::Preview,
            Some(true) => Reason::PreviewDone,
            Some(false) => Reason::PreviewFailed,
        };
        update(conn(&self.lock()), &recording, |t| t.mark(reason));
    }
}
