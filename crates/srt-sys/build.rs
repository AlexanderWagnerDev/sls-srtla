// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! Build script for `srt-sys`.
//!
//! Two modes:
//! * `vendored` (default): choose a C++ compiler and run CMake over
//!   `third_party/srt`. Patches from `srt-patches/series` are applied to a copy
//!   in `OUT_DIR` so the vendor tree stays pristine.
//! * `system-libsrt`: find libsrt through pkg-config.
//!
//! Both modes then validate the ABI without running any target binary: the
//! field lists in `abi/ffi_fields.rs` (the same ones that define the Rust
//! types) are expanded into C mirror structs, and the C compiler asserts that
//! every mirror field has the same offset and size as the real `srt.h` struct.
//! Because both sides are compiled by the same C compiler, the check holds for
//! any architecture, word size, endianness, libc and ABI - native, emulated or
//! cross-compiled. A fork with extra socket options (`SRTO_SRTLA = 120`) is
//! rejected by `srt`/`server` at runtime; the version value is part of the
//! compile-time check.
//!
//! Every failure path is a hard error with an actionable message: a build that
//! silently links the wrong libsrt is worse than a build that refuses to start.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const SRT_VERSION_VALUE: u32 = 0x0105_07;

// The field lists shared with `src/lib.rs`.
include!("abi/ffi_fields.rs");

/// One ABI struct as declared by the shared field list.
struct AbiStruct {
    /// `struct` or `typedef`, matching the C declaration in `srt.h`.
    kind: &'static str,
    name: &'static str,
    fields: &'static [(&'static str, &'static str)],
}

/// Expand a field list into data that the C generator can read.
macro_rules! collect_abi_struct {
    ($(#[$meta:meta])* $kind:ident $name:ident { $($field:ident: $ty:ty),* $(,)? }) => {
        AbiStruct {
            kind: stringify!($kind),
            name: stringify!($name),
            fields: &[ $( (stringify!($field), stringify!($ty)) ),* ],
        }
    };
}

const ABI_STRUCTS: &[AbiStruct] = &[
    cbyteperfmon_fields!(collect_abi_struct),
    srt_msgctrl_fields!(collect_abi_struct),
    srt_epoll_event_fields!(collect_abi_struct),
];

fn main() {
    println!("cargo:rerun-if-changed=abi/ffi_fields.rs");
    println!("cargo:rerun-if-changed=../../srt-patches/series");
    println!("cargo:rerun-if-env-changed=SRT_SYS_FORCE_SYSTEM");
    println!("cargo:rerun-if-env-changed=SRT_SYS_CMAKE_ARGS");
    println!("cargo:rustc-check-cfg=cfg(srt_vendored)");

    let vendored = env::var_os("CARGO_FEATURE_VENDORED").is_some();
    let system = env::var_os("CARGO_FEATURE_SYSTEM_LIBSRT").is_some();

    match (vendored, system) {
        (true, true) => panic!(
            "srt-sys: features `vendored` and `system-libsrt` are mutually exclusive; \
             pick one (default is `vendored`)"
        ),
        (false, false) => panic!("srt-sys: one of `vendored` or `system-libsrt` must be enabled"),
        (false, true) => build_system(),
        (true, false) => build_vendored(),
    }
}

#[cfg(feature = "vendored")]
fn manifest_dir() -> PathBuf {
    PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
}

#[cfg(feature = "vendored")]
fn workspace_root() -> PathBuf {
    // crates/srt-sys -> crates -> <root>
    manifest_dir()
        .parent()
        .and_then(Path::parent)
        .expect("crates/srt-sys has a grandparent")
        .to_path_buf()
}

/// Pick a C++ compiler that can build libsrt. On MSVC the toolchain must come
/// from a developer prompt; CMake finds it through the environment.
#[cfg(feature = "vendored")]
fn require_cxx(what: &str) {
    let candidates: &[(&str, &[&str])] = &[
        ("c++", &["--version"]),
        ("g++", &["--version"]),
        ("clang++", &["--version"]),
    ];
    let found = candidates.iter().any(|(program, args)| {
        Command::new(program)
            .args(*args)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    });
    if !found && env::var_os("CXX").is_none() && !cfg!(target_env = "msvc") {
        panic!(
            "srt-sys: no C++ compiler found for {what}. Install g++/clang++ or set CXX. \
             libsrt is C++; a pure Rust build is not possible (ADR-0002)."
        );
    }
}

#[cfg(feature = "vendored")]
fn apply_patches(src: &Path, dst: &Path) {
    let series = workspace_root().join("srt-patches").join("series");
    let Ok(text) = fs::read_to_string(&series) else {
        return;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let patch = workspace_root().join("srt-patches").join(line);
        println!("cargo:rerun-if-changed={}", patch.display());
        let status = Command::new("git")
            .arg("apply")
            .arg("--check")
            .arg(&patch)
            .current_dir(dst)
            .status()
            .expect("git is required to apply srt-patches");
        assert!(
            status.success(),
            "srt-patches: {} does not apply cleanly",
            line
        );
        let status = Command::new("git")
            .arg("apply")
            .arg(&patch)
            .current_dir(dst)
            .status()
            .expect("git is required to apply srt-patches");
        assert!(status.success(), "srt-patches: failed to apply {}", line);
    }
    let _ = src;
}

#[cfg(feature = "vendored")]
fn build_vendored() {
    println!("cargo:rustc-cfg=srt_vendored");
    require_cxx("the vendored build");

    let root = workspace_root();
    let src = root.join("third_party").join("srt");
    assert!(
        src.join("CMakeLists.txt").is_file(),
        "srt-sys: vendored libsrt missing at {}. The tree is part of the repository \
         (third_party/srt); check the checkout.",
        src.display()
    );
    assert!(
        src.join("srtcore").join("srt.h").is_file(),
        "srt-sys: {}/srtcore/srt.h missing; the vendor tree is incomplete",
        src.display()
    );

    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let dst = out.join("srt-src");
    if !dst.join("srtcore").join("srt.h").is_file() {
        copy_tree(&src, &dst).expect("copy vendored libsrt into OUT_DIR");
        // Generated by CMake, but the header includes it. Write a placeholder so
        // the ABI check and any editor work before the first CMake run.
        let version_h = dst.join("srtcore").join("version.h");
        if !version_h.exists() {
            fs::write(&version_h, "#pragma once\n#define SRT_VERSION_MAJOR 1\n#define SRT_VERSION_MINOR 5\n#define SRT_VERSION_PATCH 7\n#define SRT_VERSION_STRING \"1.5.7\"\n")
                .expect("write version.h placeholder");
        }
    }
    apply_patches(&src, &dst);

    let mut cfg = cmake::Config::new(&dst);
    cfg.define("ENABLE_APPS", "OFF")
        .define("ENABLE_EXAMPLES", "OFF")
        .define("ENABLE_TESTING", "OFF")
        .define("ENABLE_UNITTESTS", "OFF")
        .define("ENABLE_SHARED", "OFF")
        .define("ENABLE_STATIC", "ON")
        .define("ENABLE_ENCRYPTION", "ON")
        .define("USE_ENCLIB", "openssl-evp")
        .define("ENABLE_BONDING", "OFF")
        .define("ENABLE_LOGGING", "ON")
        .define("ENABLE_HEAVY_LOGGING", "OFF")
        .define("CMAKE_POSITION_INDEPENDENT_CODE", "ON")
        .define("CMAKE_CXX_STANDARD", "11")
        .define("ENABLE_CXX11", "ON")
        // Debug/profile builds of the *Rust* code should not drag a debug libsrt.
        .profile(if env::var("PROFILE").as_deref() == Ok("release") {
            "Release"
        } else {
            "RelWithDebInfo"
        });
    if let Ok(extra) = env::var("SRT_SYS_CMAKE_ARGS") {
        for arg in extra.split_whitespace() {
            if let Some((k, v)) = arg.split_once('=') {
                cfg.define(k.trim_start_matches("-D"), v);
            }
        }
    }

    let dst_out = cfg.build();
    println!(
        "cargo:rustc-link-search=native={}",
        dst_out.join("lib").display()
    );
    println!("cargo:rustc-link-lib=static=srt");
    link_cxx_runtime();
    link_openssl();
    // Probe the *installed* headers: CMake generates version.h during the build,
    // so the source tree alone is not a complete include set.
    let installed_include = dst_out.join("include").join("srt");
    assert!(
        installed_include.join("srt.h").is_file(),
        "srt-sys: CMake install produced no headers at {}",
        installed_include.display()
    );
    check_abi(&installed_include, "vendored");
}

#[cfg(not(feature = "vendored"))]
fn build_vendored() {
    unreachable!("build_vendored is only called with the vendored feature");
}

#[cfg(feature = "vendored")]
fn link_cxx_runtime() {
    // libsrt is C++; the final link needs the C++ runtime. rustc does not add
    // it for a `links = "srt"` crate, so name it per target. Both `stdc++` and
    // `c++` are found by the linker's default search path whenever a C++
    // compiler exists, which the vendored build already requires.
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    match target_os.as_str() {
        "macos" | "ios" | "tvos" | "watchos" => println!("cargo:rustc-link-lib=c++"),
        // glibc, musl, android and the BSDs all ship libstdc++ with g++.
        _ => println!("cargo:rustc-link-lib=stdc++"),
    }
    // 32-bit ARM without the ldrexd instruction (armv6 and older) cannot do
    // 64-bit atomics inline: g++ lowers libsrt's `std::atomic<int64_t>` to
    // libatomic calls (`__atomic_load_8`, `__atomic_store_8`) that the final
    // link must resolve. armv7 links without it, but -latomic is harmless.
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let target_pointer_width = env::var("CARGO_CFG_TARGET_POINTER_WIDTH").unwrap_or_default();
    if target_arch == "arm" && target_pointer_width == "32" && target_os == "linux" {
        println!("cargo:rustc-link-lib=atomic");
    }
}

#[cfg(feature = "vendored")]
fn link_openssl() {
    // libsrt with USE_ENCLIB=openssl-evp calls OpenSSL's EVP API directly, so the
    // final link needs libcrypto/libssl even though no Rust code calls OpenSSL.
    // The plan allows this: `deny.toml` bans `openssl-sys` (a Rust dependency on
    // OpenSSL) but libsrt's own native dependency is MPL-compatible and expected.
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if std::env::var_os("SRT_SYS_NO_OPENSSL").is_some() {
        return;
    }
    match target_os.as_str() {
        "macos" | "ios" => {
            // Homebrew or the system provider; both expose libcrypto.
            if let Ok(out) = Command::new("brew")
                .arg("--prefix")
                .arg("openssl@3")
                .output()
                && out.status.success()
            {
                let prefix = String::from_utf8_lossy(&out.stdout).trim().to_string();
                println!("cargo:rustc-link-search=native={prefix}/lib");
            }
            println!("cargo:rustc-link-lib=crypto");
        }
        _ => {
            println!("cargo:rustc-link-lib=crypto");
            println!("cargo:rustc-link-lib=ssl");
        }
    }
}

#[cfg(feature = "vendored")]
fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_tree(&entry.path(), &to)?;
        } else if ty.is_file() {
            fs::copy(entry.path(), &to)?;
        }
        // Symlinks in the vendor tree are irrelevant for the library build.
    }
    Ok(())
}

fn build_system() {
    println!("cargo:rustc-cfg=srt_system");

    #[cfg(feature = "system-libsrt")]
    let lib = pkg_config::Config::new()
        .atleast_version("1.5.0")
        .probe("srt")
        .unwrap_or_else(|e| {
            panic!(
                "srt-sys: pkg-config could not find libsrt >= 1.5.0 ({e}). \
                 Install libsrt-dev/libsrt-devel or build with the default `vendored` feature."
            )
        });

    #[cfg(not(feature = "system-libsrt"))]
    unreachable!("build_system is only called with the system-libsrt feature");

    #[cfg(feature = "system-libsrt")]
    {
        let include = lib
            .include_paths
            .iter()
            .find(|p| p.join("srt.h").is_file())
            .unwrap_or_else(|| {
                panic!(
                    "srt-sys: pkg-config reported include paths {:?} but none contains srt.h",
                    lib.include_paths
                )
            });
        check_abi(include, "system");
    }
}

/// Compile a generated C file in which a mirror of every ABI struct (built
/// from the same field list as the Rust types) is compared field by field with
/// the real `srt.h` declarations. Also pins the libsrt version.
///
/// Nothing is executed: the comparison is a set of compile-time assertions, so
/// it works for native, emulated (QEMU) and cross builds alike, and for any
/// word size, endianness or libc.
fn check_abi(include: &Path, what: &str) {
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let src = write_abi_check(&out);
    println!("cargo:rerun-if-changed={}", src.display());

    let (cc, flags) = c_compiler();
    let obj = out.join(format!("abi-check-{what}.o"));
    let mut cmd = Command::new(&cc);
    cmd.args(&flags)
        .arg("-I")
        .arg(include)
        .arg("-c")
        .arg(&src)
        .arg("-o")
        .arg(&obj);
    let status = cmd
        .status()
        .unwrap_or_else(|e| panic!("srt-sys: cannot run C compiler `{cc}` for the ABI check: {e}"));
    assert!(
        status.success(),
        "srt-sys: the ABI check did not compile against {} with `{cc} {}`. \
         The headers and the Rust field list disagree, or the headers are unusable.",
        include.display(),
        flags.join(" ")
    );
}

/// The C compiler for the ABI check, following the usual cross-compilation
/// variables: `CC_<target>`, `TARGET_CC`, `CC`, `cc`. Words after the program in
/// `CC` and `CFLAGS[_<target>]` are passed through.
fn c_compiler() -> (String, Vec<String>) {
    let target = env::var("TARGET").unwrap_or_default();
    let target_key = target.replace('-', "_");
    let cc_key = format!("CC_{target_key}");
    let cflags_key = format!("CFLAGS_{target_key}");
    for key in [
        cc_key.as_str(),
        "TARGET_CC",
        "CC",
        cflags_key.as_str(),
        "CFLAGS",
    ] {
        println!("cargo:rerun-if-env-changed={key}");
    }

    let mut words = env_words(&cc_key)
        .or_else(|| env_words("TARGET_CC"))
        .or_else(|| env_words("CC"))
        .unwrap_or_else(|| vec!["cc".to_string()]);
    let mut flags = env_words(&cflags_key)
        .or_else(|| env_words("CFLAGS"))
        .unwrap_or_default();
    let program = words.remove(0);
    words.append(&mut flags);
    (program, words)
}

fn env_words(key: &str) -> Option<Vec<String>> {
    env::var(key)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|v| v.split_whitespace().map(str::to_owned).collect())
}

/// Generate the C ABI check and return its path.
fn write_abi_check(out: &Path) -> PathBuf {
    let mut c = String::new();
    c.push_str("/* Generated by srt-sys/build.rs. Do not edit. */\n");
    c.push_str("#include <stddef.h>\n#include <stdint.h>\n#include \"srt.h\"\n\n");
    // C89-compatible static assertion: a negative array size is a compile error
    // whose message is the typedef name, which encodes the failing fact.
    c.push_str("#define SRT_ABI_CAT_(a, b) a##b\n");
    c.push_str("#define SRT_ABI_CAT(a, b) SRT_ABI_CAT_(a, b)\n");
    c.push_str(
        "#define SRT_ABI_ASSERT(cond, tag) \\\n    typedef char SRT_ABI_CAT(srt_abi_assert_, tag)[(cond) ? 1 : -1]\n\n",
    );

    c.push_str(&format!(
        "SRT_ABI_ASSERT(SRT_VERSION_VALUE == {SRT_VERSION_VALUE:#x}, libsrt_version);\n"
    ));
    c.push_str("/* The Rust bindings represent every SRT enum as c_int. */\n");
    c.push_str("SRT_ABI_ASSERT(sizeof(SRT_SOCKSTATUS) == sizeof(int), SRT_SOCKSTATUS_is_int);\n");
    c.push_str("SRT_ABI_ASSERT(sizeof(SRT_SOCKOPT) == sizeof(int), SRT_SOCKOPT_is_int);\n");
    c.push_str(
        "SRT_ABI_ASSERT(sizeof(enum SRT_KM_STATE) == sizeof(int), SRT_KM_STATE_is_int);\n\n",
    );

    for s in ABI_STRUCTS {
        let mirror = format!("{}_mirror", s.name);
        let is_typedef = s.kind == "typedef";
        if is_typedef {
            c.push_str("typedef struct {\n");
        } else {
            c.push_str(&format!("struct {mirror} {{\n"));
        }
        for (field, ty) in s.fields {
            c.push_str(&format!("    {} {};\n", c_type(ty), field));
        }
        if is_typedef {
            c.push_str(&format!("}} {mirror};\n"));
        } else {
            c.push_str("};\n");
        }

        let real = if is_typedef {
            s.name.to_string()
        } else {
            format!("struct {}", s.name)
        };
        let mirror_ty = if is_typedef {
            mirror.clone()
        } else {
            format!("struct {mirror}")
        };
        c.push_str(&format!(
            "SRT_ABI_ASSERT(sizeof({mirror_ty}) == sizeof({real}), {}_size);\n",
            s.name
        ));
        for (field, _) in s.fields {
            c.push_str(&format!(
                "SRT_ABI_ASSERT(offsetof({mirror_ty}, {field}) == offsetof({real}, {field}), \\\n    {}_{}_offset);\n",
                s.name, field
            ));
            c.push_str(&format!(
                "SRT_ABI_ASSERT(sizeof((({mirror_ty}*)0)->{field}) == sizeof((({real}*)0)->{field}), \\\n    {}_{}_field_size);\n",
                s.name, field
            ));
        }
        c.push('\n');
    }

    let path = out.join("abi-check.c");
    fs::write(&path, c).expect("write the generated ABI check");
    path
}

/// Map the Rust field type used in the field list to the C type the header
/// declares. A missing entry stops the build instead of guessing.
fn c_type(rust: &str) -> &'static str {
    let compact: String = rust.chars().filter(|c| !c.is_whitespace()).collect();
    match compact.as_str() {
        "i64" => "int64_t",
        "u64" => "uint64_t",
        "i32" | "SRTSOCKET" => "int32_t",
        "u32" => "uint32_t",
        "f64" => "double",
        "c_int" => "int",
        "usize" => "size_t",
        "*mutc_void" => "void*",
        other => panic!(
            "srt-sys: no C type for Rust field type `{other}`; add it to `c_type()` in build.rs"
        ),
    }
}
