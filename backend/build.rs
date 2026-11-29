//! Computes the dev-mode code fingerprint of the sealed grader at build time.
//!
//! In dev mode (no TEE) the grader's code hash is sha256 over its own source:
//! `src/enclave/**`, `src/gyms/**`, `src/voucher.rs` and `src/x402.rs`, in
//! sorted path order, each file contributing its relative path and then its
//! bytes, followed by the tamper switch (`tamper:none` / `tamper:inflate`).
//! Hashing here, rather than reading files at runtime, makes the fingerprint
//! exactly the code compiled into the binary.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// Files and directories that make up the grader.
const GRADER_SOURCES: &[&str] = &["src/enclave", "src/gyms", "src/voucher.rs", "src/x402.rs"];

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

fn main() {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for entry in GRADER_SOURCES {
        println!("cargo:rerun-if-changed={entry}");
        let full = root.join(entry);
        if full.is_dir() {
            collect(&full, &mut files);
        } else if full.exists() {
            files.push(full);
        }
    }
    // Relative paths with forward slashes, so the hash is the same on every OS.
    let mut rel: Vec<(String, PathBuf)> = files
        .into_iter()
        .map(|f| {
            let r = f.strip_prefix(&root).unwrap_or(&f).to_string_lossy().replace('\\', "/");
            (r, f)
        })
        .collect();
    rel.sort();

    let mut h = Sha256::new();
    for (name, path) in &rel {
        h.update(name.as_bytes());
        h.update(std::fs::read(path).expect("read grader source"));
    }
    // The tamper switch changes grading, so it changes the fingerprint, exactly as an edited build would.
    for (tamper, var) in [("none", "MODELMON_DEV_CODE_HASH_NONE"), ("inflate", "MODELMON_DEV_CODE_HASH_INFLATE")] {
        let mut t = h.clone();
        t.update(format!("tamper:{tamper}").as_bytes());
        let hex: String = t.finalize().iter().map(|b| format!("{b:02x}")).collect();
        println!("cargo:rustc-env={var}={hex}");
    }
}
