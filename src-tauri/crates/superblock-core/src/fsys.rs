//! Platform layer: list a directory, list drives, read free space.
//! Windows uses Win32 directly (fs_win.rs); macOS and Linux use std + statvfs (fs_unix.rs).

use serde::Serialize;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    /// A placeholder for a file that lives in the cloud and uses no local disk.
    Cloud,
    /// Symlinks, junctions, sockets: never followed or counted.
    Skip,
}

pub struct RawEntry {
    pub name: String,
    pub kind: EntryKind,
    pub size: u64,
    /// Last write time, seconds since the Unix epoch.
    pub mtime: i64,
    /// (device, inode) for files with more than one hard link, so they are counted once.
    pub hardlink: Option<(u64, u64)>,
}

#[derive(Serialize, Clone)]
pub struct Drive {
    pub root: String,
    pub label: String,
    pub fs: String,
    pub kind: &'static str,
    pub total: u64,
    pub free: u64,
}

#[cfg(windows)]
pub use crate::fs_win::{Devices, disk_space, list_drives};
#[cfg(unix)]
pub use crate::fs_unix::{Devices, disk_space, list_drives};

/// Path separator for joining child paths.
#[cfg(windows)]
pub const SEP: char = '\\';
#[cfg(unix)]
pub const SEP: char = '/';

/// Exclusion matching: case-insensitive on Windows, exact elsewhere.
pub fn norm_key(path: &str) -> String {
    let p = path.trim_end_matches(['\\', '/']);
    if cfg!(windows) { p.to_lowercase() } else { p.to_string() }
}
