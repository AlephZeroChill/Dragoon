#!/usr/bin/env python3
"""Runs cargo for AArch64 Linux on an x86-64 host: Clang cross-compiles and links, QEMU runs.

usage: aarch64.py test|clippy|build|check|run [ARGUMENT...]    as after `cargo`

It needs `rustup target add aarch64-unknown-linux-gnu`, and the rustup toolchain that has it first in PATH, a Clang
toolchain with LLD (DRAGOON_AARCH64_CC, default `clang`), an archiver (DRAGOON_AARCH64_AR, default `llvm-ar`), an AArch64
sysroot with glibc and libgcc (DRAGOON_AARCH64_SYSROOT, default `/usr/aarch64-linux-gnu`), and `qemu-aarch64`
(QEMU_AARCH64, default `qemu-aarch64`). Extra QEMU flags can be passed in QEMU_AARCH64_FLAGS (for example
`-cpu cortex-a53` to exercise the LL/SC fallback without FEAT_LSE).

A distribution without such a sysroot can take its own packages for AArch64 apart, for example on Fedora:
`dnf download --forcearch=aarch64 glibc glibc-devel gcc libgcc kernel-headers`, then `rpm2cpio X.rpm | cpio -idm` for each,
in an empty directory whose `lib` and `lib64` point to `usr/lib` and `usr/lib64`.
"""
import os, pathlib, shlex, subprocess, sys

ROOT = pathlib.Path(__file__).resolve().parents[1]
WORK = ROOT / "build/aarch64"
TARGET = "aarch64-unknown-linux-gnu"


def compiler(sysroot):
    """Clang for this target, as one command: neither rustc nor the build scripts would tell it the target and sysroot."""
    clang = os.environ.get("DRAGOON_AARCH64_CC", "clang")
    flags = [f"--target={TARGET}", "-fuse-ld=lld", "-Wno-unused-command-line-argument"]
    if pathlib.Path(sysroot).exists():
        flags.append(f"--sysroot={sysroot}")
    WORK.mkdir(parents=True, exist_ok=True)
    # Build scripts want to see from its name that it is Clang.
    path, text = WORK / "clang", f'#!/bin/sh\nexec {shlex.join([clang, *flags])} "$@"\n'
    # Cargo builds everything again if this changes.
    if not path.exists() or path.read_text() != text:
        path.write_text(text)
        path.chmod(0o755)
    return str(path)


def environment():
    """What cargo and QEMU need."""
    ar = os.environ.get("DRAGOON_AARCH64_AR", "llvm-ar")
    sysroot = os.environ.get("DRAGOON_AARCH64_SYSROOT", "/usr/aarch64-linux-gnu")
    qemu = os.environ.get("QEMU_AARCH64", "qemu-aarch64")
    extra = os.environ.get("QEMU_AARCH64_FLAGS", "")
    cc = compiler(sysroot)
    runner = [qemu] + shlex.split(extra)
    if pathlib.Path(sysroot).exists():
        runner += ["-L", sysroot]
    upper = TARGET.upper().replace("-", "_")
    under = TARGET.replace("-", "_")
    env = dict(os.environ)
    env.pop("DRAGOON_CC", None)
    return env | {
        "CARGO_BUILD_TARGET": TARGET,
        "CARGO_TARGET_DIR": str(WORK / "target"),
        f"CC_{under}": cc,
        f"AR_{under}": ar,
        f"CARGO_TARGET_{upper}_LINKER": cc,
        f"CARGO_TARGET_{upper}_RUNNER": " ".join(runner),
    }


if __name__ == "__main__":
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    sys.exit(subprocess.run(["cargo", *sys.argv[1:]], cwd=ROOT, env=environment()).returncode)
