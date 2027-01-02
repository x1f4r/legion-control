//! The key of this machine.

use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};

use legion_os::OsError;
use legion_os::atomic::WriteOptions;
use legion_os::open_regular::{OpenRegularError, open_regular_read};
use legion_os::private::{open_to_others, write_private};
use legion_proto::{ErrorBody, ErrorCode};
use legion_wire::key::new_seed;
use legion_wire::{PeerKey, derive};
use zeroize::Zeroizing;

use super::files;
use crate::paths::Paths;

/// What the key of a machine's guest door is derived for.
const DOOR: &str = "legion guest door v1";

/// The secret key of this machine on the mesh: 32 bytes, in `state/mesh/key` and never anywhere
/// else. Each installed system has its own.
pub struct MachineKey(Zeroizing<[u8; 32]>);

impl MachineKey {
    /// The key of this machine, or `None` if it has none yet. A file that another account may read
    /// holds no key any more, since nobody knows who has it.
    pub fn load(paths: &Paths) -> Result<Option<MachineKey>, ErrorBody> {
        let path = place(paths);
        let (file, _) = match open_regular_read(&path) {
            Ok(opened) => opened,
            Err(OpenRegularError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(OpenRegularError::Io(error)) => {
                return Err(unusable(&path, &format!("it cannot be read: {error}")));
            }
            Err(OpenRegularError::IsDirectory | OpenRegularError::NotRegularFile) => {
                return Err(unusable(&path, "it is no regular file"));
            }
        };
        match open_to_others(&file) {
            Ok(None) => {}
            Ok(Some(why)) => {
                return Err(ErrorBody::new(
                    ErrorCode::Denied,
                    format!(
                        "The key of this machine, {}, is not secret: {why}.",
                        path.display()
                    ),
                )
                .with_hint(
                    "If nobody else can have read it, take the right away (on Linux and macOS with `chmod 600`, and a list of rights on macOS with `chmod -N`). Otherwise make a new key with `legion node restart --new-key`.",
                ));
            }
            Err(error) => {
                return Err(unusable(
                    &path,
                    &format!("the system does not say who may read it: {error}"),
                ));
            }
        }
        // One byte more than it may have, to see that it ends.
        let mut bytes = Zeroizing::new([0; 33]);
        let mut count = 0;
        while count < bytes.len() {
            match (&file).read(&mut bytes[count..]) {
                Ok(0) => break,
                Ok(more) => count += more,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => {
                    return Err(unusable(&path, &format!("it cannot be read: {error}")));
                }
            }
        }
        if count != 32 {
            return Err(unusable(&path, "it does not hold exactly 32 bytes"));
        }
        let mut seed = Zeroizing::new([0; 32]);
        seed.copy_from_slice(&bytes[..32]);
        Ok(Some(MachineKey(seed)))
    }

    /// The key of this machine, made now if it has none yet. A file that is there is never written
    /// over, whatever it holds, and of two programs that make one at the same time both get the same.
    pub fn load_or_create(paths: &Paths) -> Result<MachineKey, ErrorBody> {
        if let Some(key) = MachineKey::load(paths)? {
            return Ok(key);
        }
        let path = place(paths);
        if let Some(folder) = path.parent() {
            files::private_folder(folder)?;
        }
        let seed = new_seed().map_err(|error| {
            ErrorBody::new(
                ErrorCode::Failed,
                format!("The system gives no random bytes for a key: {error}."),
            )
        })?;
        match write_private(&path, seed.as_slice(), WriteOptions::create_new()) {
            Ok(()) => Ok(MachineKey(seed)),
            Err(OsError::AlreadyExists { .. }) => MachineKey::load(paths)?
                .ok_or_else(|| unusable(&path, "it vanished while it was read")),
            Err(error) => Err(ErrorBody::new(
                ErrorCode::Failed,
                format!(
                    "The key of this machine, {}, cannot be written: {error}.",
                    path.display()
                ),
            )
            .with_hint("Make its folder writable by the account legion runs as.")),
        }
    }

    /// The machine key with these secret bytes.
    pub fn from_seed(seed: Zeroizing<[u8; 32]>) -> MachineKey {
        MachineKey(seed)
    }

    /// The secret bytes.
    pub fn seed(&self) -> &Zeroizing<[u8; 32]> {
        &self.0
    }

    /// The public half, by which the other machines know this one.
    pub fn public(&self) -> PeerKey {
        PeerKey::from_seed(&self.0)
    }

    /// The secret key of the guest door. It follows from the machine's own, so there is nothing
    /// more to store, and a guest learns nothing about that one.
    pub fn door(&self) -> Zeroizing<[u8; 32]> {
        Zeroizing::new(derive(DOOR, &self.0))
    }
}

fn place(paths: &Paths) -> PathBuf {
    paths.state_dir().join("mesh").join("key")
}

fn unusable(path: &Path, why: &str) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Failed,
        format!(
            "The key of this machine, {}, cannot be used: {why}.",
            path.display()
        ),
    )
    .with_hint("If it is lost, make a new one with `legion node restart --new-key` and join the fleet again.")
}

impl fmt::Debug for MachineKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MachineKey({})", self.public().short())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> (tempfile::TempDir, Paths) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        (dir, paths)
    }

    #[test]
    fn the_guest_door_has_a_key_of_its_own() {
        let key = MachineKey::from_seed(Zeroizing::new([7; 32]));
        let door = PeerKey::from_seed(&key.door());
        assert_ne!(door, key.public());
        assert_eq!(door, PeerKey::from_seed(&key.door()));
        // Nobody reads the secret from a log.
        assert_eq!(
            format!("{key:?}"),
            format!("MachineKey({})", key.public().short())
        );
    }

    #[test]
    fn a_key_is_made_once_and_stays() {
        let (_dir, paths) = home();
        assert!(MachineKey::load(&paths).unwrap().is_none());
        // Many at the same time: one of them makes it, and all get that one.
        let keys: Vec<PeerKey> = std::thread::scope(|scope| {
            let started: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| MachineKey::load_or_create(&paths).unwrap().public()))
                .collect();
            started.into_iter().map(|one| one.join().unwrap()).collect()
        });
        let key = MachineKey::load(&paths).unwrap().unwrap();
        assert!(keys.iter().all(|made| *made == key.public()), "{keys:?}");
        assert_eq!(std::fs::read(place(&paths)).unwrap(), key.seed().as_slice());
        let left: Vec<_> = std::fs::read_dir(place(&paths).parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["key"]);
    }

    #[test]
    fn a_file_that_is_no_key_is_refused_and_never_written_over() {
        let (_dir, paths) = home();
        for bytes in [&b""[..], &[1; 31], &[1; 33], &[1; 64]] {
            files::private_folder(place(&paths).parent().unwrap()).unwrap();
            files::write(&place(&paths), bytes).unwrap();
            assert!(MachineKey::load(&paths).is_err(), "{} bytes", bytes.len());
            assert!(MachineKey::load_or_create(&paths).is_err());
            assert_eq!(std::fs::read(place(&paths)).unwrap(), bytes);
        }
        std::fs::remove_file(place(&paths)).unwrap();
        std::fs::create_dir(place(&paths)).unwrap();
        assert!(MachineKey::load_or_create(&paths).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_key_that_others_can_read_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, paths) = home();
        MachineKey::load_or_create(&paths).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&place(&paths)), 0o600);
        assert_eq!(mode(place(&paths).parent().unwrap()), 0o700);
        for open in [0o640, 0o604, 0o620, 0o601] {
            let rights = std::fs::Permissions::from_mode(open);
            std::fs::set_permissions(place(&paths), rights).unwrap();
            let error = MachineKey::load(&paths).unwrap_err();
            assert_eq!(error.code, ErrorCode::Denied);
            assert!(error.message.contains(&format!("{open:o}")), "{error:?}");
            assert!(MachineKey::load_or_create(&paths).is_err());
        }
        std::fs::set_permissions(place(&paths), std::fs::Permissions::from_mode(0o400)).unwrap();
        assert!(MachineKey::load(&paths).unwrap().is_some());
    }

    /// On macOS a list beside the mode can let others in, and `chmod 600` does not take it away.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_key_that_a_list_of_rights_opens_is_refused() {
        let (_dir, paths) = home();
        MachineKey::load_or_create(&paths).unwrap();
        let chmod = |args: &[&str]| {
            let mut chmod = std::process::Command::new("/bin/chmod");
            let done = chmod.args(args).arg(place(&paths)).output().unwrap();
            assert!(done.status.success(), "{done:?}");
        };
        chmod(&["+a", "everyone allow read"]);
        chmod(&["600"]);
        let error = MachineKey::load(&paths).unwrap_err();
        assert_eq!(error.code, ErrorCode::Denied);
        assert!(error.message.contains("access control list"), "{error:?}");
        assert!(error.hint.unwrap().contains("chmod -N"));
        assert!(MachineKey::load_or_create(&paths).is_err());
        chmod(&["-N"]);
        assert!(MachineKey::load(&paths).unwrap().is_some());
    }

    /// On Windows a file is as private as its list of rights.
    #[cfg(windows)]
    #[test]
    fn a_key_that_others_can_read_is_refused() {
        let (_dir, paths) = home();
        MachineKey::load_or_create(&paths).unwrap();
        let file = std::fs::File::open(place(&paths)).unwrap();
        assert_eq!(open_to_others(&file).unwrap(), None);
        let done = std::process::Command::new("icacls")
            .arg(place(&paths))
            .args(["/grant", "*S-1-1-0:(R)"])
            .output()
            .unwrap();
        assert!(done.status.success(), "{done:?}");
        let error = MachineKey::load(&paths).unwrap_err();
        assert_eq!(error.code, ErrorCode::Denied);
        assert!(error.message.contains("S-1-1-0"), "{error:?}");
        assert!(MachineKey::load_or_create(&paths).is_err());
    }
}
