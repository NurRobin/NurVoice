//! The verified download of an update against a small HTTP server inside the
//! test, with the signed fixtures in tests/update (a key pair made for them
//! only): a good release installs, a changed file, a signature by another
//! key, a signature for another version and a release without signature
//! leave nothing behind. No request carries credentials.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nurvoice_models::update::{Asset, Channel, Fetch, Keys, Kind, Published, SUMS, SUMS_SIG, UpdateError, in_channel, list, private_dir};

const KEY: &str = "RWTIhra8cpYSLa471amxzyMsXwv7mT6+jPZ27DMYDveVVSzKvGbVy1pE";
const VERSION: &str = "0.2.0-dev.17+3fa2c1d";
const SETUP: &str = "NurVoice-0.2.0-dev.17-Setup.exe";

/// The fixtures carry the test key as dev key; the release key is the real one.
fn keys() -> Keys {
    Keys { release: nurvoice_models::update::PUBLIC_KEY.into(), dev: KEY.into() }
}

/// (path, Range start) of every request.
type RangeLog = Vec<(String, Option<usize>)>;

struct Server {
    base: String,
    /// path -> Authorization header seen (or "")
    seen: Arc<Mutex<Vec<(String, String)>>>,
    /// path -> (bytes after which an answer is cut off, how many more times)
    cuts: Arc<Mutex<HashMap<String, (usize, u32)>>>,
    /// (path, Range start) of every request
    ranges: Arc<Mutex<RangeLog>>,
}

fn server(files: HashMap<String, Vec<u8>>) -> Server {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(vec![]));
    let cuts: Arc<Mutex<HashMap<String, (usize, u32)>>> = Arc::default();
    let ranges: Arc<Mutex<RangeLog>> = Arc::default();
    let (files, log) = (Arc::new(files), seen.clone());
    let (cut_list, range_log) = (cuts.clone(), ranges.clone());
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            let (files, log) = (files.clone(), log.clone());
            let (cut_list, range_log) = (cut_list.clone(), range_log.clone());
            std::thread::spawn(move || {
                let mut r = BufReader::new(c.try_clone().unwrap());
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
                let mut auth = String::new();
                let mut range = None;
                loop {
                    let mut h = String::new();
                    if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(v) = h.strip_prefix("authorization: ").or_else(|| h.strip_prefix("Authorization: ")) {
                        auth = v.trim().to_string();
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        range = v.trim().trim_end_matches('-').parse::<usize>().ok();
                    }
                }
                log.lock().unwrap().push((path.clone(), auth.clone()));
                range_log.lock().unwrap().push((path.clone(), range));
                let mut c = c;
                match files.get(&path) {
                    Some(body) => {
                        let start = range.unwrap_or(0).min(body.len());
                        let rest = &body[start..];
                        if start > 0 {
                            let _ = write!(
                                c,
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len() - 1,
                                body.len(),
                                rest.len()
                            );
                        } else {
                            let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                        }
                        let mut cuts = cut_list.lock().unwrap();
                        let n = match cuts.get_mut(&path).filter(|(_, times)| *times > 0) {
                            Some((after, times)) => {
                                *times -= 1;
                                (*after).min(rest.len())
                            }
                            None => rest.len(),
                        };
                        drop(cuts);
                        let _ = c.write_all(&rest[..n]);
                    }
                    None => {
                        let _ = write!(c, "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    }
                }
            });
        }
    });
    Server { base, seen, cuts, ranges }
}

/// A private download folder below work/<name>, as the app makes them.
fn dir(work: &std::path::Path, name: &str) -> std::path::PathBuf {
    private_dir(&work.join(name)).unwrap()
}

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/tests/update/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

/// A release under /<dir>/ with the given files.
fn release(base: &str, dir: &str, version: &str, names: &[&str], files: &HashMap<String, Vec<u8>>) -> Published {
    Published {
        tag: "dev".into(),
        version: version.into(),
        page: format!("{base}/page"),
        dev: true,
        assets: names
            .iter()
            .map(|n| Asset {
                name: n.to_string(),
                size: files.get(&format!("/{dir}/{n}")).map_or(0, |b| b.len() as u64),
                download_url: format!("{base}/{dir}/{n}"),
            })
            .collect(),
    }
}

#[test]
fn only_a_signed_matching_file_is_kept() {
    let mut files = HashMap::new();
    for d in ["good", "changed", "other", "unsigned"] {
        files.insert(format!("/{d}/{SUMS}"), fixture(SUMS));
        files.insert(format!("/{d}/{SETUP}"), b"setup".to_vec());
    }
    files.insert(format!("/good/{SUMS_SIG}"), fixture(SUMS_SIG));
    files.insert(format!("/changed/{SUMS_SIG}"), fixture(SUMS_SIG));
    files.insert(format!("/changed/{SETUP}"), b"setuX".to_vec());
    files.insert(format!("/other/{SUMS_SIG}"), fixture("SHA256SUMS.other-key.minisig"));
    let s = server(files.clone());
    let all = [SUMS, SUMS_SIG, SETUP];
    let work = std::env::temp_dir().join(format!("nurvoice-update-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let cancel = AtomicBool::new(false);
    let f = Fetch;

    let good = release(&s.base, "good", VERSION, &all, &files);
    let a = Kind::WindowsSetup.pick(&good).unwrap().clone();
    let mut last = (0, 0);
    let v = f.verified(&good, &a, &keys(), &dir(&work, "good"), &cancel, &mut |d, t| last = (d, t)).unwrap();
    assert_eq!(std::fs::read(&v.path).unwrap(), b"setup");
    v.check(&v.path).unwrap();
    // changed after the check: the second hash before use catches it
    std::fs::write(&v.path, b"evil!").unwrap();
    assert!(matches!(v.check(&v.path), Err(UpdateError::Checksum(_))));
    assert_eq!(last, (5, 5));

    // the file differs from the signed list
    let changed = release(&s.base, "changed", VERSION, &all, &files);
    let changed_dir = dir(&work, "changed");
    let e = f.verified(&changed, Kind::WindowsSetup.pick(&changed).unwrap(), &keys(), &changed_dir, &cancel, &mut |_, _| {}).unwrap_err();
    assert!(matches!(e, UpdateError::Checksum(_)), "{e:?}");
    assert_eq!(std::fs::read_dir(&changed_dir).unwrap().count(), 0, "nothing left behind");

    // another key signed the list
    let other = release(&s.base, "other", VERSION, &all, &files);
    let e = f.verified(&other, Kind::WindowsSetup.pick(&other).unwrap(), &keys(), &dir(&work, "other"), &cancel, &mut |_, _| {}).unwrap_err();
    assert!(matches!(e, UpdateError::BadSignature(_)), "{e:?}");
    assert_eq!(std::fs::read_dir(work.join("other")).unwrap().flatten().flat_map(|d| std::fs::read_dir(d.path()).unwrap()).count(), 0, "nothing downloaded");

    // a signed list of 0.2.0-dev.17 offered as 0.2.0-dev.18
    let replay = release(&s.base, "good", "0.2.0-dev.18+0000000", &all, &files);
    assert!(matches!(f.verified(&replay, &a, &keys(), &dir(&work, "replay"), &cancel, &mut |_, _| {}), Err(UpdateError::WrongVersion { .. })));

    // no signature
    let unsigned = release(&s.base, "unsigned", VERSION, &[SUMS, SETUP], &files);
    assert!(matches!(f.verified(&unsigned, Kind::WindowsSetup.pick(&unsigned).unwrap(), &keys(), &dir(&work, "unsigned"), &cancel, &mut |_, _| {}), Err(UpdateError::Unsigned)));

    // the real release key does not accept the test key's signature
    // the same files as a tagged release: they need the release key
    let mut tagged = good.clone();
    tagged.dev = false;
    tagged.tag = "v0.2.0-dev.17".into();
    let e = f.verified(&tagged, &a, &keys(), &dir(&work, "realkey"), &cancel, &mut |_, _| {}).unwrap_err();
    assert!(matches!(e, UpdateError::BadSignature(_)), "{e:?}");

    // a dev-signed build passed off as a stable version is refused
    let stable = release(&s.base, "good", "1.0.0", &all, &files);
    let e = f.verified(&stable, &a, &keys(), &dir(&work, "stable"), &cancel, &mut |_, _| {}).unwrap_err();
    assert!(matches!(e, UpdateError::NotDev(_)), "{e:?}");

    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn a_broken_download_continues_where_it_broke() {
    let mut files = HashMap::new();
    files.insert(format!("/good/{SUMS}"), fixture(SUMS));
    files.insert(format!("/good/{SUMS_SIG}"), fixture(SUMS_SIG));
    files.insert(format!("/good/{SETUP}"), b"setup".to_vec());
    let s = server(files.clone());
    let setup_path = format!("/good/{SETUP}");
    // every answer breaks after 2 bytes, three times: more breaks in a row
    // than retries, but each one brought bytes
    s.cuts.lock().unwrap().insert(setup_path.clone(), (2, 3));
    let work = std::env::temp_dir().join(format!("nurvoice-update-resume-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let good = release(&s.base, "good", VERSION, &[SUMS, SUMS_SIG, SETUP], &files);
    let a = Kind::WindowsSetup.pick(&good).unwrap().clone();
    let v = Fetch
        .verified_retrying(&good, &a, &keys(), &dir(&work, "resume"), &AtomicBool::new(false), &mut |_, _| {}, 1, Duration::from_millis(10))
        .unwrap();
    assert_eq!(std::fs::read(&v.path).unwrap(), b"setup");
    let asked: Vec<Option<usize>> = s.ranges.lock().unwrap().iter().filter(|(p, _)| *p == setup_path).map(|(_, r)| *r).collect();
    assert_eq!(asked, [None, Some(2), Some(4)]);

    // no bytes at all: the retries run out and nothing stays
    s.cuts.lock().unwrap().insert(setup_path.clone(), (0, 10));
    let d = dir(&work, "dead");
    let e = Fetch.verified_retrying(&good, &a, &keys(), &d, &AtomicBool::new(false), &mut |_, _| {}, 2, Duration::from_millis(10)).unwrap_err();
    assert!(matches!(e, UpdateError::Release(_)), "{e:?}");
    assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0, "nothing left behind");
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn the_list() {
    let s = server(HashMap::new());
    let json = format!(
        r#"[{{"tag_name":"v0.1.0","name":"NurVoice v0.1.0","html_url":"https://example.com/r/v0.1.0","draft":false,"assets":[]}},
           {{"tag_name":"dev","name":"NurVoice dev {VERSION}","html_url":"https://example.com/r/dev","draft":false,"assets":[]}}]"#
    );
    let mut files = HashMap::new();
    files.insert("/repos/x/y/releases".to_string(), json.into_bytes());
    let s2 = server(files);
    let l = list(&format!("{}/repos/x/y/releases", s2.base), Duration::from_secs(5)).unwrap();
    assert_eq!(in_channel(&l, Channel::Stable).len(), 1);
    assert_eq!(in_channel(&l, Channel::Dev)[0].version, VERSION);
    // no credentials go out
    assert_eq!(s2.seen.lock().unwrap()[0].1, "");
    // a missing list: an error, not an empty one
    assert!(list(&format!("{}/repos/x/y/releases", s.base), Duration::from_secs(5)).is_err());
}
