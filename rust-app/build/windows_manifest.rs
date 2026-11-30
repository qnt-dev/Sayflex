pub fn cargo_manifest_directory() -> std::path::PathBuf {
    // A cached build script may have been compiled in a different checkout.
    std::env::var_os("CARGO_MANIFEST_DIR")
        .expect("CARGO_MANIFEST_DIR is set by Cargo")
        .into()
}

pub fn embed_windows_manifest() {
    println!("cargo:rerun-if-env-changed=SAYFLEX_BUILD_COMMIT");
    #[cfg(target_os = "windows")]
    {
        let manifest = cargo_manifest_directory().join("../../windows/app.manifest");
        println!("cargo:rerun-if-changed={}", manifest.display());
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg=/MANIFESTINPUT:{}", manifest.display());
    }
}
