// SPDX-License-Identifier: MIT OR Apache-2.0
use std::env;
use std::path::PathBuf;

fn main() {
    let manifest_dir = env::var("CARGO_MANIFEST_DIR").unwrap();
    let config = cbindgen::Config::from_root_or_default(&manifest_dir);
    let include_dir = PathBuf::from(&manifest_dir).join("include");
    std::fs::create_dir_all(&include_dir).expect("create include/");
    // The crate's own version, for display: the header changes when it is
    // bumped, which is intended. `GF_ABI_VERSION` (src/lib.rs) is the separate,
    // hand-maintained number that says whether the layouts changed.
    let version = |part: &str| env::var(format!("CARGO_PKG_VERSION_{part}")).unwrap();
    let version_macros = format!(
        "\n#define GF_VERSION_MAJOR {}\n#define GF_VERSION_MINOR {}\n#define GF_VERSION_PATCH {}\n",
        version("MAJOR"),
        version("MINOR"),
        version("PATCH"),
    );
    cbindgen::Builder::new()
        .with_config(config)
        .with_after_include(version_macros)
        .with_crate(manifest_dir.clone())
        .with_language(cbindgen::Language::C)
        .generate()
        .expect("cbindgen failed")
        .write_to_file(include_dir.join("ghostframe_client.h"));
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=cbindgen.toml");
    set_soname(&manifest_dir);
}

/// Names the shared library `libghostframe_client.so.<GF_ABI_VERSION>` in its
/// ELF header, so a program linked against it records that name and the
/// loader refuses a library of another ABI revision. `ci/install.sh` reads it
/// back from the built library and installs under it, with the unversioned
/// `.so` as a link for the linker. `GF_ABI_VERSION` is read from `src/lib.rs`,
/// where it is defined once: a build script cannot see the crate's constants.
fn set_soname(manifest_dir: &str) {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    let lib_rs = std::fs::read_to_string(PathBuf::from(manifest_dir).join("src/lib.rs"))
        .expect("read src/lib.rs");
    let abi = lib_rs
        .lines()
        .find_map(|l| l.trim().strip_prefix("pub const GF_ABI_VERSION: u32 = "))
        .and_then(|rest| rest.strip_suffix(';'))
        .and_then(|n| n.trim().parse::<u32>().ok())
        .expect("src/lib.rs defines `pub const GF_ABI_VERSION: u32 = <n>;`");
    println!("cargo:rustc-cdylib-link-arg=-Wl,-soname,libghostframe_client.so.{abi}");
}
