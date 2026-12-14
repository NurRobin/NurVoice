//! The testers of a node: guests with a token of their own each, so that
//! one of them can be revoked without touching the others or the clients
//! of `[[tokens]]`. `nurvoice-server tester add|revoke|list` edits the
//! table; the running server reads it again whenever the file changed
//! ([`crate::tokens::ConfigTokens`]).
//!
//! The table (`testers.toml` in the data directory unless `[testers] file`
//! says otherwise) holds each tester's name, the SHA-256 of its token and
//! when it was added. The token itself exists only in the pairing ticket
//! that `tester add` prints once.
//!
//! A tester's client id is its name plus the first digits of its token
//! hash (`alex.3fa9c1`). Jobs, push targets and the day's audio are kept
//! under that id, so a name given out again never finds what its earlier
//! holder left. A revoked id stays in the table for a while: the server
//! forgets what it kept under it also when it was not running at the time.
//!
//! While the table cannot be read (broken by hand, written as a user the
//! server cannot read from) no tester gets in.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use nurvoice_proto::sync::BlobHash;
use serde::{Deserialize, Serialize};

const HEADER: &str = "# Written by `nurvoice-server tester add|revoke`; edit it with those.\n\
                      # It holds the SHA-256 of each tester's token, never a token.\n\n";

/// A revoked id is named in the table this long.
const REMEMBER_REVOKED_SECS: u64 = 30 * 24 * 3600;

const MAX_NAME: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tester {
    pub name: String,
    /// 64 hex digits.
    pub token_sha256: String,
    /// Unix seconds.
    pub added: u64,
}

impl Tester {
    /// The client id the node knows this tester by (see the module comment).
    pub fn client_id(&self) -> String {
        format!("{}.{}", self.name, &self.token_sha256[..6])
    }

    pub fn hash(&self) -> BlobHash {
        BlobHash::parse(&self.token_sha256).expect("checked when the table was read")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Revoked {
    /// The client id the tester had.
    pub id: String,
    /// Unix seconds.
    pub revoked: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TableFile {
    #[serde(default, rename = "tester", skip_serializing_if = "Vec::is_empty")]
    testers: Vec<Tester>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    revoked: Vec<Revoked>,
}

/// The table of testers, as read from its file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TesterTable {
    path: PathBuf,
    file: TableFile,
}

/// A name is part of a client id that shows up in logs and file names:
/// lower-case letters, digits, `-` and `_`, starting with a letter or digit.
pub fn check_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= MAX_NAME
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if !ok {
        bail!(
            "tester name {name:?}: 1 to {MAX_NAME} characters of a-z, 0-9, - and _, \
             starting with a letter or digit"
        );
    }
    Ok(())
}

/// A fresh token: 256 random bits as 52 base32 characters.
pub fn new_token() -> Result<String> {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).map_err(|e| anyhow::anyhow!("system random source: {e}"))?;
    Ok(nurvoice_proto::base32::encode(&b).to_ascii_lowercase())
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Holds the table for one command, from reading it to writing it. Two
/// commands at once would each write what they read: an `add` could bring
/// back a tester a `revoke` just took out.
#[derive(Debug)]
pub struct TableLock(#[allow(dead_code)] std::fs::File);

/// Takes the lock of the table at `table` (a file next to it), waiting for
/// another command that holds it. Released when the value is dropped.
pub fn lock(table: &Path) -> Result<TableLock> {
    let mut path = table.as_os_str().to_owned();
    path.push(".lock");
    let path = PathBuf::from(path);
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    file.lock()
        .with_context(|| format!("locking {}", path.display()))?;
    Ok(TableLock(file))
}

impl TesterTable {
    /// Reads the table at `path`; a missing file is an empty table.
    pub fn load(path: &Path) -> Result<Self> {
        let file = match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str::<TableFile>(&text)
                .with_context(|| path.display().to_string())?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => TableFile::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let mut names = HashSet::new();
        for t in &file.testers {
            check_name(&t.name).with_context(|| path.display().to_string())?;
            if BlobHash::parse(&t.token_sha256).is_err() {
                bail!(
                    "{}: token_sha256 of tester {:?}: 64 hex digits",
                    path.display(),
                    t.name
                );
            }
            if !names.insert(t.name.as_str()) {
                bail!("{}: tester {:?} is there twice", path.display(), t.name);
            }
        }
        Ok(Self {
            path: path.to_path_buf(),
            file,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn testers(&self) -> &[Tester] {
        &self.file.testers
    }

    pub fn revoked(&self) -> &[Revoked] {
        &self.file.revoked
    }

    pub fn get(&self, name: &str) -> Option<&Tester> {
        self.file.testers.iter().find(|t| t.name == name)
    }

    /// Adds `name` with a fresh token and returns that token: the one
    /// moment it exists outside the tester's device. Only its hash goes
    /// into the table. `taken` are the client ids of `[[tokens]]`.
    pub fn add(&mut self, name: &str, taken: &[&str], now: u64) -> Result<String> {
        check_name(name)?;
        if self.get(name).is_some() {
            bail!("tester {name:?} exists; revoke it first to give it a new token");
        }
        let token = new_token()?;
        let tester = Tester {
            name: name.to_string(),
            token_sha256: BlobHash::of(token.as_bytes()).to_string(),
            added: now,
        };
        if taken.contains(&tester.client_id().as_str()) || taken.contains(&name) {
            bail!("{name:?} is a client of [[tokens]]; pick another name");
        }
        self.file.testers.push(tester);
        Ok(token)
    }

    /// Takes `name` out and notes its client id as revoked. Nobody else in
    /// the table is touched.
    pub fn revoke(&mut self, name: &str, now: u64) -> Result<Tester> {
        let at = self
            .file
            .testers
            .iter()
            .position(|t| t.name == name)
            .ok_or_else(|| anyhow::anyhow!("no tester {name:?}"))?;
        let gone = self.file.testers.remove(at);
        self.file.revoked.push(Revoked {
            id: gone.client_id(),
            revoked: now,
        });
        Ok(gone)
    }

    /// Writes the table (owner-only, atomically), without the revoked ids
    /// that are older than a month.
    pub fn save(&mut self, now: u64) -> Result<()> {
        self.file
            .revoked
            .retain(|r| now.saturating_sub(r.revoked) < REMEMBER_REVOKED_SECS);
        let body = toml::to_string(&self.file).context("writing the testers table")?;
        nurvoice_net::keys::write_private(&self.path, format!("{HEADER}{body}").as_bytes())
            .with_context(|| format!("writing {}", self.path.display()))
    }
}

/// `YYYY-MM-DD` (UTC) of a Unix time, for listings.
pub fn utc_date(unix: u64) -> String {
    // civil-from-days, with the era starting on 0000-03-01
    let z = (unix / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(dir: &Path) -> TesterTable {
        TesterTable::load(&dir.join("testers.toml")).unwrap()
    }

    #[test]
    fn adding_writes_the_hash_and_never_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = table(dir.path());
        assert!(t.testers().is_empty(), "no file yet: an empty table");
        let alex = t.add("alex", &["appreview"], 1_765_500_000).unwrap();
        let sam = t.add("sam", &["appreview"], 1_765_500_100).unwrap();
        assert_ne!(alex, sam);
        assert_eq!(alex.len(), 52, "256 bits in base32");
        t.save(1_765_500_100).unwrap();

        let text = std::fs::read_to_string(t.path()).unwrap();
        assert!(!text.contains(&alex) && !text.contains(&sam), "{text}");
        assert!(text.contains(&BlobHash::of(alex.as_bytes()).to_string()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(t.path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "the owner's alone");
        }
        let again = table(dir.path());
        assert_eq!(again, t);
        let a = again.get("alex").unwrap();
        assert_eq!(a.hash(), BlobHash::of(alex.as_bytes()));
        assert_eq!(a.client_id(), format!("alex.{}", &a.token_sha256[..6]));
    }

    #[test]
    fn names_are_checked_and_taken_only_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = table(dir.path());
        t.add("alex", &[], 1).unwrap();
        assert!(t.add("alex", &[], 2).is_err(), "a second token needs a revoke first");
        assert!(t.add("appreview", &["appreview"], 2).is_err(), "a client of [[tokens]]");
        for bad in ["", "Alex", "al ex", "-alex", "a.b", "../x", &"a".repeat(33)] {
            assert!(t.add(bad, &[], 2).is_err(), "{bad:?}");
        }
        for good in ["a", "mia_2", "sam-k", &"a".repeat(32)] {
            t.add(good, &[], 2).unwrap();
        }
        assert_eq!(t.testers().len(), 5);
    }

    #[test]
    fn revoking_takes_out_only_that_tester() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = table(dir.path());
        for name in ["alex", "sam", "mia"] {
            t.add(name, &[], 10).unwrap();
        }
        t.save(10).unwrap();
        let before = table(dir.path());

        let mut t = table(dir.path());
        assert!(t.revoke("nobody", 20).is_err());
        let gone = t.revoke("sam", 20).unwrap();
        t.save(20).unwrap();
        let after = table(dir.path());
        assert!(after.get("sam").is_none());
        for name in ["alex", "mia"] {
            assert_eq!(after.get(name), before.get(name), "{name} is as it was");
        }
        assert_eq!(after.revoked(), [Revoked { id: gone.client_id(), revoked: 20 }]);

        // the name again is another client, with another token
        let mut t = table(dir.path());
        t.add("sam", &[], 30).unwrap();
        assert_ne!(t.get("sam").unwrap().client_id(), gone.client_id());
        // a revoked id is named for a month, then dropped
        t.save(20 + REMEMBER_REVOKED_SECS - 1).unwrap();
        assert_eq!(table(dir.path()).revoked().len(), 1);
        t.save(20 + REMEMBER_REVOKED_SECS).unwrap();
        assert!(table(dir.path()).revoked().is_empty());
        assert_eq!(table(dir.path()).testers().len(), 3);
    }

    #[test]
    fn one_command_at_a_time_has_the_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("testers.toml");
        let held = lock(&path).unwrap();
        // another command (its own open file) has to wait
        let other = std::fs::File::open(dir.path().join("testers.toml.lock")).unwrap();
        assert!(other.try_lock().is_err());
        drop(held);
        other.try_lock().unwrap();
        drop(other);

        // read, change and write under the lock: none of many is lost
        let adds: Vec<_> = (0..16)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let _lock = lock(&path).unwrap();
                    let mut t = TesterTable::load(&path).unwrap();
                    t.add(&format!("tester{i}"), &[], 1).unwrap();
                    t.save(1).unwrap();
                })
            })
            .collect();
        for a in adds {
            a.join().unwrap();
        }
        assert_eq!(table(dir.path()).testers().len(), 16);
    }

    #[test]
    fn a_broken_table_is_an_error_not_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("testers.toml");
        let entry = |name: &str, hash: &str| {
            format!("[[tester]]\nname = \"{name}\"\ntoken_sha256 = \"{hash}\"\nadded = 1\n")
        };
        let hash = "ab".repeat(32);
        for text in [
            "[[tester]]\nname = \"alex\"\n".to_string(),
            entry("alex", "abc"),
            entry("Alex", &hash),
            format!("{}{}", entry("alex", &hash), entry("alex", &hash)),
            format!("{}token = \"plain\"\n", entry("alex", &hash)),
        ] {
            std::fs::write(&path, &text).unwrap();
            assert!(TesterTable::load(&path).is_err(), "{text}");
        }
        std::fs::write(&path, entry("alex", &hash)).unwrap();
        assert_eq!(TesterTable::load(&path).unwrap().testers().len(), 1);
    }

    #[test]
    fn dates() {
        assert_eq!(utc_date(0), "1970-01-01");
        assert_eq!(utc_date(951_782_400), "2000-02-29");
        assert_eq!(utc_date(1_765_497_600), "2025-12-12");
        assert_eq!(utc_date(1_798_761_599), "2026-12-31");
    }
}
