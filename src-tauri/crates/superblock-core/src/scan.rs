//! Parallel folder scanner. Walks a tree with rayon, then flattens it into a
//! `Vec<Node>` where every folder knows its recursive size, how that size is
//! split across file categories and file ages, and its children.

use crate::fsys::{self, EntryKind, SEP};
use parking_lot::Mutex;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{SystemTime, UNIX_EPOCH};

pub const CATS: usize = 9;
pub const AGES: usize = 6;
/// Months of history kept for the "when was this data written" timeline.
pub const MONTHS: usize = 240;

/// Category index for a lowercase extension. Order matches the UI legend.
pub fn category(ext: &str) -> usize {
    match ext {
        "mp4" | "mkv" | "avi" | "mov" | "wmv" | "webm" | "m4v" | "flv" | "ts" | "m2ts" | "mts" | "mpg" | "mpeg" | "vob" | "3gp" | "prproj" | "braw" | "r3d" => 0,
        "exe" | "dll" | "sys" | "msi" | "pak" | "ucas" | "utoc" | "vpk" | "bundle" | "assets" | "resource" | "resources" | "bin" | "dat" | "so" | "node" | "appx" | "msix" | "cab" | "mui" | "ocx" | "pck" | "forge" | "wad" | "big" | "rpf" | "upk" | "uasset" | "umap" | "gguf" | "safetensors" | "ckpt" | "pt" | "pth" | "onnx" => 1,
        "jpg" | "jpeg" | "png" | "gif" | "bmp" | "tif" | "tiff" | "webp" | "heic" | "heif" | "raw" | "cr2" | "cr3" | "nef" | "arw" | "dng" | "psd" | "psb" | "svg" | "ico" | "avif" | "exr" | "hdr" | "kra" | "xcf" | "blend" | "fbx" | "obj" | "dds" | "tga" => 2,
        "zip" | "rar" | "7z" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "iso" | "img" | "vhd" | "vhdx" | "vmdk" | "vdi" | "qcow2" | "wim" | "esd" | "dmg" | "lz4" | "nupkg" | "crate" | "whl" => 3,
        "mp3" | "wav" | "flac" | "aac" | "ogg" | "opus" | "m4a" | "wma" | "aiff" | "aif" | "mid" | "midi" | "als" | "flp" | "wem" | "bnk" | "fsb" => 4,
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "odp" | "txt" | "rtf" | "md" | "epub" | "mobi" | "csv" | "pages" | "numbers" | "key" | "one" | "pst" | "ost" | "eml" | "msg" | "tex" => 5,
        "rs" | "js" | "mjs" | "cjs" | "jsx" | "tsx" | "py" | "pyc" | "pyd" | "java" | "class" | "jar" | "c" | "h" | "cpp" | "hpp" | "cc" | "cs" | "go" | "rb" | "php" | "html" | "css" | "scss" | "json" | "yaml" | "yml" | "toml" | "xml" | "sql" | "sqlite" | "db" | "lib" | "a" | "o" | "pdb" | "rlib" | "rmeta" | "wasm" | "map" | "lock" | "kt" | "swift" | "dart" | "lua" | "sh" | "ps1" | "bat" | "ipynb" | "idx" | "pack" => 6,
        "tmp" | "temp" | "log" | "etl" | "dmp" | "mdmp" | "bak" | "old" | "cache" | "crdownload" | "part" | "partial" | "download" | "evtx" | "blf" | "regtrans-ms" | "thumbcache" | "chk" | "swp" | "edb" | "jfm" => 7,
        _ => 8,
    }
}

/// Age bucket from the number of days since the last write.
fn age_bucket(days: i64) -> usize {
    match days {
        d if d < 7 => 0,
        d if d < 30 => 1,
        d if d < 182 => 2,
        d if d < 365 => 3,
        d if d < 365 * 3 => 4,
        _ => 5,
    }
}

/// Days since 1970-01-01 → (year, month 1..=12). Howard Hinnant's algorithm.
fn civil(days: i64) -> (i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m)
}

pub fn now_unix() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

#[derive(Default, Clone)]
pub struct Node {
    pub name: String,
    pub parent: u32,
    pub depth: u16,
    pub size: u64,
    pub own_size: u64,
    pub files: u64,
    pub own_files: u32,
    pub dirs: u64,
    pub newest: i64,
    pub denied: bool,
    pub age: [u64; AGES],
    pub cat: [u64; CATS],
    /// Child folder indices, largest first.
    pub children: Vec<u32>,
    /// Number of nodes in this subtree as laid out in `Scan::nodes` (itself included).
    /// Fixed at scan time, so subtree ranges stay valid after a folder is removed.
    pub span: u32,
    /// Moved to the trash after the scan; hidden from every query.
    pub removed: bool,
}

#[derive(Default, Clone)]
pub struct ExtStat {
    pub bytes: u64,
    pub count: u64,
}

pub struct Progress {
    pub files: AtomicU64,
    pub dirs: AtomicU64,
    pub bytes: AtomicU64,
    pub denied: AtomicU64,
    pub cancel: AtomicBool,
    pub current: Mutex<String>,
}

impl Progress {
    pub fn new() -> Self {
        Self {
            files: AtomicU64::new(0),
            dirs: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            denied: AtomicU64::new(0),
            cancel: AtomicBool::new(false),
            current: Mutex::new(String::new()),
        }
    }
}

pub struct Scan {
    /// The scanned locations; more than one means node 0 is a synthetic "All drives" root.
    pub roots: Vec<String>,
    pub root: String,
    pub excluded: Vec<String>,
    pub nodes: Vec<Node>,
    pub exts: HashMap<String, ExtStat>,
    /// Bytes by last-write month; index 0 is the current month.
    pub months: Vec<u64>,
    pub months_older: u64,
    pub age_cat: [[u64; CATS]; AGES],
    pub cloud_bytes: u64,
    pub cloud_files: u64,
    pub denied: u64,
    pub scanned_at: i64,
    pub duration_ms: u64,
}

/// What every worker accumulates locally and merges once per directory.
struct Globals {
    exts: Mutex<HashMap<String, ExtStat>>,
    months: Mutex<(Vec<u64>, u64)>,
    age_cat: Mutex<[[u64; CATS]; AGES]>,
    cloud: Mutex<(u64, u64)>,
    /// Hard-linked files already counted, by (device, inode). Unix only.
    links: Mutex<HashSet<(u64, u64)>>,
}

struct Ctx<'a> {
    now: i64,
    now_month: i64,
    progress: &'a Progress,
    g: Globals,
    exclude: HashSet<String>,
}

struct Tree {
    node: Node,
    kids: Vec<Tree>,
}

fn walk(ctx: &Ctx, path: &str, name: String, depth: u16, dev: u64) -> Tree {
    let mut node = Node { name, depth, ..Default::default() };
    if ctx.progress.cancel.load(Relaxed) {
        return Tree { node, kids: Vec::new() };
    }
    let entries = match fsys::list_dir(path, dev) {
        Ok(e) => e,
        Err(_) => {
            node.denied = true;
            ctx.progress.denied.fetch_add(1, Relaxed);
            return Tree { node, kids: Vec::new() };
        }
    };

    let mut subdirs = Vec::new();
    let mut local_ext: HashMap<String, ExtStat> = HashMap::new();
    let mut local_months: Vec<(usize, u64)> = Vec::new();
    let mut local_older = 0u64;
    let mut local_age_cat = [[0u64; CATS]; AGES];
    let (mut cloud_b, mut cloud_n) = (0u64, 0u64);

    for e in entries {
        match e.kind {
            EntryKind::Dir => {
                subdirs.push(e.name);
                continue;
            }
            EntryKind::Skip => continue,
            EntryKind::Cloud => {
                cloud_b += e.size;
                cloud_n += 1;
                continue;
            }
            EntryKind::File => {}
        }
        if let Some(key) = e.hardlink {
            if !ctx.g.links.lock().insert(key) {
                continue; // another link to this file was already counted
            }
        }
        let ext = match e.name.rfind('.') {
            Some(i) if i > 0 && e.name.len() - i <= 16 => e.name[i + 1..].to_ascii_lowercase(),
            _ => String::new(),
        };
        let cat = category(&ext);
        let days = ((ctx.now - e.mtime) / 86_400).max(0);
        let age = age_bucket(days);

        node.own_size += e.size;
        node.own_files += 1;
        node.age[age] += e.size;
        node.cat[cat] += e.size;
        node.newest = node.newest.max(e.mtime);
        local_age_cat[age][cat] += e.size;

        let (y, m) = civil(e.mtime.div_euclid(86_400));
        let months_ago = (ctx.now_month - (y * 12 + m - 1)).max(0) as usize;
        if months_ago < MONTHS {
            local_months.push((months_ago, e.size));
        } else {
            local_older += e.size;
        }
        let s = local_ext.entry(ext).or_default();
        s.bytes += e.size;
        s.count += 1;
    }

    let p = ctx.progress;
    p.files.fetch_add(node.own_files as u64, Relaxed);
    p.dirs.fetch_add(1, Relaxed);
    p.bytes.fetch_add(node.own_size, Relaxed);
    if let Some(mut cur) = p.current.try_lock() {
        cur.clear();
        cur.push_str(path);
    }

    {
        let mut g = ctx.g.exts.lock();
        for (k, v) in local_ext {
            let s = g.entry(k).or_default();
            s.bytes += v.bytes;
            s.count += v.count;
        }
    }
    if !local_months.is_empty() || local_older > 0 {
        let mut g = ctx.g.months.lock();
        for (i, b) in local_months {
            g.0[i] += b;
        }
        g.1 += local_older;
    }
    {
        let mut g = ctx.g.age_cat.lock();
        for a in 0..AGES {
            for c in 0..CATS {
                g[a][c] += local_age_cat[a][c];
            }
        }
    }
    if cloud_n > 0 {
        let mut g = ctx.g.cloud.lock();
        g.0 += cloud_b;
        g.1 += cloud_n;
    }

    let base = if path.ends_with(SEP) { path.to_string() } else { format!("{path}{SEP}") };
    let kids: Vec<Tree> = subdirs
        .into_par_iter()
        .filter_map(|name| {
            let child_path = format!("{base}{name}");
            if !ctx.exclude.is_empty() && ctx.exclude.contains(&fsys::norm_key(&child_path)) {
                return None;
            }
            Some(walk(ctx, &child_path, name, depth + 1, dev))
        })
        .collect();

    node.size = node.own_size;
    node.files = node.own_files as u64;
    absorb(&mut node, &kids);
    Tree { node, kids }
}

fn flatten(tree: Tree, parent: u32, out: &mut Vec<Node>) -> u32 {
    let idx = out.len() as u32;
    let Tree { mut node, mut kids } = tree;
    node.parent = parent;
    kids.sort_unstable_by(|a, b| b.node.size.cmp(&a.node.size));
    out.push(node);
    let mut child_ids = Vec::with_capacity(kids.len());
    for k in kids {
        child_ids.push(flatten(k, idx, out));
    }
    out[idx as usize].children = child_ids;
    out[idx as usize].span = out.len() as u32 - idx;
    idx
}

/// Sums children into a parent, the same way `walk` does for real folders.
fn absorb(node: &mut Node, kids: &[Tree]) {
    for k in kids {
        let n = &k.node;
        node.size += n.size;
        node.files += n.files;
        node.dirs += n.dirs + 1;
        node.newest = node.newest.max(n.newest);
        for i in 0..AGES {
            node.age[i] += n.age[i];
        }
        for i in 0..CATS {
            node.cat[i] += n.cat[i];
        }
    }
}

pub const ALL_DRIVES: &str = "All drives";

/// Walks `roots`. `now` is the instant every age and month bucket is measured
/// from, passed in rather than read here so a second walk of an already-scanned
/// folder can be bucketed against the scan's own `scanned_at`.
pub fn run(roots: &[String], exclude: &[String], progress: &Progress, now: i64) -> Scan {
    let started = std::time::Instant::now();
    let (y, m) = civil(now.div_euclid(86_400));
    let ctx = Ctx {
        now,
        now_month: y * 12 + m - 1,
        progress,
        g: Globals {
            exts: Mutex::new(HashMap::new()),
            months: Mutex::new((vec![0; MONTHS], 0)),
            age_cat: Mutex::new([[0; CATS]; AGES]),
            cloud: Mutex::new((0, 0)),
            links: Mutex::new(HashSet::new()),
        },
        exclude: exclude.iter().map(|p| fsys::norm_key(p)).collect(),
    };

    // Directory listing is I/O bound; more threads than cores keeps NVMe queues full.
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(8) * 2;
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads.clamp(4, 48))
        .stack_size(8 * 1024 * 1024)
        .build()
        .expect("thread pool");
    let tree = pool.install(|| {
        if roots.len() == 1 {
            let r = &roots[0];
            walk(&ctx, r, r.clone(), 0, fsys::device_of(r))
        } else {
            // One synthetic root with each drive as a child, scanned in parallel.
            let mut kids: Vec<Tree> = roots
                .par_iter()
                .map(|r| walk(&ctx, r, r.clone(), 1, fsys::device_of(r)))
                .collect();
            kids.retain(|k| !k.node.denied || k.node.size > 0);
            let mut node = Node { name: ALL_DRIVES.to_string(), ..Default::default() };
            absorb(&mut node, &kids);
            Tree { node, kids }
        }
    });
    let root = if roots.len() == 1 { roots[0].clone() } else { ALL_DRIVES.to_string() };

    let mut nodes = Vec::with_capacity(progress.dirs.load(Relaxed) as usize + 1);
    flatten(tree, u32::MAX, &mut nodes);

    let g = ctx.g;
    let (months, months_older) = g.months.into_inner();
    let (cloud_bytes, cloud_files) = g.cloud.into_inner();
    Scan {
        roots: roots.to_vec(),
        root,
        excluded: exclude.to_vec(),
        nodes,
        exts: g.exts.into_inner(),
        months,
        months_older,
        age_cat: g.age_cat.into_inner(),
        cloud_bytes,
        cloud_files,
        denied: progress.denied.load(Relaxed),
        scanned_at: now,
        duration_ms: started.elapsed().as_millis() as u64,
    }
}

impl Scan {
    pub fn is_multi(&self) -> bool {
        self.roots.len() > 1
    }

    pub fn path_of(&self, mut idx: u32) -> String {
        if idx == 0 && self.is_multi() {
            return ALL_DRIVES.to_string();
        }
        let mut parts = Vec::new();
        while idx != u32::MAX {
            let n = &self.nodes[idx as usize];
            if !(idx == 0 && self.is_multi()) {
                parts.push(n.name.as_str());
            }
            idx = n.parent;
        }
        parts.reverse();
        let mut s = String::new();
        for (i, p) in parts.iter().enumerate() {
            if i > 0 && !s.ends_with(SEP) {
                s.push(SEP);
            }
            s.push_str(p);
        }
        s
    }

    /// Index of the node whose full path is exactly `path`, if this scan holds
    /// it. `None` when the folder was never counted here — another drive, a
    /// sibling, or a path this scan excluded.
    ///
    /// A linear pass that rebuilds each node's path: trashing is a one-off, and
    /// only scans whose roots overlap the folder ever reach here.
    pub fn find_path(&self, path: &str) -> Option<u32> {
        let key = fsys::norm_key(path);
        (0..self.nodes.len() as u32).find(|&i| {
            !(i == 0 && self.is_multi())
                && !self.nodes[i as usize].removed
                && fsys::norm_key(&self.path_of(i)) == key
        })
    }

    /// Takes a folder out of the tree after it was moved to the trash:
    /// its totals come off every ancestor and the whole subtree stops showing up.
    pub fn remove(&mut self, id: u32) {
        let Some(n) = self.nodes.get(id as usize).cloned() else { return };
        if id == 0 || n.removed {
            return;
        }
        for i in id as usize..(id + n.span) as usize {
            self.nodes[i].removed = true;
        }
        let mut p = n.parent;
        let mut first = true;
        while p != u32::MAX {
            let a = &mut self.nodes[p as usize];
            if first {
                a.children.retain(|&c| c != id);
                first = false;
            }
            a.size = a.size.saturating_sub(n.size);
            a.files = a.files.saturating_sub(n.files);
            a.dirs = a.dirs.saturating_sub(n.dirs + 1);
            for i in 0..AGES {
                a.age[i] = a.age[i].saturating_sub(n.age[i]);
            }
            for i in 0..CATS {
                a.cat[i] = a.cat[i].saturating_sub(n.cat[i]);
            }
            p = a.parent;
        }
        // Children lists are size-sorted; one parent changed size, re-sort its parent.
        let parent = n.parent;
        if parent != u32::MAX {
            let gp = self.nodes[parent as usize].parent;
            if gp != u32::MAX {
                let mut kids = std::mem::take(&mut self.nodes[gp as usize].children);
                kids.sort_unstable_by(|&a, &b| self.nodes[b as usize].size.cmp(&self.nodes[a as usize].size));
                self.nodes[gp as usize].children = kids;
            }
        }
    }

    /// `remove` keeps the tree honest, but four aggregates have no per-node
    /// breakdown: extensions, bytes by month, the age × type matrix, and the
    /// cloud totals. A folder that left the disk still counts in all of them,
    /// so a fresh tally of what was trashed is subtracted here.
    ///
    /// Hard links: the tally dedups them against itself only, while the scan
    /// deduped them across every root. A file in the trashed folder that has
    /// another link outside it was counted by the scan under the first path it
    /// reached, so subtracting this tally can take its bytes off a second time.
    /// The error is bounded by such files and a fresh scan clears it.
    pub fn subtract_trashed(&mut self, gone: &Scan) {
        let mut empty: Vec<&str> = Vec::new();
        for (ext, g) in &gone.exts {
            if let Some(e) = self.exts.get_mut(ext) {
                e.bytes = e.bytes.saturating_sub(g.bytes);
                e.count = e.count.saturating_sub(g.count);
                if e.bytes == 0 && e.count == 0 {
                    empty.push(ext.as_str());
                }
            }
        }
        for ext in empty {
            self.exts.remove(ext);
        }
        for (mine, theirs) in self.months.iter_mut().zip(&gone.months) {
            *mine = mine.saturating_sub(*theirs);
        }
        self.months_older = self.months_older.saturating_sub(gone.months_older);
        for a in 0..AGES {
            for c in 0..CATS {
                self.age_cat[a][c] = self.age_cat[a][c].saturating_sub(gone.age_cat[a][c]);
            }
        }
        self.cloud_bytes = self.cloud_bytes.saturating_sub(gone.cloud_bytes);
        self.cloud_files = self.cloud_files.saturating_sub(gone.cloud_files);
        self.denied = self.denied.saturating_sub(gone.denied);
    }

    /// A tally is only subtracted when the folder still matches what was scanned
    /// to within 2%. The subtraction only makes sense when the folder holds the
    /// bytes the scan counted: a folder that changed since then would subtract
    /// more than the scan added and skew the totals of folders it has nothing to
    /// do with, so the caller skips the subtraction instead and the folder keeps
    /// its stale contribution until the next scan.
    pub fn comparable_tally(scanned: u64, on_disk: u64) -> bool {
        scanned == 0 || scanned.abs_diff(on_disk) * 50 <= scanned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_totals(exts: &[(&str, u64, u64)], month0: u64, age_cat_cell: u64) -> Scan {
        let mut months = vec![0; MONTHS];
        months[0] = month0;
        let mut age_cat = [[0; CATS]; AGES];
        age_cat[2][4] = age_cat_cell;
        let mut map = std::collections::HashMap::new();
        for (ext, bytes, count) in exts {
            map.insert(ext.to_string(), ExtStat { bytes: *bytes, count: *count });
        }
        Scan {
            roots: Vec::new(),
            root: "/".to_string(),
            excluded: Vec::new(),
            nodes: Vec::new(),
            exts: map,
            months,
            months_older: 0,
            age_cat,
            cloud_bytes: 0,
            cloud_files: 0,
            denied: 0,
            scanned_at: 0,
            duration_ms: 0,
        }
    }

    #[test]
    fn subtract_trashed_removes_global_contributions() {
        let mut parent = with_totals(&[("mp4", 100, 2), ("iso", 40, 1)], 50, 70);
        let gone = with_totals(&[("mp4", 60, 1)], 20, 7);

        parent.subtract_trashed(&gone);

        assert_eq!(parent.exts["mp4"].bytes, 40);
        assert_eq!(parent.exts["mp4"].count, 1);
        assert_eq!(parent.exts["iso"].bytes, 40, "an extension the folder did not use is untouched");
        assert_eq!(parent.months[0], 30);
        assert_eq!(parent.age_cat[2][4], 63);
    }

    #[test]
    fn subtract_trashed_drops_an_extension_that_is_gone() {
        let mut parent = with_totals(&[("mp4", 60, 1)], 20, 7);
        let gone = with_totals(&[("mp4", 60, 1)], 20, 7);

        parent.subtract_trashed(&gone);

        assert!(!parent.exts.contains_key("mp4"), "a fully removed extension leaves the table");
        assert_eq!(parent.months[0], 0);
        assert_eq!(parent.age_cat[2][4], 0);
    }

    #[test]
    fn comparable_tally_gives_up_when_the_folder_moved_on() {
        assert!(Scan::comparable_tally(1000, 1000));
        assert!(Scan::comparable_tally(1000, 1020), "2% is still the same folder");
        assert!(Scan::comparable_tally(1000, 980));
        assert!(!Scan::comparable_tally(1000, 1021));
        assert!(!Scan::comparable_tally(1000, 1100));
        assert!(!Scan::comparable_tally(1000, 500));
        assert!(Scan::comparable_tally(0, 500), "an empty folder has nothing to skew");
    }

    #[test]
    fn subtract_trashed_never_underflows() {
        let mut parent = with_totals(&[("mp4", 10, 1)], 5, 3);
        let gone = with_totals(&[("mp4", 99, 9)], 99, 99);

        parent.subtract_trashed(&gone);

        assert!(parent.exts.get("mp4").map_or(true, |e| e.bytes == 0));
        assert_eq!(parent.months[0], 0);
        assert_eq!(parent.age_cat[2][4], 0);
        assert_eq!(parent.months_older, 0);
    }
}
