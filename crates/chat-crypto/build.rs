fn main() {
    println!("cargo:rerun-if-changed=native/bridge.c");
    println!("cargo:rerun-if-changed=native/bridge.h");
    if std::env::var_os("CARGO_FEATURE_OTR").is_some() {
        let otr = pkg_config::Config::new()
            .probe("libotr")
            .expect("install libotr development files (libotr >= 4.1)");
        let gcrypt = pkg_config::Config::new()
            .probe("libgcrypt")
            .expect("install libgcrypt development files");
        let mut build = cc::Build::new();
        build
            .file("native/bridge.c")
            .includes(otr.include_paths)
            .includes(gcrypt.include_paths)
            .compile("chat_otr");
    }
}
