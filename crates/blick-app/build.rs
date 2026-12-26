fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(target_os = "windows")]
    embed_windows_icon();
}

#[cfg(target_os = "windows")]
fn embed_windows_icon() {
    use std::path::PathBuf;

    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let icon_src = manifest_dir.join("..").join("..").join("assets").join("Blick.ico");
    println!("cargo:rerun-if-changed={}", icon_src.display());

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let icon_dst = out_dir.join("Blick.ico");
    std::fs::copy(&icon_src, &icon_dst).expect("copy assets/Blick.ico to OUT_DIR");

    let rc_path = out_dir.join("blick.rc");
    // Resource ID 1 matches GPUI's Windows window-class icon loader (`LoadImageW(..., PCWSTR(1), ...)`).
    std::fs::write(&rc_path, "1 ICON \"Blick.ico\"\n").expect("write blick.rc");

    embed_resource::compile(&rc_path, embed_resource::NONE)
        .manifest_optional()
        .unwrap();
}
