// SPDX-License-Identifier: MIT OR Apache-2.0
use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let ghostbridge_dir = manifest_dir.join("../ghostbridge");
    let web_dist = manifest_dir.join("../ghostframe-web-client/dist");

    // Which ghostbridge archive to build. With the `web-embed` feature the
    // archive carries the browser SPA, which means dist/ must be built
    // first; without it, `-tags noweb` drops the //go:embed and the whole
    // browser build step with it. The native client takes the second path -- it
    // links ghostbridge for tsnet and never serves a browser anything.
    let web_embed = env::var_os("CARGO_FEATURE_WEB_EMBED").is_some();

    // Build the ghostbridge Go c-archive from a *mirror* of the sources in
    // OUT_DIR, never from ghostbridge/ itself.
    //
    // OUT_DIR is per package and per feature set, and cargo holds a lock on
    // the build, so two cargo processes (a terminal build beside
    // rust-analyzer, a second CARGO_TARGET_DIR) can no longer interleave a
    // copy of the SPA with `go build` reading `//go:embed all:dist`, and
    // embed a torn bundle. Building from here also keeps cargo from writing
    // into the source tree: it used to leave ghostbridge/dist/ behind.
    // `//go:embed` follows neither symlinks nor `..`, which is why the SPA has
    // to be copied next to the Go sources at all.
    //
    // The archive goes into OUT_DIR as well: cargo fingerprints
    // rerun-if-changed paths by mtime, and writing the output into a watched
    // directory made every cargo invocation rerun this script.
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let src = out_dir.join("ghostbridge-src");
    let archive = out_dir.join("libghostbridge.a");

    mirror_go_sources(&ghostbridge_dir, &src);
    if web_embed {
        // Missing or empty dist/ is a build-order error (`just build-web`),
        // not something to discover as a Go "no matching files" message.
        assert!(
            web_dist.join("index.html").is_file(),
            "ghostframe-web-client/dist is not built: ghostbridge //go:embeds the SPA \
             at compile time. Run `just build-web` (or ci/build-web.sh) first."
        );
        sync_dir(&web_dist, &src.join("dist")).expect("mirror ghostframe-web-client/dist");
        // Whatever the mirror holds is what gets embedded; prove it is a SPA.
        assert!(
            src.join("dist/index.html").is_file(),
            "the SPA mirror {} has no index.html",
            src.join("dist").display()
        );
    } else {
        // A noweb archive embeds nothing; a dist/ left by an earlier
        // web-embed build of this OUT_DIR must not be mistaken for input.
        let _ = fs::remove_dir_all(src.join("dist"));
    }

    // `GO` selects the toolchain binary, like `RUSTC` does for cargo.
    let go = env::var("GO").unwrap_or_else(|_| "go".into());
    let mut cmd = Command::new(&go);
    cmd.current_dir(&src)
        // -trimpath: no builder home directory in the binary, and Go's
        // build-cache keys do not depend on the (per-OUT_DIR) source path.
        // -buildvcs=false: the mirror sits under target/, usually inside this
        // checkout, and Go would otherwise stamp the checkout's HEAD into the
        // archive (different bytes per target dir, stale after the next commit)
        // or fail outright when `git` cannot read the repository.
        // -mod=readonly: stated, not left to the default (command-line flags
        // beat GOFLAGS, so a GOFLAGS=-mod=mod cannot make the build rewrite
        // go.mod or go.sum).
        .args([
            "build",
            "-trimpath",
            "-buildvcs=false",
            "-mod=readonly",
            "-buildmode=c-archive",
            "-o",
        ])
        .arg(&archive)
        // A stray go.work in a parent directory must not redirect modules.
        .env("GOWORK", "off")
        .env("CGO_ENABLED", "1");
    // Go puts its scratch files under /tmp by default, which is often a RAM
    // disk too small for this link ("no space left on device"). Keep them in
    // OUT_DIR instead. Both variables are needed: GOTMPDIR moves `go build`'s
    // work directory, while the linker makes its own under TMPDIR. A value set
    // by the caller wins.
    let go_tmp = out_dir.join("go-tmp");
    fs::create_dir_all(&go_tmp).expect("create the Go build scratch directory");
    for var in ["GOTMPDIR", "TMPDIR"] {
        if env::var_os(var).is_none() {
            cmd.env(var, &go_tmp);
        }
    }
    if !web_embed {
        cmd.args(["-tags", "noweb"]);
    }
    cmd.arg(".");

    let output = cmd.output().unwrap_or_else(|e| {
        panic!("Failed to run `{go}` to build ghostbridge. Is Go installed? ({e})")
    });
    if !output.status.success() {
        panic!(
            "ghostbridge `go build` failed (web-embed: {web_embed}):\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Link against the generated archive. These directives propagate to
    // whatever links this crate, so `ghostframe-lib` and any future client
    // binary pick them up transitively without repeating them.
    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=ghostbridge");

    // Go c-archive pulls in the Go runtime, which needs pthread and libm.
    println!("cargo:rustc-link-lib=pthread");
    println!("cargo:rustc-link-lib=m");

    // The environment the Go toolchain reads. A change to any of these
    // changes the archive, and cargo would otherwise not rebuild it.
    for v in [
        "GO",
        "GOFLAGS",
        "GOTOOLCHAIN",
        "GOPROXY",
        "GONOSUMDB",
        "GOPRIVATE",
        "GOARCH",
        "GOOS",
        "GOAMD64",
        "GOARM64",
        "GOEXPERIMENT",
        "GOROOT",
        "GOENV",
        "GOFIPS140",
        "CC",
        "CXX",
        "AR",
        "CGO_CFLAGS",
        "CGO_CPPFLAGS",
        "CGO_CXXFLAGS",
        "CGO_LDFLAGS",
        "GOPATH",
        "GOMODCACHE",
    ] {
        println!("cargo:rerun-if-env-changed={v}");
    }

    // Rerun when a ghostbridge input changes. The directory itself must not
    // be watched: cargo scans it recursively, and a manual `make sync-dist`
    // or `make archive` writes dist/ and libghostbridge.* into it, which
    // would make the script look perpetually stale. So list the inputs:
    // every top-level entry except those. Tradeoff: a brand-new top-level
    // file is only noticed once some already-watched file changes (or the
    // build script itself does).
    let entries = fs::read_dir(&ghostbridge_dir).expect("read ghostbridge/");
    for entry in entries {
        let path = entry.expect("read ghostbridge/ entry").path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name == "dist" || name.starts_with("libghostbridge.") {
            continue;
        }
        println!("cargo:rerun-if-changed={}", path.display());
    }

    // The SPA tree lives outside ghostbridge/. Without this rerun-if-changed,
    // edits to the web client won't trigger a re-link. Only meaningful when
    // the SPA is actually embedded -- a noweb archive does not contain it, so
    // watching it would just re-link the native client whenever the web
    // client is rebuilt.
    if web_embed {
        println!("cargo:rerun-if-changed={}", web_dist.display());
    }
}

/// Mirrors the Go module in `from` into `to`: `*.go` (not `*_test.go`),
/// `go.mod` and `go.sum`, and nothing else. Files already identical are not
/// rewritten, and files a previous build left that no longer exist upstream
/// are removed. `dist/` is the SPA's slot and is left alone here.
fn mirror_go_sources(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("create the ghostbridge source mirror");
    let mut wanted = BTreeSet::new();
    for entry in fs::read_dir(from).expect("read ghostbridge/") {
        let entry = entry.expect("read ghostbridge/ entry");
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if path.is_dir() {
            // dist/ is the manual `make sync-dist` copy; testdata/ and
            // dot-directories (editor state) are never compiled by Go.
            // Anything else would be a Go sub-package, which this mirror does
            // not carry.
            assert!(
                name == "dist" || name == "testdata" || name.starts_with('.'),
                "ghostbridge/{name}/ is a directory: build.rs mirrors only the top-level \
                 package; extend mirror_go_sources before adding a sub-package"
            );
            continue;
        }
        // cgo and assembly inputs next to the Go files would be silently left
        // out of the mirror and surface as an opaque link error.
        const NOT_MIRRORED: [&str; 10] = [
            ".c", ".h", ".cc", ".cpp", ".cxx", ".hh", ".hpp", ".m", ".s", ".syso",
        ];
        // (libghostbridge.{a,h} are a manual `make archive`'s output.)
        assert!(
            name.starts_with("libghostbridge.")
                || !NOT_MIRRORED
                    .iter()
                    .any(|ext| name.to_lowercase().ends_with(ext)),
            "ghostbridge/{name} is a C or assembly input: build.rs mirrors only .go, \
             go.mod and go.sum; extend mirror_go_sources to carry it"
        );
        let is_source = (name.ends_with(".go") && !name.ends_with("_test.go"))
            || name == "go.mod"
            || name == "go.sum";
        if is_source {
            copy_if_changed(&path, &to.join(&name)).expect("mirror a ghostbridge source");
            wanted.insert(name);
        }
    }
    assert!(
        wanted.contains("go.mod") && wanted.contains("go.sum"),
        "ghostbridge/go.mod or go.sum is missing"
    );
    for entry in fs::read_dir(to).expect("read the source mirror") {
        let entry = entry.expect("read mirror entry");
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if path.is_file() && !wanted.contains(&name) && !name.starts_with("libghostbridge.") {
            fs::remove_file(path).expect("remove a stale mirrored file");
        }
    }
}

/// Makes `to` an exact copy of the tree `from` (content-compared, so unchanged
/// files keep their mtime; stale files and directories are deleted).
fn sync_dir(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    let mut wanted = BTreeSet::new();
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        let (src, dst) = (entry.path(), to.join(&name));
        if entry.file_type()?.is_dir() {
            if dst.is_file() {
                fs::remove_file(&dst)?;
            }
            sync_dir(&src, &dst)?;
        } else {
            if dst.is_dir() {
                fs::remove_dir_all(&dst)?;
            }
            copy_if_changed(&src, &dst)?;
        }
        wanted.insert(name);
    }
    for entry in fs::read_dir(to)? {
        let entry = entry?;
        if !wanted.contains(&entry.file_name()) {
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(entry.path())?;
            } else {
                fs::remove_file(entry.path())?;
            }
        }
    }
    Ok(())
}

fn copy_if_changed(from: &Path, to: &Path) -> io::Result<()> {
    let new = fs::read(from)?;
    if fs::read(to).map(|old| old == new).unwrap_or(false) {
        return Ok(());
    }
    fs::write(to, new)
}
