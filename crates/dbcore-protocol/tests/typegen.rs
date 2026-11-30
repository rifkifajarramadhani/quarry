//! Fails when the tracked TypeScript definitions differ from fresh output.
//! Fix a failure by running `cargo run -p dbcore-protocol --bin gen-ts`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

fn read_dir(dir: &Path) -> BTreeMap<String, String> {
    fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .map(|entry| {
            let path = entry.expect("directory entry").path();
            let name = path
                .file_name()
                .expect("file name")
                .to_string_lossy()
                .into_owned();
            (name, fs::read_to_string(&path).expect("readable file"))
        })
        .collect()
}

#[test]
fn generated_typescript_matches_tracked_files() {
    let fresh = tempfile::tempdir().unwrap();
    dbcore_protocol::typegen::generate(fresh.path()).unwrap();

    let tracked = read_dir(&dbcore_protocol::typegen::default_out_dir());
    let fresh = read_dir(fresh.path());
    let tracked_names: Vec<_> = tracked.keys().collect();
    let fresh_names: Vec<_> = fresh.keys().collect();
    assert_eq!(
        tracked_names, fresh_names,
        "generated file set drifted; run `cargo run -p dbcore-protocol --bin gen-ts`"
    );
    for (name, text) in &fresh {
        assert_eq!(
            tracked.get(name),
            Some(text),
            "{name} drifted; run `cargo run -p dbcore-protocol --bin gen-ts`"
        );
    }
}
