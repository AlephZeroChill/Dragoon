//! Builds the C threaded interpreter runtime with Clang (`musttail` + `preserve_none`).

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();

    let c_dir = manifest_dir.join("c");
    let inc_dir = manifest_dir.join("include");
    for file in ["c/interp.c", "c/cold.c", "c/ops.h", "c/fused.h", "include/dragoon_interp.h"] {
        println!("cargo:rerun-if-changed={}", manifest_dir.join(file).display());
    }
    let target = env::var("TARGET").ok();
    let target_env = target.as_deref().map(|t| t.replace('-', "_"));
    println!("cargo:rerun-if-env-changed=DRAGOON_CC");
    if let Some(ref te) = target_env {
        println!("cargo:rerun-if-env-changed=CC_{te}");
        println!("cargo:rerun-if-env-changed=AR_{te}");
        println!("cargo:rerun-if-env-changed=CFLAGS_{te}");
    }
    println!("cargo:rerun-if-env-changed=CC");
    println!("cargo:rerun-if-env-changed=AR");
    println!("cargo:rerun-if-env-changed=CFLAGS");
    println!("cargo:rerun-if-env-changed=DRAGOON_INTERP_PROFILE");

    let cc = env::var("DRAGOON_CC")
        .ok()
        .or_else(|| target_env.as_deref().and_then(|te| env::var(format!("CC_{te}")).ok()))
        .or_else(|| env::var("CC").ok())
        .filter(|c| c.contains("clang"))
        .unwrap_or_else(|| "clang".to_owned());

    let mut flags: Vec<String> = vec![
        "-O3".into(),
        "-std=c11".into(),
        "-Wall".into(),
        "-Wextra".into(),
        "-Wno-unused-parameter".into(),
        "-fno-math-errno".into(),
        "-fno-trapping-math".into(),
        "-fno-strict-aliasing".into(),
        "-I".into(),
        inc_dir.display().to_string(),
        "-I".into(),
        c_dir.display().to_string(),
    ];

    if target_arch == "x86_64" {
        flags.push("-march=x86-64-v3".into());
        if target_os != "windows" {
            flags.push("-fPIC".into());
        }
    } else if target_arch == "aarch64" && target_os != "windows" {
        flags.push("-fPIC".into());
    }

    if let Some(ref target) = target {
        // Only pass --target when cross-compiling (host != target).
        if env::var("HOST").ok().as_deref() != Some(target.as_str()) {
            flags.push(format!("--target={target}"));
        }
    }
    if env::var("DRAGOON_INTERP_PROFILE").is_ok() {
        flags.push("-DDRAGOON_INTERP_PROFILE=1".into());
    }
    if target_os == "windows" {
        flags.push("-D_CRT_SECURE_NO_WARNINGS".into());
    }
    if let Some(extra) =
        target_env.as_deref().and_then(|te| env::var(format!("CFLAGS_{te}")).ok()).or_else(|| env::var("CFLAGS").ok())
    {
        flags.extend(split_flags(&extra));
    }

    let is_msvc = target.as_deref().is_some_and(|t| t.ends_with("-msvc"));
    let obj_ext = if is_msvc { "obj" } else { "o" };
    let obj_interp = out_dir.join(format!("interp.{obj_ext}"));
    let obj_cold = out_dir.join(format!("cold.{obj_ext}"));
    compile(&cc, &flags, &c_dir.join("interp.c"), &obj_interp);
    compile(&cc, &flags, &c_dir.join("cold.c"), &obj_cold);

    let lib = out_dir.join(if is_msvc { "dragoon_interp_c.lib" } else { "libdragoon_interp_c.a" });
    let ar = target_env
        .as_deref()
        .and_then(|te| env::var(format!("AR_{te}")).ok())
        .or_else(|| env::var("AR").ok())
        .unwrap_or_else(|| if is_msvc { "llvm-ar".to_owned() } else { "ar".to_owned() });
    let ar_name = Path::new(&ar).file_stem().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
    let status = if ar_name == "lib" || ar_name == "llvm-lib" {
        Command::new(&ar).arg("/nologo").arg(format!("/OUT:{}", lib.display())).arg(&obj_interp).arg(&obj_cold).status()
    } else {
        Command::new(&ar).args(["crs"]).arg(&lib).arg(&obj_interp).arg(&obj_cold).status()
    }
    .unwrap_or_else(|e| panic!("failed to run {ar}: {e}"));
    assert!(status.success(), "{ar} failed building {}", lib.display());

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=dragoon_interp_c");
}

fn split_flags(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote = None;
    for ch in s.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn compile(cc: &str, flags: &[String], src: &Path, obj: &Path) {
    let status = Command::new(cc)
        .args(flags)
        .arg("-c")
        .arg(src)
        .arg("-o")
        .arg(obj)
        .status()
        .unwrap_or_else(|e| panic!("failed to run {cc} on {}: {e}", src.display()));
    assert!(status.success(), "{cc} failed compiling {}", src.display());
}
