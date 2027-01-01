//! Which mounted file systems `sys.info` reports.
//!
//! A machine mounts far more than its disks: kernel interfaces, memory-backed scratch space,
//! container layers, and the same storage under several names (a btrfs subvolume per mount, an
//! APFS container's half-dozen system volumes). Listing them all would bury the two lines a person
//! or an agent wants, so the pseudo ones are dropped and each piece of storage is listed once,
//! under its shortest mount point.
//!
//! What counts as the same storage is deliberately narrow, because dropping a real disk is worse
//! than listing one twice: a volume label (`Data`, `Untitled`) is not an identity, and two empty
//! drives of one model report the same size to the byte.

use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::Duration;

use legion_os::hardware::{ProbeOutcome, ProbeSlot, run_guarded_probe_outcome};
use serde::Serialize;
use sysinfo::Disks;

/// Default wall-clock limit for disk enumeration so a hung FUSE or network mount never stalls
/// `sys.info` or `meta.doctor`.
pub(crate) const DISK_PROBE_TIMEOUT: Duration = Duration::from_secs(1);

static DISKS_SLOT: LazyLock<ProbeSlot> = LazyLock::new(ProbeSlot::new);
static LOCAL_DISKS_SLOT: LazyLock<ProbeSlot> = LazyLock::new(ProbeSlot::new);

/// Outcome of a bounded disk listing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DiskProbe {
    /// Summarised mounted disks (or local-only fallback when full enumeration timed out).
    pub(crate) disks: Vec<Disk>,
    /// `true` when the full disk listing exceeded its time limit (e.g. a hung FUSE/network mount).
    pub(crate) timed_out: bool,
    /// `true` when another full disk listing was already in flight.
    pub(crate) busy: bool,
}

/// Lists mounted disks through a single-flight `ProbeSlot` bounded by `timeout`.
///
/// If full enumeration times out (for example because an `sshfs` or `rclone` mount stopped
/// answering), falls back to reading local-only mounts (skipping FUSE and network file systems)
/// and sets `timed_out: true`.
pub(crate) async fn probe_disks_bounded(timeout: Duration) -> DiskProbe {
    probe_disks_with_slots(
        &DISKS_SLOT,
        &LOCAL_DISKS_SLOT,
        timeout,
        timeout,
        || {
            Disks::new_with_refreshed_list()
                .ok()
                .map(|list| summarise(list.iter().map(Mounted::from)))
        },
        || {
            Some(summarise(
                legion_os::mounts::read_local_mounts()
                    .into_iter()
                    .map(Mounted::from),
            ))
        },
    )
    .await
}

async fn probe_disks_with_slots<F, L>(
    full_slot: &ProbeSlot,
    local_slot: &ProbeSlot,
    full_timeout: Duration,
    local_timeout: Duration,
    full_probe: F,
    local_probe: L,
) -> DiskProbe
where
    F: FnOnce() -> Option<Vec<Disk>> + Send + 'static,
    L: FnOnce() -> Option<Vec<Disk>> + Send + 'static,
{
    match run_guarded_probe_outcome(full_slot, "disks", full_timeout, full_probe).await {
        ProbeOutcome::Done(disks) => DiskProbe {
            disks: disks.unwrap_or_default(),
            timed_out: false,
            busy: false,
        },
        ProbeOutcome::TimedOut => {
            let local = match run_guarded_probe_outcome(
                local_slot,
                "local-disks",
                local_timeout,
                local_probe,
            )
            .await
            {
                ProbeOutcome::Done(disks) => disks.unwrap_or_default(),
                ProbeOutcome::Busy | ProbeOutcome::TimedOut => Vec::new(),
            };
            DiskProbe {
                disks: local,
                timed_out: true,
                busy: false,
            }
        }
        ProbeOutcome::Busy => {
            let local = match run_guarded_probe_outcome(
                local_slot,
                "local-disks",
                local_timeout,
                local_probe,
            )
            .await
            {
                ProbeOutcome::Done(disks) => disks.unwrap_or_default(),
                ProbeOutcome::Busy | ProbeOutcome::TimedOut => Vec::new(),
            };
            DiskProbe {
                disks: local,
                timed_out: false,
                busy: true,
            }
        }
    }
}

/// One file system in `sys.info`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Disk {
    /// Where it is mounted.
    pub mount: String,
    /// Its file system type, such as `ext4`, `apfs` or `NTFS`.
    pub fs: String,
    /// Its size in bytes.
    pub total: u64,
    /// The bytes a program could still write.
    pub available: u64,
    /// Whether the mount is read-only (not serialized in `sys.info`; used by `meta.doctor` to skip
    /// read-only media such as mounted ISOs or optical discs).
    #[serde(skip)]
    pub read_only: bool,
}

/// A mount as the system lists it, before anything is dropped.
#[derive(Clone, Debug)]
pub(crate) struct Mounted {
    /// The device or volume name.
    pub(crate) device: String,
    /// Its file system type.
    pub(crate) fs: String,
    /// Where it is mounted.
    pub(crate) mount: String,
    /// Its size in bytes.
    pub(crate) total: u64,
    /// The bytes a program could still write.
    pub(crate) available: u64,
    /// Whether the mount is read-only.
    pub(crate) read_only: bool,
}

impl From<&sysinfo::Disk> for Mounted {
    fn from(disk: &sysinfo::Disk) -> Mounted {
        Mounted {
            device: disk.name().to_string_lossy().into_owned(),
            fs: disk.file_system().to_string_lossy().into_owned(),
            mount: disk.mount_point().to_string_lossy().into_owned(),
            total: disk.total_space(),
            available: disk.available_space(),
            read_only: disk.is_read_only(),
        }
    }
}

impl From<legion_os::mounts::LocalMountStat> for Mounted {
    fn from(m: legion_os::mounts::LocalMountStat) -> Mounted {
        Mounted {
            device: m.device,
            fs: m.fs,
            mount: m.mount,
            total: m.total,
            available: m.available,
            read_only: m.read_only,
        }
    }
}

/// File systems that hold no data of their own: kernel interfaces, memory, container layers and
/// read-only images. Compared ignoring case.
const PSEUDO: &[&str] = &[
    "autofs",
    "binfmt_misc",
    "bpf",
    "cgroup",
    "cgroup2",
    "configfs",
    "debugfs",
    "devfs",
    "devpts",
    "devtmpfs",
    "efivarfs",
    "fusectl",
    "hugetlbfs",
    "mqueue",
    "nsfs",
    "nullfs",
    "overlay",
    "proc",
    "pstore",
    "ramfs",
    "rpc_pipefs",
    "securityfs",
    "squashfs",
    "sysfs",
    "tmpfs",
    "tracefs",
];

/// FUSE file systems that are views of something else rather than storage: desktop portals, GNOME's
/// virtual file system, container and snap helpers. Real ones (`fuse.sshfs`, `fuse.mergerfs`,
/// `fuse.rclone`) are kept.
const PSEUDO_FUSE: &[&str] = &[
    "fuse.doc",
    "fuse.gvfs-fuse-daemon",
    "fuse.gvfsd-fuse",
    "fuse.kio-fuse",
    "fuse.lxcfs",
    "fuse.portal",
    "fuse.snapfuse",
    "fuse.xdg-document-portal",
];

/// FUSE file systems that mount a read-only image rather than storage. They always report full, so
/// listing them would make a machine look out of space.
const IMAGE_FUSE: &[&str] = &["fuse.squashfuse", "fuse.squashfuse_ll"];

/// Whether a mount holds no data of its own. `fs` is already lowercased. A running AppImage mounts
/// itself at `$TMPDIR/.mount_<name><random>` with a FUSE type named after its file
/// (`fuse.WisprFlow.AppImage`), so it is recognised by either, even when the file was renamed.
fn is_pseudo(fs: &str, mount: &str) -> bool {
    let app_image = fs.starts_with("fuse")
        && (fs.ends_with(".appimage")
            || mount
                .rsplit('/')
                .next()
                .is_some_and(|name| name.starts_with(".mount_")));
    PSEUDO.contains(&fs) || PSEUDO_FUSE.contains(&fs) || IMAGE_FUSE.contains(&fs) || app_image
}

/// File systems that pool one store across several volumes, each mount reporting the whole pool.
const POOLED: &[&str] = &["apfs", "btrfs", "zfs"];

/// The mounts worth reporting, each piece of storage once, under its shortest mount point.
///
/// Two mounts are the same storage when they are at the same mount point, when they name the same
/// device by its path (`/dev/sda1`, `server:/export`), or when they are volumes of a pooled file
/// system reporting exactly the same size and free space, which is how one APFS container or btrfs
/// pool looks from outside. A device name that is only a label says nothing.
pub(crate) fn summarise(mounts: impl IntoIterator<Item = Mounted>) -> Vec<Disk> {
    let mut mounts: Vec<Mounted> = mounts
        .into_iter()
        .filter(|mount| mount.total > 0)
        .filter(|mount| !is_pseudo(&mount.fs.to_ascii_lowercase(), &mount.mount))
        .collect();
    mounts.sort_by(|a, b| {
        a.mount
            .len()
            .cmp(&b.mount.len())
            .then(a.mount.cmp(&b.mount))
    });
    let mut places = HashSet::new();
    let mut devices = HashSet::new();
    let mut pools = HashSet::new();
    let mut disks = Vec::new();
    for mount in mounts {
        let fresh_place = places.insert(mount.mount.clone());
        let fresh_device = !names_a_device(&mount.device) || devices.insert(mount.device.clone());
        let fs = mount.fs.to_ascii_lowercase();
        let fresh_pool =
            !POOLED.contains(&fs.as_str()) || pools.insert((fs, mount.total, mount.available));
        if fresh_place && fresh_device && fresh_pool {
            disks.push(Disk {
                mount: mount.mount,
                fs: mount.fs,
                total: mount.total,
                available: mount.available,
                read_only: mount.read_only,
            });
        }
    }
    disks
}

/// Whether a mount's source names a device or an export by its path, which identifies it, rather
/// than by a label anyone can give two volumes.
fn names_a_device(device: &str) -> bool {
    device.starts_with('/') || device.starts_with(r"\\") || device.contains(":/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mounted(device: &str, fs: &str, mount: &str, total: u64, available: u64) -> Mounted {
        Mounted {
            device: device.to_owned(),
            fs: fs.to_owned(),
            mount: mount.to_owned(),
            total,
            available,
            read_only: false,
        }
    }

    #[tokio::test]
    async fn hung_disk_probe_times_out_and_falls_back_to_local_disks() {
        let full_slot = ProbeSlot::new();
        let local_slot = ProbeSlot::new();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let fallback_disk = Disk {
            mount: "/".to_owned(),
            fs: "ext4".to_owned(),
            total: 100_000,
            available: 50_000,
            read_only: false,
        };
        let fallback_clone = fallback_disk.clone();
        let res = probe_disks_with_slots(
            &full_slot,
            &local_slot,
            Duration::from_millis(60),
            // The fallback does answer, but a busy machine takes its time to start a thread.
            Duration::from_secs(60),
            move || {
                let _ = release_rx.recv_timeout(Duration::from_secs(60));
                Some(Vec::new())
            },
            move || Some(vec![fallback_clone]),
        )
        .await;
        assert!(res.timed_out);
        assert!(!res.busy);
        assert_eq!(res.disks, vec![fallback_disk]);
        let _ = release_tx.send(());
    }

    #[test]
    fn pseudo_file_systems_and_empty_mounts_are_left_out() {
        let disks = summarise([
            mounted("tmpfs", "tmpfs", "/run", 100, 50),
            mounted("overlay", "overlay", "/var/lib/docker/x", 100, 50),
            mounted("portal", "fuse.portal", "/run/user/1000/doc", 100, 50),
            mounted(
                "gvfsd-fuse",
                "fuse.gvfsd-fuse",
                "/run/user/1000/gvfs",
                100,
                50,
            ),
            mounted("/dev/loop0", "squashfs", "/snap/core/1", 100, 0),
            mounted("/dev/sda1", "ext4", "/", 1000, 400),
            mounted("/dev/sdb1", "vfat", "/media/usb", 0, 0),
        ]);
        let mounts: Vec<&str> = disks.iter().map(|disk| disk.mount.as_str()).collect();
        assert_eq!(mounts, ["/"]);
    }

    #[test]
    fn mounted_app_images_are_left_out() {
        let disks = summarise([
            mounted(
                "WisprFlow.AppImage",
                "fuse.WisprFlow.AppImage",
                "/tmp/.mount_WisprFCDoagm",
                315_490_304,
                0,
            ),
            mounted("squashfuse", "fuse.squashfuse", "/run/images/tool", 100, 0),
            // Renamed without its extension: still the runtime's mount point.
            mounted(
                "wisprflow",
                "fuse.wisprflow",
                "/tmp/.mount_wisprfXyZ12",
                100,
                0,
            ),
            mounted("/dev/nvme1n1p5", "btrfs", "/", 2000, 1100),
        ]);
        let mounts: Vec<&str> = disks.iter().map(|disk| disk.mount.as_str()).collect();
        assert_eq!(mounts, ["/"]);
    }

    #[test]
    fn real_fuse_file_systems_are_kept() {
        let disks = summarise([
            mounted("me@pi:/srv", "fuse.sshfs", "/home/me/pi", 500, 100),
            mounted("pool", "fuse.mergerfs", "/mnt/pool", 9000, 4000),
        ]);
        assert_eq!(disks.len(), 2);
    }

    #[test]
    fn the_same_storage_is_listed_once_under_its_shortest_mount() {
        let disks = summarise([
            mounted("/dev/nvme0n1p2", "btrfs", "/home", 2000, 900),
            mounted("/dev/nvme0n1p2", "btrfs", "/", 2000, 900),
            mounted("disk3s5", "apfs", "/System/Volumes/Data", 5000, 3000),
            mounted("disk3s1s1", "apfs", "/System/Volumes/Preboot", 5000, 3000),
            mounted("/dev/nvme0n1p1", "vfat", "/boot", 1, 1),
            mounted("/dev/sdb1", "btrfs", "/srv", 2000, 900),
        ]);
        let mounts: Vec<&str> = disks.iter().map(|disk| disk.mount.as_str()).collect();
        assert_eq!(mounts, ["/", "/boot", "/System/Volumes/Data"]);
    }

    #[test]
    fn labels_and_equal_sizes_alone_do_not_make_disks_the_same() {
        let disks = summarise([
            // Two external drives that are both called Data, on Windows and on macOS.
            mounted("Data", "NTFS", "D:\\", 4000, 4000),
            mounted("Data", "NTFS", "E:\\", 4000, 4000),
            mounted("Untitled", "exfat", "/Volumes/Untitled", 64, 64),
            mounted("Untitled", "exfat", "/Volumes/Untitled 1", 64, 64),
            // Two new, empty drives of one model.
            mounted("/dev/sdc1", "ext4", "/mnt/a", 1000, 990),
            mounted("/dev/sdd1", "ext4", "/mnt/b", 1000, 990),
        ]);
        assert_eq!(disks.len(), 6, "{disks:?}");
    }
}
