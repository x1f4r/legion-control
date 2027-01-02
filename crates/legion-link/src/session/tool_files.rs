//! Lists of tools on disk, each in a file named by its hash.

use std::fs::{self, DirBuilder, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use legion_os::atomic::{WriteOptions, write_atomic};
use legion_proto::ToolsResult;
use legion_wire::{canonical_tools, clean, tools_hash};
use serde_json::Value;

use super::ToolCache;

/// How many lists are kept. A machine has a new one after an update of legion or a change of its
/// plugins, and the oldest go first.
const MOST_LISTS: usize = 16;
/// The largest list that is kept.
const LARGEST: usize = 4 * 1024 * 1024;
/// After this time a file that never got its name was left behind by a program that was killed.
const ABANDONED: Duration = Duration::from_secs(3600);

type Refused = dyn Fn(&str, &str) + Send + Sync;

/// A [`ToolCache`] in a folder that only this user can write to.
///
/// A file holds a list as it arrived, so that it is read back in the order it was sent in. Its hash
/// is worked out again each time, so a list that somebody changed no longer gives its name and is
/// not used.
pub struct ToolFiles {
    folder: PathBuf,
    refused: Box<Refused>,
}

impl ToolFiles {
    /// Keeps the lists in this folder, which is made when the first one is kept. `refused` is
    /// called for a list that does not give the hash told for it, with that hash and its real one.
    pub fn new(
        folder: impl Into<PathBuf>,
        refused: impl Fn(&str, &str) + Send + Sync + 'static,
    ) -> ToolFiles {
        ToolFiles {
            folder: folder.into(),
            refused: Box::new(refused),
        }
    }

    /// Where the list with this hash is. The hash is the word of another machine, so it only
    /// becomes a file name if it can be one of ours.
    fn path(&self, hash: &str) -> Option<PathBuf> {
        let digit = |byte: u8| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
        (hash.len() == 32 && hash.bytes().all(digit))
            .then(|| self.folder.join(format!("{hash}.json")))
    }

    /// What the file holds, if that still gives its hash.
    fn load(&self, hash: &str) -> Option<Value> {
        let mut bytes = Vec::new();
        File::open(self.path(hash)?)
            .ok()?
            .take(LARGEST as u64 + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        let list = serde_json::from_slice(&bytes).ok()?;
        (hash_of(&list) == hash).then_some(list)
    }

    /// Other programs of this user read and write here at the same time, so a file gets its name
    /// when it is whole.
    fn write(&self, to: &Path, bytes: &[u8]) -> io::Result<()> {
        let mut folder = DirBuilder::new();
        folder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut folder, 0o700);
        folder.create(&self.folder)?;
        write_atomic(to, bytes, WriteOptions::with_mode(0o600).no_sync(true))
            .map_err(io::Error::other)?;
        self.drop_oldest()
    }

    fn drop_oldest(&self) -> io::Result<()> {
        let mut lists = Vec::new();
        for entry in fs::read_dir(&self.folder)?.flatten() {
            // One that another program has just removed or renamed needs nothing.
            let Ok(written) = entry.metadata().and_then(|about| about.modified()) else {
                continue;
            };
            let file = entry.path();
            if file.extension().is_some_and(|end| end == "json") {
                lists.push((written, file));
            } else if written.elapsed().is_ok_and(|age| age > ABANDONED) {
                let _ = fs::remove_file(file);
            }
        }
        lists.sort();
        for (_, file) in lists.iter().rev().skip(MOST_LISTS) {
            let _ = fs::remove_file(file);
        }
        Ok(())
    }
}

fn hash_of(list: &Value) -> String {
    tools_hash(&canonical_tools(list))
}

impl ToolCache for ToolFiles {
    fn get(&self, hash: &str) -> Option<ToolsResult> {
        // What the answer said about the list was for that one answer.
        let list: ToolsResult = serde_json::from_value(self.load(hash)?).ok()?;
        Some(list.tools.into())
    }

    fn put(&self, hash: &str, raw: &Value) {
        let gives = hash_of(raw);
        if gives != hash {
            let told: String = clean(hash).chars().take(64).collect();
            return (self.refused)(&told, &gives);
        }
        if self.load(hash).is_none()
            && let Some(path) = self.path(hash)
            && let Ok(bytes) = serde_json::to_vec(raw)
            && bytes.len() <= LARGEST
        {
            // A list that cannot be kept is asked for again, which is all that is lost.
            let _ = self.write(&path, &bytes);
        }
    }
}

impl std::fmt::Debug for ToolFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolFiles")
            .field("folder", &self.folder)
            .finish_non_exhaustive()
    }
}
