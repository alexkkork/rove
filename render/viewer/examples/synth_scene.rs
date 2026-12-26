//! Writes the synthetic recordings the demo ships (`render/web/fixtures/*.jsonl`):
//! every shape, many materials, transparency, Neon, meshes (one failing) and
//! walking characters with made-up names. Real recordings never go there.
//!
//! ```text
//! cargo run --example synth_scene                      # the fixtures
//! cargo run --example synth_scene -- --city 20000 /tmp/city.jsonl
//! ```

use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--city") {
        let parts: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(6000);
        let out = PathBuf::from(args.get(2).cloned().unwrap_or_else(|| format!("city-{parts}.jsonl")));
        let text = rove_render::synth::city(parts).to_jsonl(0, "city");
        std::fs::write(&out, &text).unwrap_or_else(|e| panic!("{}: {e}", out.display()));
        println!("{} ({} KB)", out.display(), text.len() / 1024);
        return;
    }
    let dir = args.first().map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../web/fixtures"));
    std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
    for (name, rec) in rove_render::synth::fixtures() {
        let path = dir.join(name);
        let text = rec.to_jsonl(0, name.trim_end_matches(".jsonl"));
        std::fs::write(&path, &text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        println!("{} ({} KB, {} events)", path.display(), text.len() / 1024, rec.events.len());
    }
}
