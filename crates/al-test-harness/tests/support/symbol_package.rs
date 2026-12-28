//! Build an in-memory AL package with optional navigable source files.

pub fn symbol_package_with_source(
    app_id: &str,
    name: &str,
    symbols: serde_json::Value,
    source: &[(&str, &str)],
) -> Vec<u8> {
    use std::io::Write;
    let manifest = format!(
        r#"<?xml version="1.0"?><Package><App Id="{app_id}" Name="{name}" Publisher="Tests" Version="1.0.0.0" /></Package>"#
    );
    let symbols = symbols.to_string();
    let mut archive = Vec::new();
    {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut archive));
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("NavxManifest.xml", options).unwrap();
        zip.write_all(manifest.as_bytes()).unwrap();
        zip.start_file("SymbolReference.json", options).unwrap();
        zip.write_all(symbols.as_bytes()).unwrap();
        for &(path, text) in source {
            zip.start_file(path, options).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }
    let mut bytes = b"NAVX".to_vec();
    bytes.resize(40, 0);
    bytes.extend_from_slice(&archive);
    bytes
}
