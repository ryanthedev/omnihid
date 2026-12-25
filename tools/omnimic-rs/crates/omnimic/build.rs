use std::{
    fs,
    path::{Path, PathBuf},
};

/// All files that determine what the binary does.
fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, found);
        } else {
            found.push(path);
        }
    }
}
/// FNV-1a over names and contents, so equal sources give equal versions on every machine.
fn source_id(root: &Path) -> u64 {
    let mut files = vec![root.join("Cargo.toml"), root.join("Cargo.lock")];
    let crates = fs::read_dir(root.join("crates")).unwrap();
    for krate in crates.map(|e| e.unwrap().path()) {
        for file in ["Cargo.toml", "Info.plist", "build.rs"] {
            files.extend(Some(krate.join(file)).filter(|p| p.exists()));
        }
        println!("cargo:rerun-if-changed={}", krate.join("src").display());
        sources(&krate.join("src"), &mut files);
    }
    // Patched dependencies: Cargo.lock has no checksum for them.
    let vendor = root.join("vendor");
    println!("cargo:rerun-if-changed={}", vendor.display());
    sources(&vendor, &mut files);
    files.sort();
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for file in files {
        println!("cargo:rerun-if-changed={}", file.display());
        let name = file.strip_prefix(root).unwrap().to_str().unwrap();
        let bytes = fs::read(&file).unwrap();
        for byte in name.bytes().chain([0]).chain(bytes) {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
        }
    }
    hash
}
fn main() {
    let plist = fs::canonicalize("Info.plist").unwrap();
    println!(
        "cargo:rustc-link-arg=-Wl,-sectcreate,__TEXT,__info_plist,{}",
        plist.display()
    );
    let root = fs::canonicalize("../..").unwrap();
    println!(
        "cargo:rustc-env=OMNIMIC_SOURCE_ID={:016x}",
        source_id(&root)
    );
}
