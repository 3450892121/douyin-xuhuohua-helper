use std::{fs, path::Path};

// Both the library and the desktop test binary must stay inside the Rust workspace,
// even when launched with the user's usual TEMP and APPDATA.
pub fn test_dir() -> tempfile::TempDir {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("tmp");
    fs::create_dir_all(&root).unwrap();
    let suite = std::thread::current();
    let name = suite
        .name()
        .unwrap_or("webview")
        .split("::")
        .next()
        .unwrap();
    tempfile::Builder::new()
        .prefix(&format!("{name}-{}-", std::process::id()))
        .tempdir_in(root)
        .expect("独立测试目录")
}
