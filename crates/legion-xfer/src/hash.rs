//! Streaming BLAKE3 hashing, wire formatting, and pass-through stream wrappers.

use std::cmp::Ordering;
use std::fmt;
use std::fs::{File, Metadata};
use std::io::{self, Read, Seek, Write};
use std::num::NonZeroUsize;
use std::path::Path;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::thread;

use blake3::hazmat::{
    ChainingValue, HasherExt, Mode, left_subtree_len, merge_subtrees_non_root, merge_subtrees_root,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::{Error, Result, classify_io};
use crate::platform;

/// Algorithm prefix carried by every formatted digest so future algorithms remain distinguishable.
pub const PREFIX: &str = "blake3:";

/// Fixed chunk size used for streaming file hashes to keep memory usage bounded.
const STREAM_BUFFER_SIZE: usize = 64 * 1024;

/// Files at least this big are hashed on several threads at once; below it, starting them costs
/// more than it saves.
const PARALLEL_MIN_LEN: u64 = 16 * 1024 * 1024;

/// The most bytes one thread hashes as a single piece: a whole subtree of the BLAKE3 tree, so the
/// pieces' chaining values combine into exactly the digest of one pass.
const PARALLEL_PIECE_LEN: u64 = 4 * 1024 * 1024;

/// The most threads one file is hashed on.
const PARALLEL_THREADS: usize = 8;

/// Threads helping to hash big files right now, across every hash in the process.
static HASH_HELPERS: AtomicUsize = AtomicUsize::new(0);

/// How many bytes each hashing thread reads at a time.
const PARALLEL_BUFFER_SIZE: usize = 256 * 1024;

/// A 256-bit BLAKE3 digest formatted on the wire as `blake3:<64 lowercase hex chars>`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Hash(blake3::Hash);

impl Hash {
    /// Wraps raw 32-byte digest material directly.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(blake3::Hash::from_bytes(bytes))
    }

    /// Returns the raw 32-byte digest.
    pub fn as_bytes(&self) -> &[u8; 32] {
        self.0.as_bytes()
    }

    /// Returns the 64-character lowercase hexadecimal representation without the algorithm prefix.
    pub fn to_hex(&self) -> String {
        self.0.to_hex().to_string()
    }
}

impl PartialOrd for Hash {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Hash {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_bytes().cmp(other.as_bytes())
    }
}

impl AsRef<[u8]> for Hash {
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl From<[u8; 32]> for Hash {
    fn from(bytes: [u8; 32]) -> Self {
        Self::from_bytes(bytes)
    }
}

impl From<blake3::Hash> for Hash {
    fn from(hash: blake3::Hash) -> Self {
        Self(hash)
    }
}

impl fmt::Display for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{PREFIX}{}", self.0.to_hex())
    }
}

impl fmt::Debug for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Hash({self})")
    }
}

impl FromStr for Hash {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let Some(hex) = s.strip_prefix(PREFIX) else {
            return Err(Error::InvalidHash {
                input: s.to_string(),
                reason: format!("expected '{PREFIX}' prefix"),
            });
        };
        if hex.len() != 64 {
            return Err(Error::InvalidHash {
                input: s.to_string(),
                reason: format!("expected 64 hex characters, got {}", hex.len()),
            });
        }
        let mut bytes = [0u8; 32];
        let raw = hex.as_bytes();
        for (i, slot) in bytes.iter_mut().enumerate() {
            let hi = decode_hex_nibble(raw[i * 2]).ok_or_else(|| Error::InvalidHash {
                input: s.to_string(),
                reason: "contains non-hex character".to_string(),
            })?;
            let lo = decode_hex_nibble(raw[i * 2 + 1]).ok_or_else(|| Error::InvalidHash {
                input: s.to_string(),
                reason: "contains non-hex character".to_string(),
            })?;
            *slot = (hi << 4) | lo;
        }
        Ok(Self::from_bytes(bytes))
    }
}

fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

impl Serialize for Hash {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Hash {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// Computes the BLAKE3 digest of an in-memory slice.
pub fn hash_bytes(bytes: &[u8]) -> Hash {
    Hash(blake3::hash(bytes))
}

/// Hashes an already open stream for the sync engine, counting only bytes actually read.
pub fn hash_reader(reader: &mut impl Read) -> Result<(Hash, u64)> {
    let mut reader = HashingReader::new(reader);
    // Without an explicit buffer io::copy requests only 8 KiB per file read.
    let mut buffered = io::BufReader::with_capacity(STREAM_BUFFER_SIZE, &mut reader);
    io::copy(&mut buffered, &mut io::sink())?;
    Ok((reader.hash(), reader.bytes_read()))
}

/// Computes the BLAKE3 digest of a regular file on disk using constant memory without blocking on
/// FIFOs or special files. `path` must name the file itself, not a link to it.
pub fn hash_file(path: &Path) -> Result<Hash> {
    let (mut file, meta) = open_to_hash(path)?;
    hash_open_file(&mut file, meta.len(), |_| Ok(()))
        .map(|(digest, _)| digest)
        .map_err(|error| classify_io(path, error))
}

/// Opens what [`hash_file`] hashes, for a caller that goes on with the same file afterwards.
pub(crate) fn open_to_hash(path: &Path) -> Result<(File, Metadata)> {
    legion_os::open_regular::open_regular_read_nofollow(path).map_err(|err| match err {
        legion_os::open_regular::OpenRegularError::IsDirectory
        | legion_os::open_regular::OpenRegularError::NotRegularFile => Error::Conflict {
            path: path.to_path_buf(),
            reason: "source path is not a regular file".to_string(),
        },
        legion_os::open_regular::OpenRegularError::Io(io_err) => classify_io(path, io_err),
    })
}

/// Hashes a freshly opened regular file, returning the digest and actual byte count.
/// Each reader reports the number of bytes processed in this chunk. Returning an error
/// cancels the whole operation and waits for all helpers. If the file changes length
/// during parallel reads the sequential retry may report the same bytes again.
pub fn hash_open_file(
    file: &mut File,
    len: u64,
    progress: impl Fn(usize) -> io::Result<()> + Sync,
) -> io::Result<(Hash, u64)> {
    // Limit the piece vectors even for a sparse file with a huge logical length.
    if (PARALLEL_MIN_LEN..=1024 * 1024 * PARALLEL_PIECE_LEN).contains(&len) {
        let cores = thread::available_parallelism().map_or(1, NonZeroUsize::get);
        let helpers = Helpers::take(&HASH_HELPERS, helper_budget(cores));
        if helpers.0 > 0 {
            match hash_in_pieces(file, len, PARALLEL_PIECE_LEN, helpers.0 + 1, &progress) {
                Ok(Some(hash)) => return Ok((hash, len)),
                Ok(None) => file.rewind()?,
                Err(err) if err.kind() == io::ErrorKind::Unsupported => file.rewind()?,
                Err(err) => return Err(err),
            }
        }
    }
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; STREAM_BUFFER_SIZE];
    let mut bytes = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        bytes += n as u64;
        progress(n)?;
    }
    Ok((Hash(hasher.finalize()), bytes))
}

/// The chaining value of each `block` bytes of the first `len` bytes of `file`, in order, hashed on
/// several threads. `None` when the file turns out to be shorter.
///
/// `block` is a power of two and at least one BLAKE3 chunk, so each block is a subtree of the whole
/// file's tree: [`hash_of_blocks`] makes the file's digest of them without reading it again.
pub(crate) fn hash_blocks(
    file: &File,
    len: u64,
    block: u64,
) -> io::Result<Option<Vec<ChainingValue>>> {
    // Each thread takes a run of blocks at a time, so a disk is still read mostly in order.
    let run = block.max(PARALLEL_PIECE_LEN);
    let runs = len.div_ceil(run);
    let next = AtomicU64::new(0);
    let work = || -> io::Result<Option<Vec<(u64, ChainingValue)>>> {
        let mut buf = vec![0u8; PARALLEL_BUFFER_SIZE];
        let mut hashed = Vec::new();
        loop {
            let index = next.fetch_add(1, AtomicOrdering::Relaxed);
            if index >= runs {
                return Ok(Some(hashed));
            }
            let (mut at, end) = (index * run, len.min((index + 1) * run));
            let mut hasher = blake3::Hasher::new();
            while at < end {
                let want = usize::try_from(end - at).map_or(buf.len(), |left| left.min(buf.len()));
                let read = read_at_retrying(file, &mut buf[..want], at);
                if !matches!(read, Ok(read) if read > 0) {
                    // The other threads find nothing left to take.
                    next.store(runs, AtomicOrdering::Relaxed);
                    return read.map(|_| None);
                }
                let mut bytes = &buf[..read?];
                while !bytes.is_empty() {
                    let number = at / block;
                    let block_end = len.min((number + 1) * block);
                    if at == number * block {
                        hasher = blake3::Hasher::new();
                        hasher.set_input_offset(at);
                    }
                    let take = usize::try_from(block_end - at)
                        .map_or(bytes.len(), |left| left.min(bytes.len()));
                    hasher.update(&bytes[..take]);
                    bytes = &bytes[take..];
                    at += take as u64;
                    if at == block_end {
                        hashed.push((number, hasher.finalize_non_root()));
                    }
                }
            }
        }
    };
    let cores = thread::available_parallelism().map_or(1, NonZeroUsize::get);
    let helpers = if len < PARALLEL_MIN_LEN {
        0
    } else {
        helper_budget(cores)
    };
    let helpers = Helpers::take(&HASH_HELPERS, helpers);
    let parts = thread::scope(|scope| {
        let started: Vec<_> = (0..helpers.0)
            .filter_map(|_| {
                thread::Builder::new()
                    .name("legion-hash".to_owned())
                    .spawn_scoped(scope, work)
                    .ok()
            })
            .collect();
        // This thread takes blocks too, so the work is done even if no helper could start.
        let mut parts = vec![work()];
        parts.extend(started.into_iter().map(|helper| {
            helper
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("a hashing thread stopped")))
        }));
        parts
    });
    let mut hashed = Vec::new();
    for part in parts {
        match part? {
            Some(part) => hashed.extend(part),
            None => return Ok(None),
        }
    }
    hashed.sort_unstable_by_key(|(index, _)| *index);
    Ok(Some(hashed.into_iter().map(|(_, value)| value).collect()))
}

/// The digest of a file of `len` bytes, given the chaining values [`hash_blocks`] found for all of
/// it. `None` for a file of one block, which is no subtree of anything.
pub(crate) fn hash_of_blocks(values: &[ChainingValue], len: u64, block: u64) -> Option<Hash> {
    if len <= block {
        return None;
    }
    let mut values = values.iter().copied();
    let left = left_subtree_len(len);
    let left_cv = merge_pieces(left, block, &mut values)?;
    let right_cv = merge_pieces(len - left, block, &mut values)?;
    Some(Hash(merge_subtrees_root(&left_cv, &right_cv, Mode::Hash)))
}

/// How many threads may help hash big files at once, across the process, on a machine with
/// `cores` cores. With the thread each hash runs on, a hash leaves one core to the rest of the
/// node, and hashes running at once share the helpers rather than each starting their own.
fn helper_budget(cores: usize) -> usize {
    cores.saturating_sub(2).min(PARALLEL_THREADS - 1)
}

/// Helper threads one hash holds from a shared count, given back when it is dropped.
struct Helpers<'a>(usize, &'a AtomicUsize);

impl<'a> Helpers<'a> {
    /// Takes the helpers `held` leaves free under `budget`, none if every one is taken.
    fn take(held: &'a AtomicUsize, budget: usize) -> Self {
        let mut taken = held.load(AtomicOrdering::Relaxed);
        loop {
            let free = budget.saturating_sub(taken);
            if free == 0 {
                return Self(0, held);
            }
            match held.compare_exchange_weak(
                taken,
                taken + free,
                AtomicOrdering::Relaxed,
                AtomicOrdering::Relaxed,
            ) {
                Ok(_) => return Self(free, held),
                Err(now) => taken = now,
            }
        }
    }
}

impl Drop for Helpers<'_> {
    fn drop(&mut self) {
        self.1.fetch_sub(self.0, AtomicOrdering::Relaxed);
    }
}

/// Hashes the first `len` bytes of `file` on up to `threads` threads, `piece_len` bytes at most to
/// a piece, giving the digest one pass over the same bytes gives. `None` when the file turns out
/// not to be `len` bytes long, so its bytes are not the ones that were split up.
///
/// The pieces are the subtrees of the BLAKE3 tree no longer than `piece_len`, found by splitting
/// the input the way BLAKE3 does; their chaining values are merged up that same tree.
fn hash_in_pieces(
    file: &File,
    len: u64,
    piece_len: u64,
    threads: usize,
    progress: &(impl Fn(usize) -> io::Result<()> + Sync),
) -> io::Result<Option<Hash>> {
    // BLAKE3 splits only inputs longer than one chunk, so a piece is at least that long.
    if len <= piece_len || piece_len < blake3::CHUNK_LEN as u64 {
        return Ok(None);
    }
    let mut pieces = Vec::new();
    split_into_pieces(0, len, piece_len, &mut pieces);

    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let work = || hash_pieces(file, &pieces, &next, &stop, progress);
    let mut hashed: Vec<(usize, ChainingValue)> = Vec::with_capacity(pieces.len());
    let outcome = thread::scope(|scope| -> io::Result<bool> {
        let helpers: Vec<_> = (1..threads.min(pieces.len()))
            .filter_map(|_| {
                thread::Builder::new()
                    .name("legion-hash".to_owned())
                    .spawn_scoped(scope, work)
                    .ok()
            })
            .collect();
        // This thread takes pieces too, so the hash finishes even if no helper could start.
        let mut whole = collect_pieces(work(), &mut hashed);
        for helper in helpers {
            let done = helper
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("a hashing thread stopped")));
            whole = whole.and_then(|whole| Ok(collect_pieces(done, &mut hashed)? && whole));
        }
        whole
    })?;
    if !outcome || hashed.len() != pieces.len() {
        return Ok(None);
    }
    // A byte past `len` means the file grew: the digest of the first `len` bytes is not its own.
    let mut probe = [0u8; 1];
    if read_at_retrying(file, &mut probe, len)? != 0 {
        return Ok(None);
    }

    hashed.sort_unstable_by_key(|(index, _)| *index);
    let values: Vec<ChainingValue> = hashed.into_iter().map(|(_, cv)| cv).collect();
    Ok(hash_of_blocks(&values, len, piece_len))
}

/// Adds one thread's pieces to `hashed`; `false` when that thread found the file shorter.
fn collect_pieces(
    done: io::Result<Option<Vec<(usize, ChainingValue)>>>,
    hashed: &mut Vec<(usize, ChainingValue)>,
) -> io::Result<bool> {
    match done? {
        Some(pieces) => {
            hashed.extend(pieces);
            Ok(true)
        }
        None => Ok(false),
    }
}

/// The subtrees, in order, that cover `len` bytes from `offset` with none longer than `piece_len`.
fn split_into_pieces(offset: u64, len: u64, piece_len: u64, pieces: &mut Vec<(u64, u64)>) {
    if len <= piece_len {
        pieces.push((offset, len));
        return;
    }
    let left = left_subtree_len(len);
    split_into_pieces(offset, left, piece_len, pieces);
    split_into_pieces(offset + left, len - left, piece_len, pieces);
}

/// The chaining value of the subtree of `len` bytes whose pieces come next in `values`.
fn merge_pieces(
    len: u64,
    piece_len: u64,
    values: &mut impl Iterator<Item = ChainingValue>,
) -> Option<ChainingValue> {
    if len <= piece_len {
        return values.next();
    }
    let left = left_subtree_len(len);
    let left_cv = merge_pieces(left, piece_len, values)?;
    let right_cv = merge_pieces(len - left, piece_len, values)?;
    Some(merge_subtrees_non_root(&left_cv, &right_cv, Mode::Hash))
}

/// Hashes pieces until none is left, returning each one's index and chaining value; `None` when
/// a piece turned out to run past the end of the file.
fn hash_pieces(
    file: &File,
    pieces: &[(u64, u64)],
    next: &AtomicUsize,
    stop: &AtomicBool,
    progress: &(impl Fn(usize) -> io::Result<()> + Sync),
) -> io::Result<Option<Vec<(usize, ChainingValue)>>> {
    let mut buf = vec![0u8; PARALLEL_BUFFER_SIZE];
    let mut hashed = Vec::new();
    while !stop.load(AtomicOrdering::Relaxed) {
        let index = next.fetch_add(1, AtomicOrdering::Relaxed);
        let Some(&(offset, len)) = pieces.get(index) else {
            break;
        };
        let mut hasher = blake3::Hasher::new();
        hasher.set_input_offset(offset);
        let mut done = 0u64;
        while done < len {
            let want = usize::try_from(len - done).map_or(buf.len(), |left| left.min(buf.len()));
            let n = match read_at_retrying(file, &mut buf[..want], offset + done) {
                Ok(n) => n,
                Err(err) => {
                    stop.store(true, AtomicOrdering::Relaxed);
                    return Err(err);
                }
            };
            if n == 0 {
                stop.store(true, AtomicOrdering::Relaxed);
                return Ok(None);
            }
            hasher.update(&buf[..n]);
            done += n as u64;
            if let Err(e) = progress(n) {
                stop.store(true, AtomicOrdering::Relaxed);
                return Err(e);
            }
            if stop.load(AtomicOrdering::Relaxed) {
                return Ok(None);
            }
        }
        hashed.push((index, hasher.finalize_non_root()));
    }
    Ok(Some(hashed))
}

fn read_at_retrying(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    loop {
        match platform::read_at(file, buf, offset) {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

/// Pass-through [`Read`] wrapper that feeds every byte read into a running BLAKE3 digest.
///
/// Useful when a pipeline wants to verify or record a stream's hash in one pass without buffering.
#[derive(Debug)]
pub struct HashingReader<R> {
    inner: R,
    hasher: blake3::Hasher,
    bytes: u64,
}

impl<R> HashingReader<R> {
    /// Wraps `inner` with a fresh hasher state.
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: blake3::Hasher::new(),
            bytes: 0,
        }
    }

    /// Snapshots the digest of all bytes read so far without consuming the reader.
    pub fn hash(&self) -> Hash {
        Hash(self.hasher.finalize())
    }

    /// Returns the total number of bytes read through this wrapper so far.
    pub fn bytes_read(&self) -> u64 {
        self.bytes
    }

    /// Borrows the wrapped reader.
    pub fn get_ref(&self) -> &R {
        &self.inner
    }

    /// Mutably borrows the wrapped reader.
    ///
    /// Reading directly from the inner reference bypasses digest tracking.
    pub fn get_mut(&mut self) -> &mut R {
        &mut self.inner
    }

    /// Drops the hasher and returns the wrapped reader.
    pub fn into_inner(self) -> R {
        self.inner
    }

    /// Consumes the wrapper and returns the inner reader, final digest, and byte count.
    pub fn finish(self) -> (R, Hash, u64) {
        let hash = Hash(self.hasher.finalize());
        (self.inner, hash, self.bytes)
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        self.bytes += n as u64;
        Ok(n)
    }
}

/// Pass-through [`Write`] wrapper that feeds every written byte into a running BLAKE3 digest.
///
/// Only the bytes actually accepted by the inner writer are hashed so short writes stay accurate.
#[derive(Debug)]
pub struct HashingWriter<W> {
    inner: W,
    hasher: blake3::Hasher,
    bytes: u64,
}

impl<W> HashingWriter<W> {
    /// Wraps `inner` with a fresh hasher state.
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: blake3::Hasher::new(),
            bytes: 0,
        }
    }

    /// Snapshots the digest of all bytes written so far without consuming the writer.
    pub fn hash(&self) -> Hash {
        Hash(self.hasher.finalize())
    }

    /// Returns the total number of bytes written through this wrapper so far.
    pub fn bytes_written(&self) -> u64 {
        self.bytes
    }

    /// Borrows the wrapped writer.
    pub fn get_ref(&self) -> &W {
        &self.inner
    }

    /// Mutably borrows the wrapped writer.
    ///
    /// Writing directly to the inner reference bypasses digest tracking.
    pub fn get_mut(&mut self) -> &mut W {
        &mut self.inner
    }

    /// Drops the hasher and returns the wrapped writer.
    pub fn into_inner(self) -> W {
        self.inner
    }

    /// Consumes the wrapper and returns the inner writer, final digest, and byte count.
    pub fn finish(self) -> (W, Hash, u64) {
        let hash = Hash(self.hasher.finalize());
        (self.inner, hash, self.bytes)
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.bytes += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Cursor;

    use super::*;

    #[test]
    fn format_parse_and_compare() {
        let empty = hash_bytes(b"");
        let expected_empty =
            "blake3:af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262";
        assert_eq!(empty.to_string(), expected_empty);

        let parsed: Hash = expected_empty.parse().unwrap();
        assert_eq!(parsed, empty);

        // Uppercase hex parses into the same digest and formats back lowercase.
        let upper = format!("blake3:{}", empty.to_hex().to_uppercase());
        let parsed_upper: Hash = upper.parse().unwrap();
        assert_eq!(parsed_upper, empty);
        assert_eq!(parsed_upper.to_string(), expected_empty);

        let hello = hash_bytes(b"hello");
        assert_ne!(empty, hello);
    }

    #[test]
    fn rejects_malformed_hash_strings() {
        for bad in [
            "",
            "sha256:af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262",
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262",
            "blake3:abcd",
            "blake3:zz1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262",
        ] {
            let err = bad.parse::<Hash>().unwrap_err();
            assert!(
                matches!(err, Error::InvalidHash { .. }),
                "expected InvalidHash for {bad:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn serde_round_trip() {
        let h = hash_bytes(b"legion");
        let json = serde_json::to_string(&h).unwrap();
        assert_eq!(json, format!("\"{h}\""));
        let decoded: Hash = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, h);
    }

    #[test]
    fn hash_reader_uses_large_reads_and_retries_interruptions() {
        struct Probe<'a> {
            remaining: &'a [u8],
            requests: Vec<usize>,
        }

        impl Read for Probe<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.requests.push(buf.len());
                if self.requests.len() == 1 {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                self.remaining.read(buf)
            }
        }

        let bytes = vec![42; 2 * STREAM_BUFFER_SIZE + 17];
        let mut probe = Probe {
            remaining: &bytes,
            requests: vec![],
        };
        let (digest, count) = hash_reader(&mut probe).unwrap();
        assert_eq!(digest, hash_bytes(&bytes));
        assert_eq!(count, bytes.len() as u64);
        // Interrupted, two full buffers, a short read and EOF.
        assert_eq!(probe.requests, [64 * 1024; 5]);
    }

    #[test]
    fn hash_file_streams_large_payload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("payload.bin");
        let data: Vec<u8> = (0..(256 * 1024 + 17)).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &data).unwrap();

        let from_file = hash_file(&path).unwrap();
        assert_eq!(from_file, hash_bytes(&data));
    }

    #[test]
    fn hash_file_reports_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");
        let err = hash_file(&missing).unwrap_err();
        assert!(matches!(err, Error::NotFound { path, .. } if path == missing));
    }

    #[test]
    fn hashing_reader_and_writer_match_direct_hash() {
        let data: Vec<u8> = (0..100_000).map(|i| (i * 31 % 256) as u8).collect();
        let expected = hash_bytes(&data);

        let mut reader = HashingReader::new(Cursor::new(data.as_slice()));
        let mut sink = HashingWriter::new(Vec::new());
        let copied = io::copy(&mut reader, &mut sink).unwrap();

        assert_eq!(copied, data.len() as u64);
        assert_eq!(reader.bytes_read(), data.len() as u64);
        assert_eq!(sink.bytes_written(), data.len() as u64);
        assert_eq!(reader.hash(), expected);
        assert_eq!(sink.hash(), expected);

        let (_, read_hash, read_len) = reader.finish();
        let (out, write_hash, write_len) = sink.finish();
        assert_eq!(read_hash, expected);
        assert_eq!(write_hash, expected);
        assert_eq!(read_len, data.len() as u64);
        assert_eq!(write_len, data.len() as u64);
        assert_eq!(out, data);
    }

    #[test]
    fn hashing_writer_handles_short_writes() {
        struct ShortWriter {
            buf: Vec<u8>,
            max_chunk: usize,
        }

        impl Write for ShortWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                let take = buf.len().min(self.max_chunk);
                self.buf.extend_from_slice(&buf[..take]);
                Ok(take)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let payload = b"short writes must only hash accepted bytes";
        let mut w = HashingWriter::new(ShortWriter {
            buf: Vec::new(),
            max_chunk: 5,
        });
        w.write_all(payload).unwrap();
        let (inner, hash, len) = w.finish();
        assert_eq!(inner.buf, payload);
        assert_eq!(len, payload.len() as u64);
        assert_eq!(hash, hash_bytes(payload));
    }

    /// Bytes that differ from offset to offset, so a piece hashed at the wrong place shows.
    fn varied_bytes(len: usize) -> Vec<u8> {
        let mut state = 0x9e37_79b9_u32;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state.to_le_bytes()[0]
            })
            .collect()
    }

    #[test]
    fn open_file_hash_counts_bytes_and_propagates_cancellation() {
        let data = varied_bytes(PARALLEL_MIN_LEN as usize + 11);
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&data).unwrap();
        file.rewind().unwrap();
        let count = AtomicUsize::new(0);
        let result = hash_open_file(&mut file, data.len() as u64, |n| {
            count.fetch_add(n, AtomicOrdering::Relaxed);
            Ok(())
        })
        .unwrap();
        assert_eq!(result, (hash_bytes(&data), data.len() as u64));
        assert_eq!(count.into_inner(), data.len());
        let err = hash_in_pieces(&file, data.len() as u64, PARALLEL_PIECE_LEN, 4, &|_| {
            Err(io::ErrorKind::Interrupted.into())
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn pieces_hash_to_the_one_pass_digest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        let chunk = 1024;
        let lengths = [
            chunk + 1,
            2 * chunk - 1,
            2 * chunk,
            2 * chunk + 1,
            3 * chunk,
            4 * chunk,
            5 * chunk + 17,
            7 * chunk + 1,
            64 * chunk,
            64 * chunk + 1,
            100_000,
            (1 << 20) + 3,
        ];
        for len in lengths {
            let data = varied_bytes(len);
            fs::write(&path, &data).unwrap();
            let file = File::open(&path).unwrap();
            let expected = hash_bytes(&data);
            for piece_len in [1024, 2048, 3000, 64 * 1024] {
                if len as u64 <= piece_len {
                    continue;
                }
                for threads in [1, 3, 8] {
                    assert_eq!(
                        hash_in_pieces(&file, len as u64, piece_len, threads, &|_| Ok(())).unwrap(),
                        Some(expected),
                        "len {len}, piece {piece_len}, threads {threads}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_file_that_is_not_the_length_it_was_split_by_is_not_hashed_in_pieces() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        fs::write(&path, varied_bytes(40_000)).unwrap();
        let file = File::open(&path).unwrap();
        // Shorter than expected: a piece runs past the end.
        assert_eq!(
            hash_in_pieces(&file, 50_000, 4096, 4, &|_| Ok(())).unwrap(),
            None
        );
        // Longer than expected: bytes follow the last piece.
        assert_eq!(
            hash_in_pieces(&file, 30_000, 4096, 4, &|_| Ok(())).unwrap(),
            None
        );
    }

    #[test]
    fn pieces_shorter_than_a_chunk_are_not_hashed_in_pieces() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        fs::write(&path, varied_bytes(40_000)).unwrap();
        let file = File::open(&path).unwrap();
        for piece_len in [0, 1, 512, blake3::CHUNK_LEN as u64 - 1] {
            assert_eq!(
                hash_in_pieces(&file, 40_000, piece_len, 4, &|_| Ok(())).unwrap(),
                None
            );
        }
        assert_eq!(
            hash_in_pieces(&file, 40_000, blake3::CHUNK_LEN as u64, 4, &|_| Ok(())).unwrap(),
            Some(hash_bytes(&varied_bytes(40_000)))
        );
    }

    #[test]
    fn hashes_leave_a_core_free_and_share_their_helpers() {
        assert_eq!(
            [1, 2, 3, 4, 8, 9, 16, 64].map(helper_budget),
            [0, 0, 1, 2, 6, 7, 7, 7]
        );

        let held = AtomicUsize::new(0);
        let first = Helpers::take(&held, 2);
        assert_eq!(first.0, 2);
        assert_eq!(Helpers::take(&held, 2).0, 0);
        drop(first);
        let second = Helpers::take(&held, 1);
        assert_eq!(second.0, 1);
        let third = Helpers::take(&held, 3);
        assert_eq!(third.0, 2);
        drop((second, third));
        assert_eq!(held.load(AtomicOrdering::Relaxed), 0);
    }

    #[test]
    fn hash_file_hashes_a_big_file_in_pieces_to_the_same_digest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.bin");
        let len = usize::try_from(PARALLEL_MIN_LEN).unwrap() + 3 * 1024 * 1024 + 123;
        let data = varied_bytes(len);
        fs::write(&path, &data).unwrap();
        assert_eq!(hash_file(&path).unwrap(), hash_bytes(&data));
    }
}
