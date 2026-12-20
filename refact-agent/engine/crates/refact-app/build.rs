fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if cfg!(feature = "desktop-native-preview")
        && std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos")
        && !std::env::var("CARGO_ENCODED_RUSTFLAGS")
            .unwrap_or_default()
            .split('\x1f')
            .any(|flag| flag == "link-arg=-Wl,-rpath,/usr/lib/swift")
    {
        println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
    }
}
