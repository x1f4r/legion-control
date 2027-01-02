//! Sending only what changed of a file the other end holds an older version of.
//!
//! Both versions are cut into blocks of one size, and blocks at the same place are compared by
//! hash, so an edit in place or an append costs the blocks it touched. What moved within the file
//! is not looked for. [`PatchedReader`] then gives the whole new file, from the ranges that were
//! sent and the old file, to whoever would have read all of it from the sender.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use legion_os::open_regular::{OpenRegularError, open_regular_read_nofollow};

use crate::error::{Error, Result, classify_io};
use crate::hash::{Hash, hash_blocks, hash_of_blocks};
use crate::manifest::Timestamp;
use crate::platform;

/// A part of a file: where it starts and how long it is.
pub type ByteRange = (u64, u64);

/// The smallest block compared. Smaller ones find less to leave out than their hashes cost.
pub const MIN_BLOCK_LEN: u64 = 64 * 1024;

/// The most blocks a file is cut into, which bounds the list of their hashes (4 MiB) and of the
/// ranges that changed.
pub const MAX_BLOCKS: u64 = 65_536;

/// How long one block's hash is in [`FileBlocks::hashes`].
const HASH_HEX_LEN: usize = 64;

/// The block length that cuts a file of `size` bytes into at most [`MAX_BLOCKS`].
pub fn block_len(size: u64) -> u64 {
    size.div_ceil(MAX_BLOCKS)
        .next_power_of_two()
        .max(MIN_BLOCK_LEN)
}

/// The hash of every block of a file, or of the start of one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileBlocks {
    /// The file's length when it was opened.
    pub size: u64,
    /// The file's modification time when it was opened.
    pub mtime: Timestamp,
    /// What BLAKE3 makes of each block in order, 64 hex digits each with nothing between them. The
    /// last block may be short. It is the block's chaining value at its place in the file and not
    /// the hash of its bytes alone, so that the same reading gives the whole file's hash too.
    pub hashes: String,
}

impl FileBlocks {
    /// Hashes the first `length` bytes of the regular file at `path`, or all it has, in blocks of
    /// `block` bytes. `path` must name the file itself, not a link to it. Refuses a block length that
    /// would give more than [`MAX_BLOCKS`].
    pub fn read(path: &Path, block: u64, length: u64) -> Result<Self> {
        Self::read_and_hash(path, block, length).map(|(blocks, _)| blocks)
    }

    /// Hashes a whole file in blocks and as a whole while reading it once. Nothing for a file of
    /// one block, and for one that grew meanwhile.
    pub fn read_whole(path: &Path, block: u64) -> Result<Option<(Self, Hash)>> {
        let (blocks, whole) = Self::read_and_hash(path, block, u64::MAX)?;
        Ok(whole.map(|hash| (blocks, hash)))
    }

    fn read_and_hash(path: &Path, block: u64, length: u64) -> Result<(Self, Option<Hash>)> {
        let conflict = |reason: String| Error::Conflict {
            path: path.to_path_buf(),
            reason,
        };
        let (file, meta) = open_regular(path)?;
        let size = meta.len();
        let length = length.min(size);
        if block < MIN_BLOCK_LEN || !block.is_power_of_two() || length.div_ceil(block) > MAX_BLOCKS
        {
            return Err(conflict(format!(
                "{length} bytes of it cannot be compared in blocks of {block} bytes"
            )));
        }
        let values = hash_blocks(&file, length, block)
            .map_err(|err| classify_io(path, err))?
            .ok_or_else(|| conflict("it shrank while it was read".to_owned()))?;
        // A byte past the end means it grew, and then this is not the hash of what it holds.
        let all = length == size && matches!(platform::read_at(&file, &mut [0u8; 1], size), Ok(0));
        let whole = all.then(|| hash_of_blocks(&values, size, block)).flatten();
        let mut hex = String::with_capacity(values.len() * HASH_HEX_LEN);
        for value in values {
            hex.push_str(&Hash::from_bytes(value).to_hex());
        }
        let blocks = Self {
            size,
            mtime: Timestamp::from_metadata(&meta),
            hashes: hex,
        };
        Ok((blocks, whole))
    }
}

/// Whether `hashes` has one hash for each block of `size` bytes. What the hashes say
/// needs no check: a wrong one costs bytes or fails the whole file's hash, nothing else.
pub fn hashes_cover(hashes: &str, size: u64, block: u64) -> bool {
    usize::try_from(size.div_ceil(block))
        .ok()
        .and_then(|count| count.checked_mul(HASH_HEX_LEN))
        == Some(hashes.len())
}

/// What of a file of `size` bytes differs from an older version, given the hashes of the blocks of
/// both: whole blocks (the last may be short), joined where they touch.
pub fn changed_ranges(new: &str, old: &str, size: u64, block: u64) -> Vec<ByteRange> {
    let mut old = old.as_bytes().chunks(HASH_HEX_LEN);
    let mut ranges: Vec<ByteRange> = Vec::new();
    let mut at = 0;
    for hash in new.as_bytes().chunks(HASH_HEX_LEN) {
        let len = block.min(size - at);
        if old.next() != Some(hash) {
            match ranges.last_mut() {
                Some((start, held)) if *start + *held == at => *held += len,
                _ => ranges.push((at, len)),
            }
        }
        at += len;
    }
    ranges
}

/// How many bytes `ranges` hold.
pub fn ranges_len(ranges: &[ByteRange]) -> u64 {
    ranges.iter().map(|(_, len)| len).sum()
}

/// The part of `ranges` from `offset` on.
pub fn ranges_from(ranges: &[ByteRange], offset: u64) -> Vec<ByteRange> {
    ranges
        .iter()
        .filter(|(start, len)| start + len > offset)
        .map(|(start, len)| {
            let from = (*start).max(offset);
            (from, start + len - from)
        })
        .collect()
}

/// Checks ranges a peer sent: in order, not empty, apart from each other, inside a file of `size`
/// bytes and no more than there can be blocks. Every other function here relies on that.
pub fn check_ranges(ranges: &[ByteRange], size: u64) -> std::result::Result<(), String> {
    if ranges.len() as u64 > MAX_BLOCKS {
        return Err(format!("there are more than {MAX_BLOCKS} ranges"));
    }
    let mut end = 0;
    for (start, len) in ranges {
        let next = start.checked_add(*len).filter(|next| *next <= size);
        match next {
            Some(next) if *start >= end && *len > 0 => end = next,
            _ => {
                return Err(format!(
                    "the range of {len} bytes at {start} is empty, out of order or past the end at {size}"
                ));
            }
        }
    }
    Ok(())
}

/// Where the last part that no range holds ends: nothing from there on is read from the old file.
fn shared_end(ranges: &[ByteRange], size: u64) -> u64 {
    let mut end = size;
    for (start, len) in ranges.iter().rev() {
        if start + len < end {
            break;
        }
        end = *start;
    }
    end
}

/// The older version of a file about to be replaced, opened once, so what is read is one file
/// whatever takes its name meanwhile.
#[derive(Debug)]
pub struct OldFile {
    file: File,
}

impl OldFile {
    /// Opens `path`, which must be a regular file itself, not a link to one, and hold all that
    /// `ranges` leaves out of a file of `size` bytes.
    pub fn open(path: &Path, ranges: &[ByteRange], size: u64) -> Result<Self> {
        let conflict = |reason: &str| Error::Conflict {
            path: path.to_path_buf(),
            reason: reason.to_owned(),
        };
        let (file, meta) = open_regular(path)?;
        // The name must still lead to the file that was opened, and without a link in between.
        let named = platform::symlink_file_identity(path).map_err(|err| classify_io(path, err))?;
        let opened = platform::open_file_identity(&file).map_err(|err| classify_io(path, err))?;
        if !named.same_file(&opened) {
            return Err(conflict("it is a link, or it was replaced"));
        }
        if meta.len() < shared_end(ranges, size) {
            return Err(conflict("it is shorter than what is to be kept of it"));
        }
        Ok(Self { file })
    }
}

/// Reads a whole new file: what `ranges` hold from `changed`, where the sender sends just that,
/// and the rest from the old file.
///
/// An old file that changes meanwhile gives a wrong file, and one that can no longer be read gives
/// zeros. Neither is told apart here: the whole file's hash, which every receiver checks before it
/// keeps a file, fails for both.
#[derive(Debug)]
pub struct PatchedReader<R> {
    /// None once nothing more is read from it: Windows cannot replace a file that is open.
    old: Option<File>,
    shared_end: u64,
    changed: R,
    ranges: VecDeque<ByteRange>,
    at: u64,
    size: u64,
}

impl<R: Read> PatchedReader<R> {
    /// Reads a file of `size` bytes from `offset` on. `changed` gives [`ranges_from`] `offset`.
    pub fn new(old: OldFile, changed: R, ranges: &[ByteRange], offset: u64, size: u64) -> Self {
        let shared_end = shared_end(ranges, size);
        Self {
            old: (offset < shared_end).then_some(old.file),
            shared_end,
            changed,
            ranges: ranges_from(ranges, offset).into(),
            at: offset,
            size,
        }
    }
}

impl<R: Read> Read for PatchedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let (start, len) = self.ranges.front().copied().unwrap_or((self.size, 0));
        let sent = start <= self.at;
        let end = if sent { start + len } else { start };
        let want = usize::try_from(end.saturating_sub(self.at))
            .unwrap_or(buf.len())
            .min(buf.len());
        if want == 0 {
            return Ok(0);
        }
        let buf = &mut buf[..want];
        let read = if sent {
            self.changed.read(buf)?
        } else {
            let read = match &self.old {
                Some(old) => platform::read_at(old, buf, self.at),
                None => Ok(0),
            };
            match read {
                Ok(read) if read > 0 => read,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => return Err(err),
                _ => {
                    buf.fill(0);
                    want
                }
            }
        };
        self.at += read as u64;
        if sent && self.at == end {
            self.ranges.pop_front();
        }
        if self.at >= self.shared_end {
            self.old = None;
        }
        Ok(read)
    }
}

fn open_regular(path: &Path) -> Result<(File, std::fs::Metadata)> {
    open_regular_read_nofollow(path).map_err(|err| match err {
        OpenRegularError::IsDirectory | OpenRegularError::NotRegularFile => Error::Conflict {
            path: path.to_path_buf(),
            reason: "it is not a regular file".to_owned(),
        },
        OpenRegularError::Io(err) => classify_io(path, err),
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Cursor;

    use super::*;

    const B: u64 = MIN_BLOCK_LEN;

    fn bytes(len: u64, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|at| (at / 251) as u8 ^ (at % 253) as u8 ^ seed)
            .collect()
    }

    /// What changed from `old` to `new`, and the new file put together from it and `old`.
    fn patched(old: &[u8], new: &[u8], offset: u64) -> (Vec<ByteRange>, Vec<u8>) {
        let dir = tempfile::tempdir().unwrap();
        let (old_path, new_path) = (dir.path().join("old"), dir.path().join("new"));
        fs::write(&old_path, old).unwrap();
        fs::write(&new_path, new).unwrap();
        let size = new.len() as u64;
        let (a, b) = (
            FileBlocks::read(&old_path, B, size).unwrap(),
            FileBlocks::read(&new_path, B, size).unwrap(),
        );
        assert!(hashes_cover(&a.hashes, a.size.min(size), B));
        assert!(hashes_cover(&b.hashes, b.size, B));
        let ranges = changed_ranges(&b.hashes, &a.hashes, size, B);
        check_ranges(&ranges, size).unwrap();
        let sent: Vec<u8> = ranges_from(&ranges, offset)
            .iter()
            .flat_map(|(at, len)| new[*at as usize..(at + len) as usize].to_vec())
            .collect();
        let old = OldFile::open(&old_path, &ranges, size).unwrap();
        let mut reader = PatchedReader::new(old, Cursor::new(sent), &ranges, offset, size);
        let mut whole = Vec::new();
        reader.read_to_end(&mut whole).unwrap();
        assert!(reader.old.is_none(), "the old file stays open");
        (ranges, whole)
    }

    #[test]
    fn a_patched_file_is_the_new_one_wherever_it_changed() {
        let old = bytes(10 * B + 1000, 0);
        let mut middle = old.clone();
        middle[(3 * B) as usize + 7] ^= 1;
        let mut ends = old.clone();
        ends[0] ^= 1;
        *ends.last_mut().unwrap() ^= 1;
        let mut appended = old.clone();
        appended.extend_from_slice(&bytes(2 * B, 9));
        let cases: [(&str, Vec<u8>, Vec<ByteRange>); 7] = [
            ("same", old.clone(), vec![]),
            ("middle", middle, vec![(3 * B, B)]),
            ("both ends", ends, vec![(0, B), (10 * B, 1000)]),
            ("appended", appended, vec![(10 * B, 2 * B + 1000)]),
            ("cut at a block", old[..(4 * B) as usize].to_vec(), vec![]),
            (
                "cut in a block",
                old[..(4 * B) as usize + 5].to_vec(),
                vec![],
            ),
            ("nothing left", vec![], vec![]),
        ];
        for (what, new, changed) in cases {
            for offset in [0, 5, 3 * B, 3 * B + 9, new.len() as u64] {
                let offset = offset.min(new.len() as u64);
                let (ranges, whole) = patched(&old, &new, offset);
                assert_eq!(ranges, changed, "{what}");
                assert!(whole == new[offset as usize..], "{what} from {offset}");
            }
        }
    }

    #[test]
    fn ranges_a_peer_sent_are_checked() {
        assert!(check_ranges(&[(0, 5), (5, 5), (20, 1)], 21).is_ok());
        for wrong in [
            vec![(0, 0)],
            vec![(5, 5), (0, 5)],
            vec![(0, 5), (4, 5)],
            vec![(20, 2)],
            vec![(u64::MAX, 2)],
            vec![(0, 1); MAX_BLOCKS as usize + 1],
        ] {
            assert!(check_ranges(&wrong, 21).is_err());
        }
        assert_eq!(ranges_from(&[(0, 5), (8, 4)], 9), [(9, 3)]);
        assert_eq!(ranges_from(&[(0, 5), (8, 4)], 12), []);
    }

    #[test]
    fn the_list_of_hashes_stays_bounded() {
        assert_eq!(block_len(0), B);
        assert_eq!(block_len(1 << 30), B);
        for size in [B * MAX_BLOCKS, B * MAX_BLOCKS + 1, 1 << 40, u64::MAX] {
            assert!(size.div_ceil(block_len(size)) <= MAX_BLOCKS, "{size}");
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sparse");
        let file = File::create(&path).unwrap();
        file.set_len(B * MAX_BLOCKS + 1).unwrap();
        assert!(FileBlocks::read(&path, B, u64::MAX).is_err());
        assert!(FileBlocks::read(&path, 1, 1).is_err());
        assert!(FileBlocks::read(&path, 3 * B, 1).is_err());
        assert!(FileBlocks::read(dir.path(), B, 1).is_err());
        // Only what is asked for counts, and only that is read.
        let start = FileBlocks::read(&path, B, B + 1).unwrap();
        assert_eq!(start.size, B * MAX_BLOCKS + 1);
        assert!(hashes_cover(&start.hashes, B + 1, B));
    }

    #[test]
    fn one_reading_gives_the_blocks_and_the_hash_of_the_whole_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        // From 16 MiB on it is hashed on several threads, each taking 4 MiB at a time.
        let big = bytes(20 * 1024 * 1024 + 7, 3);
        for len in [B + 1, 2 * B, 7 * B + 1024, big.len() as u64] {
            let data = &big[..len as usize];
            fs::write(&path, data).unwrap();
            for block in [B, 4 * B] {
                let read = FileBlocks::read_whole(&path, block).unwrap();
                if len <= block {
                    assert!(read.is_none(), "{len} in {block}");
                    continue;
                }
                let (blocks, hash) = read.unwrap();
                assert_eq!(hash, crate::hash::hash_bytes(data), "{len} in {block}");
                assert_eq!(
                    blocks,
                    FileBlocks::read(&path, block, u64::MAX).unwrap(),
                    "{len} in {block}"
                );
                assert!(hashes_cover(&blocks.hashes, len, block));
            }
        }
        fs::write(&path, b"").unwrap();
        assert!(FileBlocks::read_whole(&path, B).unwrap().is_none());
    }

    #[test]
    fn an_old_file_that_cannot_give_its_part_never_passes_for_the_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old");
        fs::write(&path, bytes(2 * B, 1)).unwrap();
        assert!(
            OldFile::open(&path, &[(0, B)], 3 * B).is_err(),
            "too short for the last block"
        );
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert!(OldFile::open(&link, &[], 2 * B).is_err());
            // Nor is a link read that took the place of a file since its path was checked.
            assert!(OldFile::open(&path, &[], 2 * B).is_ok());
            for refused in [
                FileBlocks::read(&link, B, 2 * B).err(),
                crate::hash::hash_file(&link).err(),
                crate::open_get_range(&link, 0, None).err(),
                crate::open_get_ranges(&link, vec![(0, B)]).err(),
            ] {
                assert!(
                    matches!(refused, Some(Error::Conflict { .. })),
                    "{refused:?}"
                );
            }
        }

        let old = OldFile::open(&path, &[], 2 * B).unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(B)
            .unwrap();
        let mut whole = Vec::new();
        PatchedReader::new(old, io::empty(), &[], 0, 2 * B)
            .read_to_end(&mut whole)
            .unwrap();
        assert_eq!(whole.len() as u64, 2 * B);
        assert!(whole[B as usize..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn a_sender_that_stops_early_ends_the_file_there() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old");
        fs::write(&path, bytes(2 * B, 1)).unwrap();
        let old = OldFile::open(&path, &[(0, B)], 2 * B).unwrap();
        let mut whole = Vec::new();
        PatchedReader::new(old, &[7u8; 100][..], &[(0, B)], 0, 2 * B)
            .read_to_end(&mut whole)
            .unwrap();
        assert_eq!(whole, [7u8; 100]);
    }
}
