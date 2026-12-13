// SPDX-License-Identifier: AGPL-3.0-or-later
use std::env;
use std::path::PathBuf;

fn main() {
    let manifest_dir = env::var("CARGO_MANIFEST_DIR").unwrap();
    let config = cbindgen::Config::from_root_or_default(&manifest_dir);
    let include_dir = PathBuf::from(&manifest_dir).join("include");
    std::fs::create_dir_all(&include_dir).expect("create include/");
    cbindgen::Builder::new()
        .with_config(config)
        .with_crate(manifest_dir.clone())
        .with_language(cbindgen::Language::C)
        .generate()
        .expect("cbindgen failed")
        .write_to_file(include_dir.join("ghostframe.h"));
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=cbindgen.toml");
    // The ELF name of the shared library, `libghostframe.so.<major>`: a program
    // linked against it records that name, and `ci/install.sh` installs under
    // it, with the unversioned `.so` as a link for the linker. The C API has no
    // ABI revision number of its own (the client's has `GF_ABI_VERSION`), so
    // the crate's major version stands in for one.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        let major = env::var("CARGO_PKG_VERSION_MAJOR").unwrap();
        println!("cargo:rustc-cdylib-link-arg=-Wl,-soname,libghostframe.so.{major}");
    }
}
