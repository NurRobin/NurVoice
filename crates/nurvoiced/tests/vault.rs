//! Note folder: memos and gespräche become Markdown files with audio; what the
//! user changes in a file comes back (tags, title, notes, transcript as a new
//! version), a later transcription does not overwrite an edited transcript,
//! and files NurVoice cannot read or did not write are left alone.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use nurvoice_base::ai::Summary;
use nurvoice_base::audio::{RATE, Source};
use nurvoice_base::vault::read;
use nurvoiced::archive::{Archive, Kind};
use nurvoiced::asr::{AsrParams, Transcript};
use nurvoiced::config::Config;
use nurvoiced::vault::{Outcome, Vault, export, local_time, own_files, remove};

const FIRST: &str = "Morgen ziehen wir ins neue Büro und packen vorher die Kisten";

fn temp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("nurvoice-vault-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn tone(secs: f32) -> Vec<f32> {
    (0..(secs * RATE as f32) as usize).map(|i| (i as f32 * 0.07).sin() * 0.3).collect()
}

fn transcribe(a: &Archive, id: i64, text: &str) -> i64 {
    let t = Transcript { text: text.into(), segments: vec![], elapsed: Duration::from_millis(1) };
    let p = AsrParams { language: Some("de".into()), ..Default::default() };
    a.add_transcript(id, "large-v3-turbo", &p, &t, text).unwrap()
}

fn mic() -> Source {
    Source::Mic { target: None }
}

/// The note file of recording `id`, found by its id in the frontmatter.
fn note_of(root: &Path, id: i64) -> PathBuf {
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "md")
                && read(&std::fs::read_to_string(&p).unwrap()).ok().and_then(|r| r.id) == Some(id)
            {
                return p;
            }
        }
    }
    panic!("no note for {id} in {}", root.display())
}

fn row(a: &Archive, id: i64) -> nurvoiced::archive::RecordingRow {
    a.list(100).unwrap().into_iter().find(|r| r.id == id).unwrap()
}

/// What ffprobe says about container and codec, None without ffprobe.
fn probe(p: &Path) -> Option<(String, String)> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "format=format_name:stream=codec_name", "-of", "default=nw=1:nk=1"])
        .arg(p)
        .output()
        .ok()?;
    assert!(out.status.success(), "ffprobe {}: {}", p.display(), String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines();
    let codec = lines.next()?.to_string();
    let format = lines.next()?.to_string();
    Some((format, codec))
}

#[test]
fn memos_and_gespraeche_become_notes_and_edits_come_back() {
    let dir = temp("roundtrip");
    let a = Archive::open(&dir.join("archive")).unwrap();
    let memo = a.add_recording(Kind::Memo, 1, &[(mic(), tone(1.4))]).unwrap();
    transcribe(&a, memo, FIRST);
    let s = Summary { overview: "Umzug am Montag.".into(), action_items: vec!["Kisten packen".into()], open_questions: vec![] };
    let t1 = a.latest_transcript(memo).unwrap().unwrap().0;
    a.set_ai_notes(memo, t1, "Umzug ins neue Büro", Some(&s)).unwrap();
    let meeting = a.add_recording(Kind::Meeting, 1, &[(mic(), tone(1.0)), (Source::Desktop { sink: None }, tone(1.0))]).unwrap();
    let snippet = a.add_recording(Kind::Snippet, 1, &[(mic(), tone(0.5))]).unwrap();
    transcribe(&a, snippet, "kurzer Schnipsel für den Chat");

    let root = dir.join("NurVoice");
    let mut v = Vault::new(Archive::open(&dir.join("archive")).unwrap(), root.clone());
    v.startup(false).unwrap();

    // the memo: fixed name, frontmatter, title, transcript, summary, notes, audio
    let t = local_time(row(&a, memo).created_at);
    let stem = format!("{:04}-{:02}-{:02} {:02}{:02} memo", t.year, t.month, t.day, t.hour, t.minute);
    let path = root.join(format!("{:04}", t.year)).join(format!("{:02}", t.month)).join(format!("{stem}.md"));
    assert_eq!(note_of(&root, memo), path);
    let content = std::fs::read_to_string(&path).unwrap();
    for line in [
        &format!("id: {memo}\n"),
        "type: memo\n",
        &format!("date: {}\n", t.iso()),
        "duration: 1\n",
        "language: de\n",
        "model: large-v3-turbo\n",
        "status: done\n",
        "title: Umzug ins neue Büro\n",
        "tags: []\n",
        "versions: 1\n",
        "\n# Umzug ins neue Büro\n",
        &format!("![[{stem}.ogg]]\n"),
        &format!("## Transcript\n\n{FIRST}\n"),
        "## Summary\n\nUmzug am Montag.\n\n### Action items\n\n- [ ] Kisten packen\n",
        "## Notes\n",
    ] {
        assert!(content.contains(line), "{line:?} missing in\n{content}");
    }
    let ogg = root.join("audio").join(format!("{:04}", t.year)).join(format!("{:02}", t.month)).join(format!("{stem}.ogg"));
    let archived = &a.tracks(memo).unwrap()[0].path;
    assert_eq!(std::fs::read(&ogg).unwrap(), std::fs::read(archived).unwrap(), "the archive's Ogg Opus, copied as it is");
    match probe(&ogg) {
        Some((format, codec)) => assert_eq!((format.as_str(), codec.as_str()), ("ogg", "opus"), "{}", ogg.display()),
        None => eprintln!("ffprobe missing: container not checked"),
    }

    // the gespräch: the mix of its tracks embedded, the tracks next to it; no transcript yet
    let m = std::fs::read_to_string(note_of(&root, meeting)).unwrap();
    assert!(m.contains("type: meeting\n") && m.contains("status: queued\n") && m.contains("versions: 0\n"), "{m}");
    assert!(m.contains(" meeting.ogg]]\n") && !m.contains(" meeting mic.ogg]]") && !m.contains(" meeting desktop.ogg]]"), "{m}");
    let names: Vec<String> = walk(&root.join("audio")).iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
    for end in [" meeting.ogg", " meeting mic.ogg", " meeting desktop.ogg"] {
        assert!(names.iter().any(|n| n.ends_with(end)), "{end} missing in {names:?}");
    }
    assert!(m.contains("## Transcript\n\n\n## Notes\n"), "{m}");

    // schnipsel stay out of the folder; the overview is there
    let all: Vec<_> = walk(&root).into_iter().filter(|p| p.extension().is_some_and(|e| e == "md")).collect();
    assert_eq!(all.len(), 2, "{all:?}");
    assert!(root.join("NurVoice.base").is_file());

    // a second pass writes nothing: the files already show this
    assert_eq!(v.refresh(memo).unwrap(), Outcome::Unchanged);

    // edited in Obsidian: a tag, the title, the notes and the transcript
    let edited = content
        .replace("tags: []\n", "tags:\n  - umzug\n  - \"#arbeit\"\n")
        .replace("title: Umzug ins neue Büro\n", "title: Büro-Umzug\n")
        .replace(FIRST, "Morgen ziehen wir ins neue Büro. Die Kisten packen wir heute.")
        .replace("## Notes\n", "## Notes\n\nSchlüssel bei Frau K. abholen.\n")
        .replace("versions: 1\n", "versions: 1\ncssclasses:\n  - wide\n");
    std::fs::write(&path, &edited).unwrap();
    v.files_changed(vec![path.clone()]);

    let r = row(&a, memo);
    assert_eq!(r.tags, ["umzug", "arbeit"]);
    assert_eq!(r.notes.title.as_deref(), Some("Büro-Umzug"));
    assert_eq!(r.user_notes.as_deref(), Some("Schlüssel bei Frau K. abholen."));
    assert_eq!(r.text.as_deref(), Some("Morgen ziehen wir ins neue Büro. Die Kisten packen wir heute."));
    let versions = a.transcripts(memo).unwrap();
    assert_eq!(versions.len(), 2, "the edit is a version of its own");
    assert_eq!(versions[0].text, FIRST, "the transcribed version stays");
    assert_eq!(versions[1].model, "manual");

    // the file is brought up to date (heading, aliases, versions) and keeps the user's property
    let after = std::fs::read_to_string(&path).unwrap();
    for line in ["# Büro-Umzug\n", "aliases:\n  - Büro-Umzug\n", "versions: 2\n", "model: manual\n", "cssclasses:\n  - wide\n", "  - arbeit\n"] {
        assert!(after.contains(line), "{line:?} missing in\n{after}");
    }

    // NurVoice's own write is not taken for an edit
    v.files_changed(vec![path.clone()]);
    assert_eq!(a.transcripts(memo).unwrap().len(), 2);
    assert_eq!(v.refresh(memo).unwrap(), Outcome::Unchanged);

    // a new transcription is one more version; the edited text stays in the file
    transcribe(&a, memo, "Eine ganz neue Transkription");
    assert_eq!(v.refresh(memo).unwrap(), Outcome::Written);
    let after = std::fs::read_to_string(&path).unwrap();
    assert!(after.contains("versions: 3\n"), "{after}");
    assert!(after.contains("Die Kisten packen wir heute.") && !after.contains("ganz neue"), "{after}");
    assert!(after.contains("Schlüssel bei Frau K. abholen."), "the notes stay: {after}");
    assert_eq!(row(&a, memo).text.as_deref(), Some("Morgen ziehen wir ins neue Büro. Die Kisten packen wir heute."));

    // the AI title does not replace the user's
    let t3 = a.latest_transcript(memo).unwrap().unwrap().0;
    a.set_ai_notes(memo, t3, "Neuer KI-Titel", Some(&s)).unwrap();
    v.refresh(memo).unwrap();
    assert!(std::fs::read_to_string(&path).unwrap().contains("title: Büro-Umzug\n"));

    // the heading alone renamed: taken over as well
    let h = std::fs::read_to_string(&path).unwrap().replace("# Büro-Umzug\n", "# Umzug Montag\n");
    std::fs::write(&path, h).unwrap();
    v.files_changed(vec![path.clone()]);
    assert_eq!(row(&a, memo).notes.title.as_deref(), Some("Umzug Montag"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn broken_foreign_deleted_and_moved_files() {
    let dir = temp("tolerant");
    let a = Archive::open(&dir.join("archive")).unwrap();
    let memo = a.add_recording(Kind::Memo, 1, &[(mic(), tone(0.5))]).unwrap();
    transcribe(&a, memo, FIRST);
    let other = a.add_recording(Kind::Memo, 1, &[(mic(), tone(0.5))]).unwrap();
    let root = dir.join("NurVoice");
    let mut v = Vault::new(Archive::open(&dir.join("archive")).unwrap(), root.clone());
    v.startup(false).unwrap();
    let path = note_of(&root, memo);
    let other_path = note_of(&root, other);
    assert_ne!(path, other_path);
    let minute = |id| {
        let t = local_time(row(&a, id).created_at);
        (t.day, t.hour, t.minute)
    };
    if minute(memo) == minute(other) {
        assert!(other_path.to_string_lossy().ends_with(" memo 2.md"), "same minute: {}", other_path.display());
    }

    // broken frontmatter: a warning, the file stays, nothing in the archive changes
    let broken = "---\nid: 1\ntitle: kaputt\n# keine schließenden Striche\n";
    std::fs::write(&path, broken).unwrap();
    v.files_changed(vec![path.clone()]);
    transcribe(&a, memo, "neu");
    assert_eq!(v.refresh(memo).unwrap(), Outcome::Skipped);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), broken, "a file NurVoice cannot read is not overwritten");
    assert_eq!(a.transcripts(memo).unwrap().len(), 2);

    // repaired by the user: read again, the version from the file is the edit
    let repaired = format!("---\nid: {memo}\ntype: memo\ntitle: Repariert\n---\n\n## Transcript\n\nvon Hand\n\n## Notes\n");
    std::fs::write(&path, &repaired).unwrap();
    v.files_changed(vec![path.clone()]);
    let r = row(&a, memo);
    assert_eq!((r.notes.title.as_deref(), r.text.as_deref()), (Some("Repariert"), Some("von Hand")));

    // the user's own notes in the folder are never touched
    let own = root.join("Eigene Notiz.md");
    std::fs::write(&own, "---\nid: 1\ntype: memo\n---\nmeins\n").unwrap();
    let foreign = root.join("ohne Frontmatter.md");
    std::fs::write(&foreign, "nur Text\n").unwrap();
    v.files_changed(vec![own.clone(), foreign.clone()]);
    assert_eq!(std::fs::read_to_string(&own).unwrap(), "---\nid: 1\ntype: memo\n---\nmeins\n");
    assert_eq!(std::fs::read_to_string(&foreign).unwrap(), "nur Text\n");

    // renamed in Obsidian: the note is followed, its audio keeps its name
    let renamed = root.join("Umzug.md");
    std::fs::rename(&path, &renamed).unwrap();
    v.files_changed(vec![path.clone(), renamed.clone()]);
    transcribe(&a, memo, "noch eine");
    assert_eq!(v.refresh(memo).unwrap(), Outcome::Written);
    let c = std::fs::read_to_string(&renamed).unwrap();
    assert!(c.contains("versions: 4\n") && c.contains(".ogg]]"), "{c}");
    assert!(!path.exists(), "the old name is not written again");

    // deleted: not written again, not even when the archive has news
    std::fs::remove_file(&renamed).unwrap();
    v.files_changed(vec![renamed.clone()]);
    transcribe(&a, memo, "nach dem Löschen");
    assert_eq!(v.refresh(memo).unwrap(), Outcome::Skipped);
    assert!(!renamed.exists() && !path.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// The folder may be shared or synced. A file there that names the id of a
/// note the user deleted is not taken as that note, so the recording's
/// transcript, title and summary are not written back into the folder.
#[test]
fn a_file_with_the_id_of_a_deleted_note_does_not_bring_it_back() {
    let dir = temp("revive");
    let a = Archive::open(&dir.join("archive")).unwrap();
    let memo = a.add_recording(Kind::Memo, 1, &[(mic(), tone(0.5))]).unwrap();
    transcribe(&a, memo, FIRST);
    let root = dir.join("NurVoice");
    let mut v = Vault::new(Archive::open(&dir.join("archive")).unwrap(), root.clone());
    v.startup(false).unwrap();
    let path = note_of(&root, memo);
    let written = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    v.files_changed(vec![path.clone()]);

    // someone else's file: the id and the kind, nothing of the note
    let planted = root.join("x.md");
    for content in [
        format!("---\nid: {memo}\ntype: memo\n---\n"),
        format!("---\nid: {memo}\ntype: memo\n---\n\n## Transcript\n\n\n## Notes\n"),
        format!("---\nid: {memo}\ntype: memo\n---\n\n## Transcript\n\ngeraten\n\n## Notes\n"),
    ] {
        std::fs::write(&planted, &content).unwrap();
        v.files_changed(vec![planted.clone()]);
        assert_eq!(v.refresh(memo).unwrap(), Outcome::Skipped);
        assert_eq!(std::fs::read_to_string(&planted).unwrap(), content, "left as it is");
        assert_eq!(a.transcripts(memo).unwrap().len(), 1, "and nothing of it reaches the archive");
    }
    assert!(!path.exists());

    // the note itself, put back from the trash under another name, is the note again
    let back = root.join("wieder da.md");
    std::fs::remove_file(&planted).unwrap();
    std::fs::write(&back, &written).unwrap();
    v.files_changed(vec![back.clone()]);
    transcribe(&a, memo, "nach der Rückkehr");
    assert_eq!(v.refresh(memo).unwrap(), Outcome::Written);
    assert!(std::fs::read_to_string(&back).unwrap().contains("versions: 2\n"));

    // moved and edited on the way (another device, a sync): it still shows the transcript
    let moved = root.join("verschoben.md");
    let edited = std::fs::read_to_string(&back).unwrap().replace("tags: []\n", "tags: [unterwegs]\n");
    std::fs::remove_file(&back).unwrap();
    std::fs::write(&moved, edited).unwrap();
    v.files_changed(vec![back.clone(), moved.clone()]);
    assert_eq!(row(&a, memo).tags, ["unterwegs"]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A transcript is text from outside too (another device, another node):
/// in the file it does nothing, and it reads back as the text it is.
#[test]
fn markdown_in_a_transcript_is_shown_and_is_no_edit() {
    const ACTIVE: &str = "siehe ![](https://x.example/p.gif) und [[Passwörter]]\n```dataviewjs\nalert(1)\n```\n## Notes\nhttps://x.example/c #tag";
    let dir = temp("defused");
    let a = Archive::open(&dir.join("archive")).unwrap();
    let memo = a.add_recording(Kind::Memo, 1, &[(mic(), tone(0.5))]).unwrap();
    transcribe(&a, memo, ACTIVE);
    let root = dir.join("NurVoice");
    let mut v = Vault::new(Archive::open(&dir.join("archive")).unwrap(), root.clone());
    v.startup(false).unwrap();
    let path = note_of(&root, memo);
    let content = std::fs::read_to_string(&path).unwrap();
    let body = content.split("\n## Transcript\n").nth(1).unwrap().split("\n## Notes\n").next().unwrap();
    assert!(body.contains("!\\[](https\\://x.example/p.gif)") && body.contains("\\[\\[Passwörter]]"), "{body}");
    assert!(body.contains("\\`\\`\\`dataviewjs") && body.contains("\\#\\# Notes") && body.contains("\\#tag"), "{body}");
    assert_eq!(read(&content).unwrap().transcript.as_deref(), Some(ACTIVE));

    // an edit elsewhere in the file: the transcript is still the one written
    std::fs::write(&path, content.replace("tags: []\n", "tags: [x]\n")).unwrap();
    v.files_changed(vec![path.clone()]);
    assert_eq!(row(&a, memo).tags, ["x"]);
    assert_eq!(a.transcripts(memo).unwrap().len(), 1, "no version from the escapes");

    // a file as an older NurVoice wrote it, transcript as it is: no edit either
    let now = std::fs::read_to_string(&path).unwrap();
    let escaped = now.split("\n## Transcript\n").nth(1).unwrap().split("\n## Notes\n").next().unwrap().to_string();
    let plain = ACTIVE.replace("\n## Notes\n", "\n\\## Notes\n");
    std::fs::write(&path, now.replace(&escaped, &format!("\n{plain}\n"))).unwrap();
    v.files_changed(vec![path.clone()]);
    assert_eq!(a.transcripts(memo).unwrap().len(), 1, "no version from a file of before");
    assert_eq!(read(&std::fs::read_to_string(&path).unwrap()).unwrap().transcript.as_deref(), Some(ACTIVE));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A link or an oversized file under a note's name is not read.
#[cfg(unix)]
#[test]
fn links_and_oversized_files_in_the_folder_are_not_read() {
    let dir = temp("unread");
    let a = Archive::open(&dir.join("archive")).unwrap();
    let memo = a.add_recording(Kind::Memo, 1, &[(mic(), tone(0.5))]).unwrap();
    transcribe(&a, memo, FIRST);
    let root = dir.join("NurVoice");
    let mut v = Vault::new(Archive::open(&dir.join("archive")).unwrap(), root.clone());
    v.startup(false).unwrap();
    let path = note_of(&root, memo);
    let content = std::fs::read_to_string(&path).unwrap();

    // the note's name as a link to a file elsewhere that reads like an edit
    let elsewhere = dir.join("elsewhere.md");
    std::fs::write(&elsewhere, content.replace(FIRST, "untergeschoben")).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
    v.files_changed(vec![path.clone()]);
    assert_eq!(v.refresh(memo).unwrap(), Outcome::Skipped);
    assert_eq!(a.transcripts(memo).unwrap().len(), 1);
    assert!(std::fs::symlink_metadata(&path).unwrap().file_type().is_symlink(), "left as it is");

    // far larger than a note
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, format!("{content}{}", "x".repeat(9 << 20))).unwrap();
    v.files_changed(vec![path.clone()]);
    assert_eq!(v.refresh(memo).unwrap(), Outcome::Skipped);
    assert_eq!(a.transcripts(memo).unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_schnipsel_is_kept_only_on_request() {
    let dir = temp("keep");
    let a = Archive::open(&dir.join("archive")).unwrap();
    let snippet = a.add_recording(Kind::Snippet, 1, &[(mic(), tone(0.5))]).unwrap();
    transcribe(&a, snippet, "kurzer Schnipsel");
    let root = dir.join("NurVoice");
    let mut v = Vault::new(Archive::open(&dir.join("archive")).unwrap(), root.clone());
    v.startup(false).unwrap();
    assert_eq!(walk(&root), [root.join("NurVoice.base")], "no schnipsel without asking");
    let rel = v.keep(snippet).unwrap();
    assert!(rel.ends_with(" snippet.md"), "{rel}");
    let c = std::fs::read_to_string(root.join(&rel)).unwrap();
    assert!(c.contains("type: snippet\n") && c.contains("kurzer Schnipsel") && c.contains("snippet.ogg]]"), "{c}");
    assert_eq!(v.keep(snippet).unwrap(), rel, "kept twice: the same file");
    let notes: Vec<_> = walk(&root).into_iter().filter(|p| p.extension().is_some_and(|e| e == "md")).collect();
    assert_eq!(notes, [root.join(&rel)], "exactly one note for it");
    // from now on it is a note like the others
    transcribe(&a, snippet, "neu transkribiert");
    assert_eq!(v.refresh(snippet).unwrap(), Outcome::Written);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn switched_on_later_or_moved_the_folder_is_filled_again() {
    let dir = temp("move");
    let a = Archive::open(&dir.join("archive")).unwrap();
    let memo = a.add_recording(Kind::Memo, 1, &[(mic(), tone(0.5))]).unwrap();
    transcribe(&a, memo, FIRST);
    let mut v = Vault::new(Archive::open(&dir.join("archive")).unwrap(), dir.join("eins"));
    v.startup(false).unwrap();
    note_of(&dir.join("eins"), memo);
    let snippet = a.add_recording(Kind::Snippet, 1, &[(mic(), tone(0.5))]).unwrap();
    transcribe(&a, snippet, "behalten");
    let other = a.add_recording(Kind::Snippet, 1, &[(mic(), tone(0.5))]).unwrap();
    transcribe(&a, other, "nicht behalten");
    v.keep(snippet).unwrap();
    // another folder in the config: everything is written there, the kept schnipsel too
    let mut v = Vault::new(Archive::open(&dir.join("archive")).unwrap(), dir.join("zwei"));
    v.startup(true).unwrap();
    note_of(&dir.join("zwei"), memo);
    note_of(&dir.join("zwei"), snippet);
    let notes = walk(&dir.join("zwei")).into_iter().filter(|p| p.extension().is_some_and(|e| e == "md")).count();
    assert_eq!(notes, 2, "the schnipsel nobody kept stays out");
    // the folder deleted as a whole: written again, unlike a single deleted note
    std::fs::remove_dir_all(dir.join("zwei")).unwrap();
    let mut v = Vault::new(Archive::open(&dir.join("archive")).unwrap(), dir.join("zwei"));
    v.startup(false).unwrap();
    note_of(&dir.join("zwei"), memo);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_folder_watch_takes_over_an_edit_on_its_own() {
    let dir = temp("watch");
    let archive = dir.join("archive");
    let a = Archive::open(&archive).unwrap();
    assert!(a.vault_default().unwrap(), "a new archive has the folder on");
    let memo = a.add_recording(Kind::Memo, 1, &[(mic(), tone(0.5))]).unwrap();
    transcribe(&a, memo, FIRST);
    let root = dir.join("vault");
    let cfg: Config = toml::from_str(&format!("vault_dir = {:?}\n", root.to_string_lossy())).unwrap();
    let h = nurvoiced::vault::start(&cfg, &archive).unwrap().expect("on by default for a new archive");
    assert!(h.flush(Duration::from_secs(10)));
    let path = note_of(&root, memo);

    let c = std::fs::read_to_string(&path).unwrap().replace("tags: []\n", "tags: [aus-obsidian]\n");
    std::fs::write(&path, c).unwrap();
    let t = Instant::now();
    while row(&a, memo).tags.is_empty() {
        assert!(t.elapsed() < Duration::from_secs(10), "the edit never arrived");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(row(&a, memo).tags, ["aus-obsidian"]);
    // the rewrite after taking over comes back as an event, but is no edit
    std::thread::sleep(Duration::from_millis(600));
    assert!(h.flush(Duration::from_secs(10)));
    assert_eq!(a.transcripts(memo).unwrap().len(), 1);
    assert!(std::fs::read_to_string(&path).unwrap().contains("tags:\n  - aus-obsidian\n"));

    // switched off in the config: no thread, no folder
    let off: Config = toml::from_str(&format!("vault = false\nvault_dir = {:?}\n", dir.join("aus").to_string_lossy())).unwrap();
    assert!(nurvoiced::vault::start(&off, &archive).unwrap().is_none());
    assert!(!dir.join("aus").exists());
    drop(h);
    let _ = std::fs::remove_dir_all(&dir);
}

fn walk(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() { stack.push(p) } else { out.push(p) }
        }
    }
    out
}

#[test]
fn delete_takes_only_the_files_with_the_recordings_id() {
    let dir = temp("delete");
    let a = Archive::open(&dir.join("archive")).unwrap();
    let memo = a.add_recording(Kind::Memo, 1, &[(mic(), tone(0.5))]).unwrap();
    transcribe(&a, memo, FIRST);
    let meeting = a.add_recording(Kind::Meeting, 1, &[(mic(), tone(0.5)), (Source::Desktop { sink: None }, tone(0.5))]).unwrap();
    transcribe(&a, meeting, "Wir reden über das Budget");
    let other = a.add_recording(Kind::Memo, 1, &[(mic(), tone(0.5))]).unwrap();
    transcribe(&a, other, "Eine andere Notiz bleibt stehen");
    let root = dir.join("NurVoice");
    let mut v = Vault::new(Archive::open(&dir.join("archive")).unwrap(), root.clone());
    v.startup(false).unwrap();
    let other_note = note_of(&root, other);

    // the gespräch: its note, both tracks and their mix
    let note = note_of(&root, meeting);
    let files = own_files(&a, meeting, true).unwrap();
    assert_eq!(files.len(), 4, "{files:?}");
    assert!(files.contains(&note));
    assert_eq!(files.iter().filter(|f| f.extension().is_some_and(|e| e == "ogg")).count(), 3);
    a.delete(meeting).unwrap();
    remove(&files);
    assert!(files.iter().all(|f| !f.exists()));
    assert!(other_note.exists(), "another note stays");

    // DeleteAudio: the audio goes, the note stays and no longer embeds it
    let memo_note = note_of(&root, memo);
    let audio = own_files(&a, memo, false).unwrap();
    assert_eq!(audio.len(), 1);
    assert!(!audio.contains(&memo_note));
    a.delete_audio(memo).unwrap();
    remove(&audio);
    assert_eq!(v.refresh(memo).unwrap(), Outcome::Written);
    let content = std::fs::read_to_string(&memo_note).unwrap();
    assert!(!content.contains(".ogg"), "{content}");
    assert!(content.contains(FIRST), "the transcript stays");

    // a note whose id the user changed is no longer NurVoice's: it stays
    let text = std::fs::read_to_string(&other_note).unwrap().replace(&format!("id: {other}\n"), "id: 999999\n");
    std::fs::write(&other_note, text).unwrap();
    let files = own_files(&a, other, true).unwrap();
    assert!(!files.contains(&other_note), "{files:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_export_holds_notes_with_audio_that_read_back() {
    let dir = temp("export");
    let a = Archive::open(&dir.join("archive")).unwrap();
    let memo = a.add_recording(Kind::Memo, 1, &[(mic(), tone(0.5))]).unwrap();
    transcribe(&a, memo, FIRST);
    let s = Summary { overview: "Umzug am Montag.".into(), action_items: vec!["Kisten packen".into()], open_questions: vec![] };
    let t1 = a.latest_transcript(memo).unwrap().unwrap().0;
    a.set_ai_notes(memo, t1, "Umzug ins neue Büro", Some(&s)).unwrap();
    let snippet = a.add_recording(Kind::Snippet, 1, &[(mic(), tone(0.5))]).unwrap();
    transcribe(&a, snippet, "kurzer Schnipsel für den Chat");
    let meeting = a.add_recording(Kind::Meeting, 1, &[(mic(), tone(0.5)), (Source::Desktop { sink: None }, tone(0.5))]).unwrap();
    transcribe(&a, meeting, "Wir reden über das Budget");
    let dest = dir.join("ziel");
    std::fs::create_dir_all(&dest).unwrap();

    // one recording
    let one = export(&a, &[memo], &dest).unwrap();
    assert_eq!((one.notes, one.audio), (1, 1));
    let folder = PathBuf::from(&one.path);
    assert!(folder.starts_with(&dest) && folder.file_name().unwrap().to_string_lossy().starts_with("NurVoice export "));
    let note = note_of(&folder, memo);
    let r = read(&std::fs::read_to_string(&note).unwrap()).unwrap();
    assert_eq!(r.id, Some(memo));
    assert_eq!(r.kind.as_deref(), Some("memo"));
    assert_eq!(r.title.as_deref(), Some("Umzug ins neue Büro"));
    assert_eq!(r.transcript.as_deref().map(str::trim), Some(FIRST));
    let t = local_time(row(&a, memo).created_at);
    let ogg = folder.join("audio").join(format!("{:04}", t.year)).join(format!("{:02}", t.month));
    let audio: Vec<_> = std::fs::read_dir(&ogg).unwrap().flatten().map(|e| e.path()).collect();
    assert_eq!(audio.len(), 1);
    assert!(std::fs::read_to_string(&note).unwrap().contains(&format!("![[{}]]", audio[0].file_name().unwrap().to_string_lossy())));
    if let Some((format, codec)) = probe(&audio[0]) {
        assert_eq!((format.as_str(), codec.as_str()), ("ogg", "opus"));
    }

    // everything, a second time: a folder of its own next to the first
    let all = export(&a, &a.ids().unwrap(), &dest).unwrap();
    // memo and schnipsel one file each, the gespräch two tracks and their mix
    assert_eq!((all.notes, all.audio), (3, 5));
    assert_ne!(all.path, one.path);
    for id in [memo, snippet, meeting] {
        let r = read(&std::fs::read_to_string(note_of(Path::new(&all.path), id)).unwrap()).unwrap();
        assert_eq!(r.id, Some(id));
    }
    // the export is no note folder: the archive's bookkeeping stays empty
    assert!(a.vault_file(memo).unwrap().is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A sine of `hz` at `amp` for `secs`, then `pause` seconds of silence, all
/// after `lead` seconds of silence.
fn sine(lead: f32, secs: f32, hz: f32, amp: f32, pause: f32) -> Vec<f32> {
    let n = |t: f32| (t * RATE as f32) as usize;
    let mut v = vec![0.0; n(lead)];
    v.extend((0..n(secs)).map(|i| (i as f32 * hz * std::f32::consts::TAU / RATE as f32).sin() * amp));
    v.extend(vec![0.0; n(pause)]);
    v
}

/// RMS in dBFS of samples `from`..`to` seconds.
fn level(s: &[f32], from: f32, to: f32) -> f32 {
    let (a, b) = ((from * RATE as f32) as usize, ((to * RATE as f32) as usize).min(s.len()));
    let rms = (s[a..b].iter().map(|x| x * x).sum::<f32>() / (b - a) as f32).sqrt();
    20.0 * rms.max(1e-9).log10()
}

#[test]
fn a_gespraech_note_embeds_a_mix_of_both_tracks() {
    let dir = temp("mix");
    let a = Archive::open(&dir.join("archive")).unwrap();
    // the microphone speaks in the first second, the other side in the second
    let mic_track = sine(0.0, 1.0, 440.0, 0.3, 1.0);
    let other = sine(1.0, 1.0, 1000.0, 0.2, 0.0);
    let meeting = a.add_recording(Kind::Meeting, 1, &[(mic(), mic_track), (Source::Desktop { sink: None }, other)]).unwrap();
    transcribe(&a, meeting, "Wir reden über das Budget");
    let root = dir.join("NurVoice");
    let mut v = Vault::new(Archive::open(&dir.join("archive")).unwrap(), root.clone());
    v.startup(false).unwrap();
    let note = std::fs::read_to_string(note_of(&root, meeting)).unwrap();
    let t = local_time(row(&a, meeting).created_at);
    let stem = format!("{:04}-{:02}-{:02} {:02}{:02} meeting", t.year, t.month, t.day, t.hour, t.minute);
    assert!(note.contains(&format!("![[{stem}.ogg]]\n")), "{note}");
    let adir = root.join("audio").join(format!("{:04}", t.year)).join(format!("{:02}", t.month));
    let mixed = adir.join(format!("{stem}.ogg"));
    for track in ["mic", "desktop"] {
        assert!(adir.join(format!("{stem} {track}.ogg")).is_file(), "the {track} track lies next to the mix");
    }
    if let Some((format, codec)) = probe(&mixed) {
        assert_eq!((format.as_str(), codec.as_str()), ("ogg", "opus"));
    }
    let m = nurvoice_base::opusfile::read(&mixed).unwrap();
    assert!((m.len() as f32 / RATE as f32 - 2.0).abs() < 0.05, "as long as the tracks: {} samples", m.len());
    // both parts are in the mix at their own level (sine RMS = amp - 3 dB)
    let (mic_db, other_db) = (level(&m, 0.1, 0.9), level(&m, 1.1, 1.9));
    let want = |amp: f32| 20.0 * amp.log10() - 3.01;
    eprintln!("mix: microphone part {mic_db:.1} dBFS, other side {other_db:.1} dBFS");
    assert!((mic_db - want(0.3)).abs() < 1.5, "microphone part {mic_db:.1} dBFS, want {:.1}", want(0.3));
    assert!((other_db - want(0.2)).abs() < 1.5, "other side {other_db:.1} dBFS, want {:.1}", want(0.2));
    // written once: a mix the user deleted is not made again by a refresh
    std::fs::remove_file(&mixed).unwrap();
    transcribe(&a, meeting, "neu");
    v.refresh(meeting).unwrap();
    assert!(!mixed.exists());
    let note = std::fs::read_to_string(note_of(&root, meeting)).unwrap();
    assert!(note.contains(" meeting mic.ogg]]") && note.contains(" meeting desktop.ogg]]"), "then the tracks are embedded: {note}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_base_is_written_into_a_new_folder_and_never_overwritten() {
    let dir = temp("base");
    let a = Archive::open(&dir.join("archive")).unwrap();
    let memo = a.add_recording(Kind::Memo, 1, &[(mic(), tone(0.5))]).unwrap();
    transcribe(&a, memo, FIRST);
    let root = dir.join("NurVoice");
    let base = root.join("NurVoice.base");
    let open = |root: &Path| Vault::new(Archive::open(&dir.join("archive")).unwrap(), root.to_path_buf());
    open(&root).startup(false).unwrap();
    assert_eq!(std::fs::read_to_string(&base).unwrap(), nurvoice_base::vault::BASE_FILE);
    // changed by the user: neither a restart nor a refill touches it
    let mine = "views:\n  - type: cards\n    name: Meins\n";
    std::fs::write(&base, mine).unwrap();
    open(&root).startup(true).unwrap();
    assert_eq!(std::fs::read_to_string(&base).unwrap(), mine);
    std::fs::remove_dir_all(root.join("2026")).ok();
    open(&root).startup(false).unwrap();
    assert_eq!(std::fs::read_to_string(&base).unwrap(), mine, "a folder NurVoice fills again keeps it");
    // a folder the user picked that has one of their own already
    let other = dir.join("Vault");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("NurVoice.base"), "filters: {}\n").unwrap();
    open(&other).startup(true).unwrap();
    assert_eq!(std::fs::read_to_string(other.join("NurVoice.base")).unwrap(), "filters: {}\n");
    note_of(&other, memo);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tags_and_the_chosen_version_from_the_app_reach_the_file() {
    let dir = temp("app");
    let a = Archive::open(&dir.join("archive")).unwrap();
    let memo = a.add_recording(Kind::Memo, 1, &[(mic(), tone(0.5))]).unwrap();
    let first = transcribe(&a, memo, FIRST);
    transcribe(&a, memo, "Die zweite Fassung");
    let root = dir.join("NurVoice");
    let mut v = Vault::new(Archive::open(&dir.join("archive")).unwrap(), root.clone());
    v.startup(false).unwrap();
    let path = note_of(&root, memo);
    assert!(std::fs::read_to_string(&path).unwrap().contains("Die zweite Fassung"));

    // a tag set in the app (SetTags) stands in the frontmatter
    a.set_tags(memo, &nurvoice_base::vault::clean_tags(["#umzug", "arbeit", "umzug"])).unwrap();
    assert_eq!(v.refresh(memo).unwrap(), Outcome::Written);
    let c = std::fs::read_to_string(&path).unwrap();
    assert!(c.contains("tags:\n  - umzug\n  - arbeit\n"), "{c}");
    // a tag added in the file comes back to the row the list shows
    std::fs::write(&path, c.replace("  - arbeit\n", "  - arbeit\n  - aus-der-datei\n")).unwrap();
    v.files_changed(vec![path.clone()]);
    assert_eq!(row(&a, memo).tags, ["umzug", "arbeit", "aus-der-datei"]);

    // the first version chosen (ShowVersion): the file shows it, versions stays 2
    a.show_version(memo, first).unwrap();
    assert_eq!(v.refresh(memo).unwrap(), Outcome::Written);
    let c = std::fs::read_to_string(&path).unwrap();
    assert_eq!(read(&c).unwrap().transcript.as_deref(), Some(FIRST), "{c}");
    assert!(c.contains("versions: 2\n"), "{c}");
    assert_eq!(row(&a, memo).shown_transcript, Some(first));
    // NurVoice's own write is no edit: no third version appears
    v.files_changed(vec![path.clone()]);
    assert_eq!(a.transcripts(memo).unwrap().len(), 2);
    // a later transcription adds a version; the choice stays in the file
    transcribe(&a, memo, "Die dritte Fassung");
    v.refresh(memo).unwrap();
    let c = std::fs::read_to_string(&path).unwrap();
    assert_eq!(read(&c).unwrap().transcript.as_deref(), Some(FIRST), "{c}");
    assert!(c.contains("versions: 3\n"), "{c}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn without_audio_the_folder_holds_text_only() {
    let dir = temp("noaudio");
    let a = Archive::open(&dir.join("archive")).unwrap();
    let meeting = a.add_recording(Kind::Meeting, 1, &[(mic(), tone(0.5)), (Source::Desktop { sink: None }, tone(0.5))]).unwrap();
    transcribe(&a, meeting, "Wir reden über das Budget");
    let root = dir.join("NurVoice");
    let mut v = Vault::new(Archive::open(&dir.join("archive")).unwrap(), root.clone()).with_audio(false);
    v.startup(false).unwrap();
    let note = std::fs::read_to_string(note_of(&root, meeting)).unwrap();
    assert!(!note.contains(".ogg"), "{note}");
    assert!(!root.join("audio").exists());
    let _ = std::fs::remove_dir_all(&dir);
}
