use superblock_core::{fsys, history, query, scan};

use parking_lot::{Mutex, RwLock};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, State};

/// One finished scan, kept in memory until the app closes.
struct Cached {
    scan: scan::Scan,
    growth: Option<history::Growth>,
}

/// Every scan made since the app started, by scan target, so going back to a target
/// already scanned this session is instant. Nothing here is written to disk: closing
/// the app frees it all. Snapshots for Growth are the only scan data that persists.
#[derive(Default)]
struct AppState {
    scans: RwLock<HashMap<String, Cached>>,
    /// The target the tabs are showing.
    current: RwLock<Option<String>>,
    progress: Mutex<Option<Arc<scan::Progress>>>,
    busy: AtomicBool,
}

/// A target scanned this session, for the sidebar.
#[derive(Serialize)]
struct CachedInfo {
    key: String,
    scanned_at: i64,
    duration_ms: u64,
    total: u64,
}

#[derive(Serialize, Clone)]
struct ProgressEvent {
    files: u64,
    dirs: u64,
    bytes: u64,
    denied: u64,
    current: String,
    elapsed_ms: u64,
}

#[tauri::command]
fn list_drives() -> Vec<fsys::Drive> {
    fsys::list_drives()
}

/// Clears the scan `busy` flag when the scan thread exits, on every path:
/// completion, cancellation, early return, or (in dev builds) a panic in the scanner.
/// Release builds use `panic = "abort"`, so there a panic ends the app instead; the
/// guard still covers every normal exit path.
struct BusyGuard {
    app: AppHandle,
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.app.state::<AppState>().busy.store(false, Relaxed);
    }
}

/// The one place a scan target's key is normalised. Every command that takes a key
/// goes through this, so the same target always finds the same cached scan.
/// Windows paths ignore case; macOS and Linux keys stay exact. The frontend applies
/// the same rule (`targetKey` in src/lib/ui.tsx) before looking keys up.
fn target_key(key: &str) -> String {
    if cfg!(windows) { key.to_lowercase() } else { key.to_string() }
}

#[tauri::command]
fn start_scan(app: AppHandle, state: State<'_, AppState>, key: String, roots: Vec<String>, exclude: Vec<String>) -> Result<(), String> {
    if key.is_empty() {
        return Err("Nothing to scan".into());
    }
    // One target, one entry: normalize the key the same way paths are normalized,
    // so the same folder scanned twice replaces its entry instead of doubling memory.
    let key = target_key(&key);
    let roots: Vec<String> = roots.iter().map(|r| normalize_root(r)).collect();
    if roots.is_empty() {
        return Err("Nothing to scan".into());
    }
    if let Some(bad) = roots.iter().find(|r| !std::path::Path::new(r).is_dir()) {
        return Err(format!("{bad} is not a folder"));
    }
    if state.busy.swap(true, Relaxed) {
        return Err("A scan is already running".into());
    }
    let progress = Arc::new(scan::Progress::new());
    *state.progress.lock() = Some(progress.clone());

    std::thread::spawn(move || {
        let _busy = BusyGuard { app: app.clone() };
        let started = Instant::now();
        let done = Arc::new(AtomicBool::new(false));
        let ticker = {
            let (app, progress, done) = (app.clone(), progress.clone(), done.clone());
            std::thread::spawn(move || {
                while !done.load(Relaxed) {
                    let _ = app.emit("scan-progress", snapshot(&progress, started));
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
        };

        // Only catches in dev builds (release aborts on panic, see BusyGuard).
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            scan::run(&roots, &exclude, &progress, scan::now_unix())
        }));
        // Always release the ticker: a panicking scan must not leave it emitting forever.
        done.store(true, Relaxed);
        let _ = ticker.join();

        let Ok(result) = result else {
            eprintln!("scan thread panicked; treating the scan as cancelled");
            let _ = app.emit("scan-cancelled", ());
            return;
        };

        let state = app.state::<AppState>();
        if progress.cancel.load(Relaxed) {
            let _ = app.emit("scan-cancelled", ());
            return;
        }
        let growth = app.path().app_data_dir().map(|dir| history::record(&dir, &result)).ok();
        let summary = query::summary(&result);
        // A rescan replaces the earlier result for the same target.
        state.scans.write().insert(key.clone(), Cached { scan: result, growth });
        *state.current.write() = Some(key);
        let _ = app.emit("scan-done", summary);
    });
    Ok(())
}

fn normalize_root(root: &str) -> String {
    let r = root.trim();
    if cfg!(windows) {
        let r = r.replace('/', "\\");
        if r.len() == 2 && r.ends_with(':') {
            return format!("{r}\\");
        }
        if r.len() > 3 {
            return r.trim_end_matches('\\').to_string();
        }
        return r;
    }
    if r.len() > 1 { r.trim_end_matches('/').to_string() } else { r.to_string() }
}

fn snapshot(p: &scan::Progress, started: Instant) -> ProgressEvent {
    ProgressEvent {
        files: p.files.load(Relaxed),
        dirs: p.dirs.load(Relaxed),
        bytes: p.bytes.load(Relaxed),
        denied: p.denied.load(Relaxed),
        current: p.current.lock().clone(),
        elapsed_ms: started.elapsed().as_millis() as u64,
    }
}

#[tauri::command]
fn cancel_scan(state: State<'_, AppState>) {
    if let Some(p) = state.progress.lock().as_ref() {
        p.cancel.store(true, Relaxed);
    }
}

fn with_scan<T>(state: &State<'_, AppState>, f: impl FnOnce(&scan::Scan) -> T) -> Result<T, String> {
    let key = state.current.read().clone().ok_or("No scan yet")?;
    state.scans.read().get(&key).map(|c| f(&c.scan)).ok_or_else(|| "No scan yet".to_string())
}

/// Shows a target scanned earlier this session, without scanning it again.
/// None when it hasn't been scanned since the app started.
#[tauri::command]
fn open_scan(state: State<'_, AppState>, key: String) -> Option<query::Summary> {
    let key = target_key(&key);
    let summary = state.scans.read().get(&key).map(|c| query::summary(&c.scan))?;
    *state.current.write() = Some(key);
    Some(summary)
}

#[tauri::command]
fn cached_scans(state: State<'_, AppState>) -> Vec<CachedInfo> {
    state
        .scans
        .read()
        .iter()
        .map(|(key, c)| CachedInfo {
            key: key.clone(),
            scanned_at: c.scan.scanned_at,
            duration_ms: c.scan.duration_ms,
            total: c.scan.nodes.first().map(|n| n.size).unwrap_or(0),
        })
        .collect()
}

#[tauri::command]
fn get_summary(state: State<'_, AppState>) -> Result<query::Summary, String> {
    with_scan(&state, query::summary)
}

#[tauri::command]
fn top_folders(state: State<'_, AppState>, query: query::Query) -> Result<query::TopResult, String> {
    with_scan(&state, |s| query::top_folders(s, &query))
}

#[tauri::command]
fn folder_detail(state: State<'_, AppState>, id: u32) -> Result<query::Detail, String> {
    with_scan(&state, |s| query::detail(s, id))?.ok_or_else(|| "Unknown folder".to_string())
}

#[tauri::command]
fn get_growth(state: State<'_, AppState>) -> Option<history::Growth> {
    let key = state.current.read().clone()?;
    state.scans.read().get(&key).and_then(|c| c.growth.clone())
}

/// Moves a scanned folder to the Recycle Bin / Trash (never a permanent delete),
/// then takes it out of every cached scan that counted it so every view updates
/// without rescanning.
///
/// Both the tally walk and the move touch the disk, so they run on the blocking
/// pool: a sync command would run them on Tauri's main thread and freeze the
/// window for as long as the folder takes to walk and move.
#[tauri::command]
async fn trash_folder(app: AppHandle, id: u32) -> Result<query::Summary, String> {
    // Everything the blocking work needs is copied out of the scan first: the
    // read guard must not live across the await, and `State` cannot be moved
    // into another thread.
    let (key, path, scanned, scanned_at, exclude) = {
        let state = app.state::<AppState>();
        // A completing scan replaces the whole result; mutating mid-scan would be overwritten.
        if state.busy.load(Relaxed) {
            return Err("A scan is running".to_string());
        }
        let key = state.current.read().clone().ok_or("No scan yet")?;
        let scans = state.scans.read();
        let s = &scans.get(&key).ok_or("No scan yet")?.scan;
        if id == 0 || id as usize >= s.nodes.len() || s.nodes[id as usize].removed {
            return Err("That folder is no longer in the scan".into());
        }
        (key, s.path_of(id), s.nodes[id as usize].size, s.scanned_at, s.excluded.clone())
    };
    // Extensions, bytes by month, the age × type matrix and the cloud totals are
    // global — nothing on a node can un-count them, so a folder that left the disk
    // kept showing up in the Types, Age and Overview views. Tally it once, before
    // it moves: one metadata walk of that folder, not a rescan of the root.
    //
    // The walk is bucketed against the scan's own `scanned_at`, never `now_unix()`:
    // it rebuilds the same months[] and age buckets the scan filled, so a folder
    // trashed after a month boundary still lands where the scan counted it.
    //
    // Exclusions are the scan's list for the same reason: a skipped folder inside
    // this one was never added to the totals, so the tally must skip it too.
    //
    // Hard links: this walk dedups them against itself only, while the scan
    // deduped across every root — a link whose twin sits outside this folder was
    // counted under the twin's path, so its bytes can come off twice. Noted, not
    // fixed: see `Scan::subtract_trashed`.
    let walk_path = path.clone();
    let tally = tauri::async_runtime::spawn_blocking(move || {
        let gone = scan::run(std::slice::from_ref(&walk_path), &exclude, &scan::Progress::new(), scanned_at);
        trash::delete(&walk_path)
            .map_err(|e| format!("Could not move {walk_path} to the trash: {e}"))?;
        Ok::<scan::Scan, String>(gone)
    })
    .await
    .map_err(|e| format!("Could not move {path} to the trash: {e}"))??;

    let state = app.state::<AppState>();
    let mut scans = state.scans.write();

    // Every cached target that holds this folder is now wrong in the same four
    // aggregates — the target on screen, "All drives", and the drive or parent
    // folder it was scanned under all counted the same bytes. Subtract the one
    // tally from each tree that counted the folder, measured against that scan's
    // own size for it, and remove the node there.
    //
    // `find_path` reads the live tree, so a rescan that finished while the folder
    // moved is handled: if it counted the folder the tally still comes off, and
    // if it already saw the trash the folder is no longer in it. A scan whose
    // tree does not contain the folder (another drive, a sibling, or a path it
    // excluded) is left alone.
    //
    // The tally is bucketed in the trashing scan's terms. Another cached target
    // made in the same session usually shares the month bucket and the exclusion
    // list; one scanned across a month boundary, or with different exclusions
    // inside this folder, can put these bytes slightly off until its next scan.
    let on_disk = tally.nodes.first().map(|n| n.size).unwrap_or(0);
    let mut summary = None;
    for (k, c) in scans.iter_mut() {
        // Cheap reject first: a target that shares no path with the folder
        // cannot hold it.
        if !c.scan.roots.iter().any(|r| overlaps(r, &path)) {
            continue;
        }
        let Some(found) = c.scan.find_path(&path) else { continue };
        // The scan root itself is the folder being trashed: all of that target
        // is gone, and the retain below forgets it.
        if found == 0 {
            continue;
        }
        // The size the trashing scan counted when the move started; a scan that
        // was replaced mid-move is compared against its own node instead.
        let counted = if k == &key && found == id { scanned } else { c.scan.nodes[found as usize].size };
        c.scan.remove(found);
        // If the folder changed size since the scan, the fresh tally is not what
        // that scan counted; leave its global totals alone rather than skew them.
        if scan::Scan::comparable_tally(counted, on_disk) {
            c.scan.subtract_trashed(&tally);
        }
        if k == &key {
            summary = Some(query::summary(&c.scan));
        }
    }
    // A target whose root sits inside the trashed folder has nothing left on
    // disk, and no tally of an ancestor can repair a subtree: forget it, so
    // opening one asks to scan instead of showing data that is in the trash.
    // Targets that contain the folder were updated above; unrelated ones, and
    // ones that excluded it, stay as they are.
    scans.retain(|k, c| k == &key || !c.scan.roots.iter().any(|r| is_inside(r, &path)));
    let s = scans.get(&key).ok_or("No scan yet")?;
    Ok(summary.unwrap_or_else(|| query::summary(&s.scan)))
}

/// True when one path contains the other (or they are the same).
fn overlaps(root: &str, path: &str) -> bool {
    is_inside(root, path) || is_inside(path, root)
}

/// True when `inner` is `outer` itself or sits below it.
fn is_inside(inner: &str, outer: &str) -> bool {
    let (inner, outer) = (fsys::norm_key(inner), fsys::norm_key(outer));
    // Only the platform separator splits: on macOS and Linux '\' is a filename character.
    let outer = outer.trim_end_matches(fsys::SEP);
    inner == outer || inner.strip_prefix(outer).is_some_and(|rest| rest.starts_with(fsys::SEP))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            list_drives,
            start_scan,
            cancel_scan,
            get_summary,
            top_folders,
            folder_detail,
            get_growth,
            trash_folder,
            open_scan,
            cached_scans
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::overlaps;

    #[cfg(windows)]
    #[test]
    fn overlapping_targets_windows() {
        assert!(overlaps(r"C:\", r"C:\Users\me\Videos"), "a drive holds its folders");
        assert!(overlaps(r"C:\Users\me\Videos\Old", r"C:\Users\me\Videos"), "a scanned folder inside the trashed one");
        assert!(overlaps(r"c:\users", r"C:\Users"), "case does not matter on Windows");
        assert!(!overlaps(r"D:\", r"C:\Users"), "another drive");
        assert!(!overlaps(r"C:\Users\me\Videos2", r"C:\Users\me\Videos"), "a sibling with a longer name");
        // Mixed separators never reach here on Windows: normalize_root turns '/' into '\'.
        assert!(overlaps(r"C:\Users\me\Videos\", r"C:\Users\me\Videos\Old"), "trailing separators do not matter");
    }

    #[cfg(unix)]
    #[test]
    fn overlapping_targets_unix() {
        assert!(overlaps("/", "/home/me/Videos"));
        assert!(overlaps("/home/me/Videos/Old", "/home/me/Videos"));
        assert!(!overlaps("/mnt/data", "/home/me"));
        assert!(!overlaps("/home/me/Videos2", "/home/me/Videos"));
        assert!(overlaps("/home/me/Videos/", "/home/me/Videos/Old"), "trailing separators do not matter");
    }
}
