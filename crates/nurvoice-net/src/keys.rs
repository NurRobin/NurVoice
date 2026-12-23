//! The device key: the Ed25519 secret behind the iroh endpoint id. It is
//! created once and kept, because the endpoint id is what a pairing ticket
//! hands out; a new key means every client has to pair again.

use iroh::SecretKey;
use std::io;
use std::path::Path;

/// Reads the 32-byte secret at `path`, or creates one there (owner-only
/// permissions) when the file does not exist yet.
pub fn load_or_create_secret_key(path: &Path) -> io::Result<SecretKey> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let b: [u8; 32] = bytes.as_slice().try_into().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{}: device key must be 32 bytes, found {}",
                        path.display(),
                        bytes.len()
                    ),
                )
            })?;
            Ok(SecretKey::from_bytes(&b))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let key = SecretKey::generate();
            write_private(path, &key.to_bytes())?;
            Ok(key)
        }
        Err(e) => Err(e),
    }
}

/// The Ed25519 signing key of the device key, for what a device signs
/// itself (introduction proofs).
pub fn signing_key(secret: &SecretKey) -> nurvoice_proto::grant::SigningKey {
    nurvoice_proto::grant::SigningKey::from_bytes(&secret.to_bytes())
}

/// Writes `data` so that only the owner can read it, atomically (temp file
/// in the same directory, then rename), creating the directory if needed.
pub fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    // Whatever lies under the temp name goes first, a link as itself: an
    // existing file would keep its rights, and a link would be written
    // through. `create_new` then fails rather than open anything put there
    // in between.
    match std::fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    let written = f.write_all(data).and_then(|()| f.sync_all());
    drop(f);
    if let Err(e) = written.and_then(|()| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// A requested new device identity. It is taken over at the next start before
/// any listener opens, since iroh and the device list share the key. After an
/// abort the next start finishes the same renewal.
pub struct Renewal {
    pub old: nurvoice_proto::sync::DeviceId,
    pub new: nurvoice_proto::sync::DeviceId,
    pub key: SecretKey,
}

impl Renewal {
    const FILE: &'static str = "pending-identity";

    pub fn request(dir: &Path, old: nurvoice_proto::sync::DeviceId) -> io::Result<()> {
        static WRITER: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = WRITER.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(change) = Self::read(dir)? {
            return if change.old == old {
                Ok(())
            } else {
                Err(io::Error::other("different identity pending"))
            };
        }
        let mut bytes = old.as_bytes().to_vec();
        bytes.extend_from_slice(nurvoice_proto::sync::DeviceId::new().as_bytes());
        bytes.extend_from_slice(&SecretKey::generate().to_bytes());
        write_private(&dir.join(Self::FILE), &bytes)
    }

    pub fn read(dir: &Path) -> io::Result<Option<Self>> {
        let path = dir.join(Self::FILE);
        if path.is_symlink() {
            return Err(io::Error::other("invalid renewal file"));
        }
        let data = match std::fs::read(&path) {
            Ok(bytes) if bytes.len() == 64 => bytes,
            Ok(_) => return Err(io::Error::other("invalid pending device identity")),
            Err(e) if e.kind() == io::ErrorKind::NotFound && !path.is_symlink() => return Ok(None),
            Err(e) => return Err(e),
        };
        Ok(Some(Self {
            old: nurvoice_proto::sync::DeviceId::from_bytes(data[..16].try_into().unwrap()),
            new: nurvoice_proto::sync::DeviceId::from_bytes(data[16..32].try_into().unwrap()),
            key: SecretKey::from_bytes(data[32..].try_into().unwrap()),
        }))
    }

    pub fn finish(self, dir: &Path) -> io::Result<()> {
        write_private(&dir.join("iroh.key"), &self.key.to_bytes())?;
        std::fs::remove_file(dir.join(Self::FILE))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("nurvoice-net-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    /// A file or a link left under the temp name is neither kept (with its
    /// rights) nor written through.
    #[cfg(unix)]
    #[test]
    fn a_leftover_under_the_temp_name_is_replaced_not_followed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("leftover");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("secret.key");
        let tmp = dir.join("secret.key.tmp");
        let victim = dir.join("victim");
        std::fs::write(&victim, "mine").unwrap();
        std::os::unix::fs::symlink(&victim, &tmp).unwrap();
        write_private(&path, b"one").unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"mine");
        assert_eq!(std::fs::read(&path).unwrap(), b"one");

        std::fs::write(&tmp, "old").unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&path, b"two").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!tmp.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn key_survives_a_restart() {
        let dir = temp_dir("key");
        let path = dir.join("sub").join("device.key");
        let a = load_or_create_secret_key(&path).unwrap();
        let b = load_or_create_secret_key(&path).unwrap();
        assert_eq!(a.public(), b.public());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(
                mode & 0o077,
                0,
                "device key must not be group/world readable"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn broken_key_file_is_an_error_not_a_new_identity() {
        let dir = temp_dir("badkey");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("device.key");
        std::fs::write(&path, b"short").unwrap();
        let err = load_or_create_secret_key(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(std::fs::read(&path).unwrap(), b"short");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
