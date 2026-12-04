//! Local-only mount fallback for Linux when a hung FUSE or network mount stalls full disk
//! enumeration.
//!
//! Normally callers list mounts via `sysinfo::Disks` inside a bounded `ProbeSlot` so healthy
//! `fuse.sshfs` and `fuse.rclone` mounts are included. When that probe exceeds its time limit, this
//! module reads `/proc/self/mounts`, skips FUSE and network file systems, and calls `statvfs(2)`
//! only on local mounts so local disks stay visible without blocking on the hung mount.

/// One local mount entry parsed from `/proc/self/mounts`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcMountEntry {
    /// Device or mount source.
    pub device: String,
    /// Mount point path (unescaped).
    pub mount: String,
    /// File system type.
    pub fs: String,
    /// Whether the mount options list `ro`.
    pub read_only: bool,
}

/// Space figures for one local mount collected by [`read_local_mounts`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalMountStat {
    /// Device or mount source.
    pub device: String,
    /// File system type.
    pub fs: String,
    /// Mount point path.
    pub mount: String,
    /// Total capacity in bytes.
    pub total: u64,
    /// Available bytes for unprivileged callers.
    pub available: u64,
    /// Whether the mount is read-only.
    pub read_only: bool,
}

/// Returns `true` when `fs` is a FUSE or network file system that can block `statvfs` when its
/// server or daemon stops answering.
pub fn is_fuse_or_network_fs(fs: &str) -> bool {
    let lower = fs.trim().to_ascii_lowercase();
    lower == "fuse"
        || lower == "fuseblk"
        || lower.starts_with("fuse.")
        || matches!(
            lower.as_str(),
            "nfs"
                | "nfs4"
                | "cifs"
                | "smb3"
                | "smbfs"
                | "sshfs"
                | "9p"
                | "afs"
                | "ceph"
                | "glusterfs"
                | "lustre"
                | "ncpfs"
                | "ocfs2"
                | "gfs"
                | "gfs2"
                | "davfs"
                | "autofs"
        )
}

/// Parses Linux `/proc/self/mounts` lines into [`ProcMountEntry`] values, skipping FUSE and
/// network file systems.
pub fn parse_proc_mounts_local(content: &str) -> Vec<ProcMountEntry> {
    let mut out = Vec::new();
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        let (Some(dev), Some(mnt), Some(fs), Some(opts)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if is_fuse_or_network_fs(fs) {
            continue;
        }
        let read_only = opts.split(',').any(|opt| opt == "ro");
        out.push(ProcMountEntry {
            device: unescape_proc_mount_field(dev),
            mount: unescape_proc_mount_field(mnt),
            fs: fs.to_owned(),
            read_only,
        });
    }
    out
}

/// Decodes the octal escapes (`\040`, `\011`, `\012`, `\134`) Linux writes into `/proc/mounts`.
fn unescape_proc_mount_field(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && let (Some(a), Some(b), Some(c)) = (
                octal_digit(bytes[i + 1]),
                octal_digit(bytes[i + 2]),
                octal_digit(bytes[i + 3]),
            )
            && let Ok(val) = u8::try_from((u16::from(a) << 6) | (u16::from(b) << 3) | u16::from(c))
        {
            out.push(val);
            i += 4;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| raw.to_owned())
}

fn octal_digit(b: u8) -> Option<u8> {
    (b'0'..=b'7').contains(&b).then_some(b - b'0')
}

/// Reads space figures for non-FUSE, non-network mounts on Linux via `/proc/self/mounts` and
/// `statvfs(2)`. Returns an empty list on non-Linux platforms.
pub fn read_local_mounts() -> Vec<LocalMountStat> {
    #[cfg(target_os = "linux")]
    {
        let Ok(content) = std::fs::read_to_string("/proc/self/mounts") else {
            return Vec::new();
        };
        let entries = parse_proc_mounts_local(&content);
        let mut out = Vec::with_capacity(entries.len());
        for entry in entries {
            let Ok(cpath) = std::ffi::CString::new(entry.mount.as_bytes()) else {
                continue;
            };
            // SAFETY: `cpath` is NUL-terminated and `stat` is a plain C struct written by
            // `libc::statvfs`.
            #[allow(unsafe_code)]
            let stat = unsafe {
                let mut stat: libc::statvfs = std::mem::zeroed();
                if libc::statvfs(cpath.as_ptr(), &mut stat) == 0 {
                    Some(stat)
                } else {
                    None
                }
            };
            let Some(stat) = stat else {
                continue;
            };
            #[allow(clippy::unnecessary_cast)]
            let block_size = if stat.f_frsize > 0 {
                stat.f_frsize as u64
            } else {
                stat.f_bsize as u64
            };
            #[allow(clippy::unnecessary_cast)]
            let total = (stat.f_blocks as u64).saturating_mul(block_size);
            #[allow(clippy::unnecessary_cast)]
            let available = (stat.f_bavail as u64).saturating_mul(block_size);
            let read_only = entry.read_only || (stat.f_flag & libc::ST_RDONLY) != 0;
            out.push(LocalMountStat {
                device: entry.device,
                fs: entry.fs,
                mount: entry.mount,
                total,
                available,
                read_only,
            });
        }
        out
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_proc_mounts_local_skips_fuse_and_network_and_unescapes_paths() {
        let sample = "\
/dev/nvme0n1p2 / ext4 rw,relatime 0 0
/dev/sr0 /run/media/me/My\\040Disc iso9660 ro,nosuid,nodev 0 0
me@pi:/srv /home/me/pi fuse.sshfs rw,nosuid,nodev 0 0
rclone:bucket /mnt/cloud fuse.rclone rw 0 0
nas.example:/export /mnt/nas nfs4 rw,relatime 0 0
//nas.example/share /mnt/smb cifs rw 0 0
";
        let parsed = parse_proc_mounts_local(sample);
        assert_eq!(
            parsed,
            vec![
                ProcMountEntry {
                    device: "/dev/nvme0n1p2".to_owned(),
                    mount: "/".to_owned(),
                    fs: "ext4".to_owned(),
                    read_only: false,
                },
                ProcMountEntry {
                    device: "/dev/sr0".to_owned(),
                    mount: "/run/media/me/My Disc".to_owned(),
                    fs: "iso9660".to_owned(),
                    read_only: true,
                },
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_read_local_mounts_finds_root() {
        let mounts = read_local_mounts();
        assert!(mounts.iter().any(|m| m.mount == "/" && m.total > 0));
    }
}
