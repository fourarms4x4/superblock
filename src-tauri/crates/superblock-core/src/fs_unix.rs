//! macOS and Linux: std::fs for listing, statvfs for free space.

#[cfg(target_os = "linux")]
use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::os::unix::fs::MetadataExt;

use crate::fsys::{Drive, EntryKind, RawEntry};

/// The mount table for one scan: read once in `new`, then shared read-only by
/// every rayon worker. It used to live in a global that `device_of` rebuilt on
/// every call — a lock taken once per directory per thread on the hot path, and
/// a table a later call could silently replace mid-walk.
pub struct Devices {
    stores: Stores,
}

impl Devices {
    pub fn new() -> Self {
        Self { stores: Stores::load() }
    }

    /// Key of the filesystem backing `path`; 0 when it cannot be stat'ed.
    pub fn device_of(&self, path: &str) -> u64 {
        self.stores.store_of(std_dev(path))
    }

    pub fn list_dir(&self, dir: &str, dev: u64) -> Result<Vec<RawEntry>, u32> {
        list_dir(dir, dev, &self.stores)
    }
}

impl Default for Devices {
    fn default() -> Self {
        Self::new()
    }
}

/// Lists one directory. `dev` is the backing-filesystem key of the scan root;
/// `stores` decides which mount points may be crossed to stay on that disk.
fn list_dir(dir: &str, dev: u64, stores: &Stores) -> Result<Vec<RawEntry>, u32> {
    let rd = std::fs::read_dir(dir).map_err(|e| e.raw_os_error().unwrap_or(1) as u32)?;
    // Only a different `st_dev` at an approved mount point is crossed, so the
    // comparison is against the parent's own `st_dev`, not the scan root's:
    // inside an entered subvolume its children share its `st_dev`.
    let parent = if dev == 0 { 0 } else { std_dev(dir) };
    let mut out = Vec::with_capacity(32);
    for entry in rd.flatten() {
        // symlink_metadata: never follow links.
        let Ok(md) = entry.path().symlink_metadata() else { continue };
        let ft = md.file_type();
        let kind = if ft.is_dir() {
            // Stay on one filesystem: /proc, /sys, network mounts and other disks
            // are skipped, as is a second path to a subvolume already walked.
            let crosses = dev != 0 && md.dev() != parent;
            if crosses && !stores.may_cross(dev, &child_path(dir, &entry.file_name())) {
                EntryKind::Skip
            } else {
                EntryKind::Dir
            }
        } else if ft.is_file() {
            EntryKind::File
        } else {
            EntryKind::Skip
        };
        out.push(RawEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            kind,
            size: md.len(),
            mtime: md.mtime(),
            hardlink: (ft.is_file() && md.nlink() > 1).then(|| (md.dev(), md.ino())),
        });
    }
    Ok(out)
}

fn child_path(dir: &str, name: &std::ffi::OsStr) -> String {
    let name = name.to_string_lossy();
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

fn std_dev(path: &str) -> u64 {
    std::fs::metadata(path).map(|m| m.dev()).unwrap_or(0)
}

pub fn disk_space(root: &str) -> Option<(u64, u64)> {
    let c = CString::new(root).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let frsize = st.f_frsize as u64;
    Some((st.f_blocks as u64 * frsize, st.f_bavail as u64 * frsize))
}

/// Filesystems worth scanning. Everything else (proc, tmpfs, overlay, snap squashfs…) is noise.
const REAL_FS: &[&str] = &[
    "ext2", "ext3", "ext4", "btrfs", "xfs", "zfs", "f2fs", "vfat", "exfat", "ntfs", "ntfs3", "fuseblk", "apfs", "hfs", "jfs",
    "reiserfs", "bcachefs",
];

/// btrfs gives every subvolume its own `st_dev` even though they share one
/// backing filesystem, so `st_dev` alone makes `/home` (a subvolume) look like a
/// foreign disk. The `major:minor` from mountinfo names the disk itself, and
/// `store_key` turns it into a value that can never collide with a raw `st_dev`.
#[cfg(target_os = "linux")]
fn store_key(major_minor: &str) -> u64 {
    let (major, minor) = major_minor.split_once(':').unwrap_or(("0", "0"));
    // The top bit keeps keys clear of raw st_dev values (unmapped filesystems).
    (1 << 63) | (major.parse::<u64>().unwrap_or(0) << 32) | minor.parse::<u64>().unwrap_or(0)
}

#[cfg(target_os = "linux")]
struct Stores {
    /// `st_dev` of a mount point -> key of the filesystem backing it.
    by_dev: HashMap<u64, u64>,
    /// backing filesystem -> the one mount point used to reach each subvolume.
    mount_dirs: HashMap<u64, HashSet<String>>,
}

/// One local mount, as read from `/proc/self/mountinfo`.
#[cfg(target_os = "linux")]
struct Mount {
    /// Mount point (`f[4]`), unescaped.
    path: String,
    /// Filesystem root this mount shows (`f[3]`): on btrfs the subvolume path,
    /// e.g. `/@home`. Two mount points with the same root are one subvolume.
    root: String,
    /// `major:minor` of the backing device (`f[2]`), as a `store_key`.
    store: u64,
    /// `st_dev` of the mount point itself.
    std_dev: u64,
}

#[cfg(target_os = "linux")]
impl Stores {
    /// Read the mount table once per scan. Only local filesystems are stat'ed,
    /// so a dead network mount cannot hang the scan.
    fn load() -> Self {
        let mut mounts = Vec::new();
        if let Ok(text) = std::fs::read_to_string("/proc/self/mountinfo") {
            for line in text.lines() {
                let f: Vec<&str> = line.split_whitespace().collect();
                if f.len() < 5 {
                    continue;
                }
                let Some(sep) = f.iter().position(|&s| s == "-") else { continue };
                let Some(fs) = f.get(sep + 1) else { continue };
                if !REAL_FS.contains(fs) {
                    continue;
                }
                let path = unescape_mountinfo(f[4]);
                let Ok(md) = std::fs::metadata(&path) else { continue };
                mounts.push(Mount {
                    root: unescape_mountinfo(f[3]),
                    path,
                    store: store_key(f[2]),
                    std_dev: md.dev(),
                });
            }
        }
        Self::from_mounts(mounts)
    }

    /// One representative mount point per `(backing filesystem, subvolume root)`:
    /// the first mount wins, and mountinfo is in mount order, so the real mount
    /// comes before any second path to the same subvolume. Pure, so the dedupe is
    /// testable without real mounts.
    fn from_mounts(mounts: Vec<Mount>) -> Self {
        let mut by_dev = HashMap::with_capacity(mounts.len());
        let mut reps: HashMap<u64, HashMap<String, String>> = HashMap::new();
        for m in mounts {
            by_dev.insert(m.std_dev, m.store);
            reps.entry(m.store).or_default().entry(m.root).or_insert(m.path);
        }
        let mount_dirs = reps
            .into_iter()
            .map(|(store, roots)| (store, roots.into_values().collect()))
            .collect();
        Self { by_dev, mount_dirs }
    }

    /// Backing-device key for a raw `st_dev`. An unmapped device stays itself, so
    /// a filesystem we could not stat is never merged into the scan by accident.
    fn store_of(&self, std_dev: u64) -> u64 {
        self.by_dev.get(&std_dev).copied().unwrap_or(std_dev)
    }

    /// A directory on another `st_dev` may only be entered at a mount point of
    /// the scanned filesystem, and only at the one path chosen for its
    /// subvolume — so `/home` is walked once and `/mnt/btrfs/@home` never is.
    fn may_cross(&self, store: u64, path: &str) -> bool {
        self.mount_dirs.get(&store).is_some_and(|dirs| dirs.contains(path))
    }
}

/// macOS: `st_dev` already identifies a volume, so there is no table to build and
/// no mount point is ever crossed from inside a scan.
#[cfg(not(target_os = "linux"))]
struct Stores;

#[cfg(not(target_os = "linux"))]
impl Stores {
    fn load() -> Self {
        Self
    }
    fn store_of(&self, std_dev: u64) -> u64 {
        std_dev
    }
    fn may_cross(&self, _store: u64, _path: &str) -> bool {
        false
    }
}

/// mountinfo escapes space, tab, newline and backslash as `\040`, `\011`, `\012`,
/// `\134`. The kernel only ever escapes those four ASCII bytes, so `b as char`
/// is exact here; a non-ASCII byte could only come from a malformed entry.
#[cfg(target_os = "linux")]
fn unescape_mountinfo(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let digits: String = it.by_ref().take(3).collect();
        match (digits.len(), u8::from_str_radix(&digits, 8)) {
            (3, Ok(b)) => out.push(b as char),
            _ => {
                out.push('\\');
                out.push_str(&digits);
            }
        }
    }
    out
}

/// `/boot` and the EFI system partition are FAT boilerplate, not user data.
/// A size threshold would also hide a small SD card or USB stick, so exclude
/// the well-known system paths instead.
#[cfg(target_os = "linux")]
fn is_boot_mount(path: &str) -> bool {
    let p = path.trim_end_matches('/');
    p == "/boot" || p == "/efi" || p.starts_with("/boot/") || p.starts_with("/efi/")
}

#[cfg(target_os = "linux")]
fn mounts() -> Vec<(String, String)> {
    let text = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    text.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let (dev, path, fs) = (it.next()?, it.next()?, it.next()?);
            let path = path.replace("\\040", " ");
            // One row per backing device: subvolumes and bind mounts repeat it
            // and share its free space. Their contents are still walked (see
            // `store_key`), so `/home` shows up as a folder inside `/`.
            (REAL_FS.contains(&fs) && !is_boot_mount(&path) && seen.insert(dev.to_string()))
                .then(|| (path, fs.to_string()))
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn mounts() -> Vec<(String, String)> {
    let mut out = vec![("/".to_string(), "apfs".to_string())];
    if let Ok(rd) = std::fs::read_dir("/Volumes") {
        for e in rd.flatten() {
            let p = e.path();
            // The boot volume also appears in /Volumes as a symlink to /.
            if p.symlink_metadata().map(|m| m.file_type().is_symlink()).unwrap_or(true) {
                continue;
            }
            out.push((p.to_string_lossy().into_owned(), "volume".to_string()));
        }
    }
    out
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn mounts() -> Vec<(String, String)> {
    vec![("/".to_string(), String::new())]
}

pub fn list_drives() -> Vec<Drive> {
    mounts()
        .into_iter()
        .filter_map(|(root, fs)| {
            let (total, free) = disk_space(&root)?;
            if total == 0 {
                return None;
            }
            let label = if root == "/" {
                String::new()
            } else {
                root.rsplit('/').next().unwrap_or_default().to_string()
            };
            let kind = if root == "/" || root.starts_with("/home") { "fixed" } else { "removable" };
            Some(Drive { root, label, fs, kind, total, free })
        })
        .collect()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn backing_devices_get_distinct_keys() {
        assert_eq!(store_key("0:35"), store_key("0:35"));
        assert_ne!(store_key("0:35"), store_key("8:1"));
        assert_ne!(store_key("0:35"), store_key("259:5"));
        // The top bit keeps a key from ever colliding with a raw st_dev value.
        assert!(store_key("0:0") > 1 << 62);
    }

    #[test]
    fn subvolumes_share_a_store_and_other_disks_do_not() {
        // / and /home on btrfs: same backing device 0:35, different st_dev values.
        let stores = Stores::from_mounts(vec![
            Mount { path: "/".into(), root: "/@".into(), store: store_key("0:35"), std_dev: 38 },
            Mount { path: "/home".into(), root: "/@home".into(), store: store_key("0:35"), std_dev: 52 },
            Mount { path: "/data".into(), root: "/".into(), store: store_key("8:1"), std_dev: 2049 },
        ]);
        assert_eq!(stores.store_of(38), stores.store_of(52));
        assert_ne!(stores.store_of(38), stores.store_of(2049));
        // An unmapped st_dev stays itself: a filesystem we could not stat is
        // never merged into the scanned disk by accident.
        assert_eq!(stores.store_of(77), 77);
    }

    /// The double count: with the btrfs top level (`subvolid=5`) mounted at
    /// `/mnt/btrfs`, `/mnt/btrfs/@home` is a second path to `/home`. A subvolume
    /// is entered at one mount point only, and a bare subvolume directory is
    /// never entered at all.
    #[test]
    fn each_subvolume_is_walked_once() {
        let stores = Stores::from_mounts(vec![
            Mount { path: "/".into(), root: "/@".into(), store: store_key("0:35"), std_dev: 38 },
            Mount { path: "/mnt/btrfs".into(), root: "/".into(), store: store_key("0:35"), std_dev: 40 },
            Mount { path: "/home".into(), root: "/@home".into(), store: store_key("0:35"), std_dev: 52 },
            Mount { path: "/mnt/home".into(), root: "/@home".into(), store: store_key("0:35"), std_dev: 53 },
            Mount { path: "/var/cache".into(), root: "/@cache".into(), store: store_key("0:35"), std_dev: 54 },
            Mount { path: "/data".into(), root: "/".into(), store: store_key("8:1"), std_dev: 2049 },
        ]);
        let root = stores.store_of(38);
        // Real subvolume mounts of the scanned disk are crossed.
        assert!(stores.may_cross(root, "/home"));
        assert!(stores.may_cross(root, "/var/cache"));
        // The top-level mount holds files that exist nowhere else; its subvolume
        // directories are skipped below, so entering it counts nothing twice.
        assert!(stores.may_cross(root, "/mnt/btrfs"));
        // A second path to a subvolume already walked once is not: the first
        // mount of `/@home` wins, so `/mnt/home` is skipped.
        assert!(!stores.may_cross(root, "/mnt/home"));
        // Reached through the top-level mount, so not a mount point at all.
        assert!(!stores.may_cross(root, "/mnt/btrfs/@home"));
        // An unmounted nested subvolume (snapper, docker) is not crossed either.
        assert!(!stores.may_cross(root, "/.snapshots/1/snapshot"));
        // A different disk is never crossed, even at its own mount point.
        assert!(!stores.may_cross(root, "/data"));
    }

    #[test]
    fn efi_and_boot_partitions_are_not_drives() {
        assert!(is_boot_mount("/boot"));
        assert!(is_boot_mount("/boot/efi"));
        assert!(is_boot_mount("/boot/efi/"));
        assert!(is_boot_mount("/efi"));
        assert!(!is_boot_mount("/"));
        assert!(!is_boot_mount("/bootleg"));
        // No size threshold: a 16 GB card is a real drive even next to a 1 TB disk.
        assert!(!is_boot_mount("/run/media/ahmed/16GB-CARD"));
    }

    #[test]
    fn mountinfo_escapes_decode() {
        assert_eq!(unescape_mountinfo("/mnt/my\\040disk"), "/mnt/my disk");
        assert_eq!(unescape_mountinfo("/plain"), "/plain");
        assert_eq!(unescape_mountinfo("/back\\134slash"), "/back\\slash");
    }

    /// The regression: on btrfs, `/home` is a subvolume with its own `st_dev`,
    /// so scanning `/` used to skip it. Self-skipping on hosts where `/home` is
    /// not a subvolume of `/`.
    #[test]
    fn live_subvolume_is_walked_from_root() {
        fn backing(path: &str) -> Option<u64> {
            let text = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
            text.lines().find_map(|l| {
                let f: Vec<&str> = l.split_whitespace().collect();
                (f.len() > 5 && unescape_mountinfo(f[4]) == path).then(|| store_key(f[2]))
            })
        }
        if backing("/") != backing("/home") || std_dev("/") == std_dev("/home") {
            return; // /home is not a btrfs subvolume of / here
        }
        let devs = Devices::new();
        let entries = devs.list_dir("/", devs.device_of("/")).expect("list /");
        let home = entries.iter().find(|e| e.name == "home").expect("/home listed");
        assert!(matches!(home.kind, EntryKind::Dir));
    }
}
