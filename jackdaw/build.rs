//! Embeds the built web UI (feature `ui`): writes `ui_assets.rs`, a table of the files in `ui-dist/`, which `web/`
//! builds into.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

const NOT_BUILT: &str = "<!doctype html><meta charset=utf-8><title>jackdaw</title>\
<h1>The web UI is not built</h1><p>Run <code>npm ci &amp;&amp; npm run build</code> in <code>web/</code>, then build \
the server again.</p>";

fn collect(root: &Path, directory: &Path, found: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for path in entries.flatten().map(|entry| entry.path()) {
        if path.is_dir() {
            collect(root, &path, found);
        } else if let Ok(relative) = path.strip_prefix(root) {
            let name: Vec<_> = relative
                .components()
                .map(|part| part.as_os_str().to_string_lossy())
                .collect();
            found.push((name.join("/"), path.clone()));
        }
    }
}

fn main() -> std::io::Result<()> {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var_os("CARGO_FEATURE_UI").is_none() {
        return Ok(());
    }
    let (Some(manifest), Some(out)) = (
        std::env::var_os("CARGO_MANIFEST_DIR"),
        std::env::var_os("OUT_DIR"),
    ) else {
        return Err(std::io::Error::other("not run by cargo"));
    };
    let dist = PathBuf::from(manifest).join("ui-dist");
    let out = PathBuf::from(out);
    println!("cargo:rerun-if-changed={}", dist.display());

    let mut files = Vec::new();
    collect(&dist, &dist, &mut files);
    files.sort();
    if !files.iter().any(|(name, _)| name == "index.html") {
        let placeholder = out.join("ui_not_built.html");
        std::fs::write(&placeholder, NOT_BUILT)?;
        files = vec![("index.html".to_string(), placeholder)];
    }

    let mut table = String::from("static ASSETS: &[(&str, &[u8])] = &[\n");
    for (name, path) in files {
        // `{:?}` quotes and escapes both as Rust string literals.
        let _ = writeln!(
            table,
            "    ({name:?}, include_bytes!({:?})),",
            path.display().to_string()
        );
    }
    table.push_str("];\n");
    std::fs::write(out.join("ui_assets.rs"), table)
}
