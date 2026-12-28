//! Inspect the compiler output independently of the native emitter.

use std::io::{Cursor, Read};
use std::path::Path;

fn read_package(app: &Path) -> Vec<u8> {
    let bytes = std::fs::read(app).unwrap_or_else(|e| panic!("read {}: {e}", app.display()));
    assert!(
        bytes.len() > 40 && &bytes[0..4] == b"NAVX",
        "not a NAVX .app: {}",
        app.display()
    );
    bytes
}

fn payload(bytes: &[u8]) -> zip::ZipArchive<Cursor<&[u8]>> {
    // NAVX precedes the ZIP with its own fixed-width header.
    zip::ZipArchive::new(Cursor::new(&bytes[40..])).expect("parse zip payload")
}

pub fn read_app_entry(app: &Path, entry_name: &str) -> Vec<u8> {
    let bytes = read_package(app);
    let mut zip = payload(&bytes);
    let mut f = zip
        .by_name(entry_name)
        .unwrap_or_else(|_| panic!("entry {entry_name} missing in {}", app.display()));
    let mut out = Vec::new();
    f.read_to_end(&mut out).unwrap();
    out
}

pub fn entry_names(app: &Path) -> Vec<String> {
    let bytes = read_package(app);
    let mut zip = payload(&bytes);
    let mut names: Vec<String> = (0..zip.len())
        .map(|i| zip.by_index(i).unwrap().name().unwrap().to_string())
        .collect();
    names.sort();
    names
}
