//! Headless scan, for benchmarking and for UI work in a plain browser.
//!
//!   cargo run --release --example bench -- C:\
//!   cargo run --release --example bench -- C:\ --dump ../public/fixture.json
//!
//! `--dump` writes a fixture the UI loads when it runs outside Tauri (`npm run dev`).
//! It contains your real folder names, so `public/fixture.json` is gitignored.
use superblock_core::{query, scan};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let root = args.get(1).cloned().unwrap_or_else(|| if cfg!(windows) { "C:\\".into() } else { "/".into() });
    let dump = args.iter().position(|a| a == "--dump").and_then(|i| args.get(i + 1)).cloned();

    let progress = scan::Progress::new();
    let s = scan::run(std::slice::from_ref(&root), &[], &progress, scan::now_unix());
    let sum = query::summary(&s);
    println!(
        "{}: {:.2} GB in {} files, {} folders, {} denied, {} ms",
        s.root,
        sum.total as f64 / 1e9,
        sum.files,
        sum.dirs,
        sum.denied,
        s.duration_ms
    );

    let q = |json: &str| -> query::Query { serde_json::from_str(json).unwrap() };
    let top = query::top_folders(&s, &q(r#"{"mode":"hotspot","sort":"size","limit":300,"min_depth":1}"#));
    for r in top.rows.iter().take(10) {
        println!("{:>10.2} GB  {}", r.size as f64 / 1e9, r.path);
    }

    if let Some(path) = dump {
        let cold = query::top_folders(&s, &q(r#"{"mode":"hotspot","sort":"cold","limit":12}"#));
        let details: Vec<_> = top.rows.iter().take(40).filter_map(|r| query::detail(&s, r.id)).collect();
        let json = serde_json::json!({ "summary": sum, "top": top, "cold": cold, "details": details });
        std::fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
        println!("wrote {path}");
    }
}
