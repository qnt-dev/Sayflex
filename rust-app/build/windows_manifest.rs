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
        let version = format!(
            "{}.{}.{}.0",
            env!("CARGO_PKG_VERSION_MAJOR"),
            env!("CARGO_PKG_VERSION_MINOR"),
            env!("CARGO_PKG_VERSION_PATCH")
        );
        let template = std::fs::read_to_string(&manifest).expect("read Windows manifest template");
        let text = template.replace("version=\"0.0.0.0\"", &format!("version=\"{version}\""));
        assert_ne!(
            text, template,
            "Windows assembly version placeholder missing"
        );
        let output = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("Cargo OUT_DIR"))
            .join("sayflex.app.manifest");
        std::fs::write(&output, text).expect("write versioned Windows manifest");
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg=/MANIFESTINPUT:{}", output.display());
    }
}
