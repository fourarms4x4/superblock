//! Thin wrappers over the Win32 file APIs the scanner needs.
//!
//! `FindFirstFileExW` with `FindExInfoBasic` + `FIND_FIRST_EX_LARGE_FETCH`
//! returns name, size, attributes and timestamps for a whole directory in a
//! few syscalls, so no per-file `stat` is ever needed.

use std::ffi::c_void;
use windows_sys::Win32::Foundation::{GetLastError, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
    GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
    FIND_FIRST_EX_LARGE_FETCH, WIN32_FIND_DATAW,
};

use crate::fsys::{Drive, EntryKind, RawEntry};

const ATTR_DIRECTORY: u32 = 0x10;
const ATTR_REPARSE_POINT: u32 = 0x400;
const ATTR_OFFLINE: u32 = 0x1000;
const ATTR_RECALL_ON_OPEN: u32 = 0x40000;
const ATTR_RECALL_ON_DATA_ACCESS: u32 = 0x400000;

fn kind(attrs: u32) -> EntryKind {
    if attrs & ATTR_DIRECTORY != 0 {
        // Junctions and symlinks point elsewhere; following them double counts.
        if attrs & ATTR_REPARSE_POINT != 0 { EntryKind::Skip } else { EntryKind::Dir }
    } else if attrs & (ATTR_OFFLINE | ATTR_RECALL_ON_DATA_ACCESS | ATTR_RECALL_ON_OPEN) != 0 {
        // OneDrive/Dropbox placeholders report a size but use no disk.
        EntryKind::Cloud
    } else {
        EntryKind::File
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// `\\?\` lets us walk paths longer than MAX_PATH.
fn long_pattern(dir: &str) -> Vec<u16> {
    let mut p = String::with_capacity(dir.len() + 6);
    if !dir.starts_with(r"\\") {
        p.push_str(r"\\?\");
    }
    p.push_str(dir);
    if !p.ends_with('\\') {
        p.push('\\');
    }
    p.push('*');
    wide(&p)
}

fn filetime_to_unix(lo: u32, hi: u32) -> i64 {
    let t = ((hi as u64) << 32) | lo as u64;
    if t == 0 {
        return 0;
    }
    (t as i64 - 116_444_736_000_000_000) / 10_000_000
}

/// Lists one directory. `Err` means we could not open it (usually access denied).
pub fn list_dir(dir: &str, _dev: u64) -> Result<Vec<RawEntry>, u32> {
    let pattern = long_pattern(dir);
    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    let handle = unsafe {
        FindFirstFileExW(
            pattern.as_ptr(),
            FindExInfoBasic,
            &mut data as *mut _ as *mut c_void,
            FindExSearchNameMatch,
            std::ptr::null(),
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(unsafe { GetLastError() });
    }
    let mut out = Vec::with_capacity(32);
    loop {
        let len = data.cFileName.iter().position(|&c| c == 0).unwrap_or(data.cFileName.len());
        let raw = &data.cFileName[..len];
        let is_dot = raw == [b'.' as u16] || raw == [b'.' as u16, b'.' as u16];
        if !is_dot {
            out.push(RawEntry {
                name: String::from_utf16_lossy(raw),
                kind: kind(data.dwFileAttributes),
                size: ((data.nFileSizeHigh as u64) << 32) | data.nFileSizeLow as u64,
                mtime: filetime_to_unix(
                    data.ftLastWriteTime.dwLowDateTime,
                    data.ftLastWriteTime.dwHighDateTime,
                ),
                hardlink: None,
            });
        }
        if unsafe { FindNextFileW(handle, &mut data) } == 0 {
            break;
        }
    }
    unsafe { FindClose(handle) };
    Ok(out)
}

/// Windows never needs to stop at a filesystem boundary inside a drive letter.
/// `Devices` exists so the scanner has one shape on every platform.
pub struct Devices;

impl Devices {
    pub fn new() -> Self {
        Self
    }
    pub fn device_of(&self, _path: &str) -> u64 {
        0
    }
    pub fn list_dir(&self, dir: &str, dev: u64) -> Result<Vec<RawEntry>, u32> {
        list_dir(dir, dev)
    }
}

impl Default for Devices {
    fn default() -> Self {
        Self::new()
    }
}

pub fn disk_space(root: &str) -> Option<(u64, u64)> {
    let w = wide(root);
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    let ok = unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut avail, &mut total, &mut free) };
    (ok != 0).then_some((total, free))
}

pub fn list_drives() -> Vec<Drive> {
    let mask = unsafe { GetLogicalDrives() };
    let mut drives = Vec::new();
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let root = format!("{}:\\", (b'A' + i as u8) as char);
        let w = wide(&root);
        let kind = match unsafe { GetDriveTypeW(w.as_ptr()) } {
            2 => "removable",
            3 => "fixed",
            4 => "network",
            5 => "optical",
            6 => "ram",
            _ => continue,
        };
        let mut label = [0u16; 261];
        let mut fs = [0u16; 261];
        let ok = unsafe {
            GetVolumeInformationW(
                w.as_ptr(),
                label.as_mut_ptr(),
                label.len() as u32,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                fs.as_mut_ptr(),
                fs.len() as u32,
            )
        };
        if ok == 0 {
            continue; // empty card reader, unmounted optical drive, …
        }
        let s = |b: &[u16]| String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0).unwrap_or(0)]);
        let (total, free) = disk_space(&root).unwrap_or((0, 0));
        drives.push(Drive { root, label: s(&label), fs: s(&fs), kind, total, free });
    }
    drives
}
