//! Log files where no journal collects stderr (Windows, macOS): one file per
//! program in `nurvoice_base::paths::log_dir`, appended to, with the previous
//! one kept as `<name>.1` once it grows past [`MAX_BYTES`] at start.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

pub const MAX_BYTES: u64 = 4 << 20;

/// Opens `<dir>/<name>` for appending, rotating it first when too large.
pub fn open(dir: &Path, name: &str) -> io::Result<File> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(name);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_BYTES) {
        // rename replaces an old .1 on every OS (MoveFileEx on Windows)
        std::fs::rename(&path, dir.join(format!("{name}.1")))?;
    }
    OpenOptions::new().create(true).append(true).open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn appends_and_rotates() {
        let d = std::env::temp_dir().join(format!("nv-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        writeln!(open(&d, "x.log").unwrap(), "one").unwrap();
        writeln!(open(&d, "x.log").unwrap(), "two").unwrap();
        assert_eq!(std::fs::read_to_string(d.join("x.log")).unwrap(), "one\ntwo\n");
        open(&d, "x.log").unwrap().set_len(MAX_BYTES + 1).unwrap();
        writeln!(open(&d, "x.log").unwrap(), "fresh").unwrap();
        assert_eq!(std::fs::read_to_string(d.join("x.log")).unwrap(), "fresh\n");
        assert_eq!(std::fs::metadata(d.join("x.log.1")).unwrap().len(), MAX_BYTES + 1);
        std::fs::remove_dir_all(d).unwrap();
    }
}
