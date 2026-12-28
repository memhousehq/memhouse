// SPDX-License-Identifier: LicenseRef-MemHouse-Commercial
//! On macOS, ONNX Runtime needs clang's runtime builtins at link time, and link args reach only
//! the package that sets them: the same build script as `crates/memhouse-cli/build.rs`, which says
//! more, for the `memhouse-ee` binary and this package's tests.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let Ok(out) = std::process::Command::new("clang").arg("--print-runtime-dir").output() else { return };
    let lib = std::path::Path::new(String::from_utf8_lossy(&out.stdout).trim()).join("libclang_rt.osx.a");
    if lib.exists() {
        println!("cargo:rustc-link-arg={}", lib.display());
    }
}
