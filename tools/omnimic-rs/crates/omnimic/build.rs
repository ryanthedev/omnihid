fn main() {
    let plist = std::fs::canonicalize("Info.plist").unwrap();
    println!("cargo:rerun-if-changed=Info.plist");
    println!(
        "cargo:rustc-link-arg=-Wl,-sectcreate,__TEXT,__info_plist,{}",
        plist.display()
    );
}
