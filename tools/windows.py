#!/usr/bin/env python3
"""Runs cargo for Windows on Linux: LLVM links the programs, and Wine runs them.

usage: windows.py test|clippy|build|run [ARGUMENT...]    as after `cargo`

It needs clang-cl and lld-link, Wine, `rustup target add x86_64-pc-windows-msvc`, and in DRAGOON_MSVC a folder with
Microsoft's C runtime and Windows SDK: `VC/Tools/MSVC` and `Windows Kits/10`, as lld-link's /winsysroot wants them. Their
license is Microsoft's.
"""
import json, os, pathlib, subprocess, sys

ROOT = pathlib.Path(__file__).resolve().parents[1]
WORK = ROOT / "build/windows"
TARGET = "x86_64-pc-windows-msvc"


def folder(path, name):
    """A folder of an overlay, in which upper and lower case are the same."""
    inside = [folder(e.path, e.name) if e.is_dir() else {"type": "file", "name": e.name, "external-contents": e.path}
              for e in os.scandir(path)]
    return {"type": "directory", "name": name, "contents": inside}


def environment():
    """What cargo and Wine need."""
    msvc = os.environ.get("DRAGOON_MSVC")
    if not msvc:
        sys.exit("DRAGOON_MSVC must say where Microsoft's libraries are")
    WORK.mkdir(parents=True, exist_ok=True)
    overlay = WORK / "overlay.yaml"
    text = json.dumps({"version": 0, "case-sensitive": "false", "roots": [folder(msvc, str(pathlib.Path(msvc).resolve()))]})
    if not overlay.exists() or overlay.read_text() != text:
        overlay.write_text(text)
    name = TARGET.upper().replace("-", "_")
    link = [f"/winsysroot:{pathlib.Path(msvc).resolve()}", f"/vfsoverlay:{overlay}", "/ignore:4099"]
    environment = os.environ | {
        "CARGO_BUILD_TARGET": TARGET,
        "CARGO_TARGET_DIR": str(WORK / "target"),
        f"CARGO_TARGET_{name}_LINKER": "lld-link",
        f"CARGO_TARGET_{name}_RUNNER": "wine",
        # The C runtime is part of the program, so nobody has to install it.
        f"CARGO_TARGET_{name}_RUSTFLAGS": " ".join(["-Ctarget-feature=+crt-static", *(f"-Clink-arg={x}" for x in link)]),
        # Wine keeps its files here, and shows nothing.
        "WINEPREFIX": str(WORK / "prefix"), "WINEDEBUG": "-all", "WINEDLLOVERRIDES": "mscoree,mshtml=", "DISPLAY": "", "WAYLAND_DISPLAY": "",
    }
    if not (WORK / "prefix").exists():
        subprocess.run(["wineboot", "--init"], env=environment, check=True, capture_output=True)
    return environment


if __name__ == "__main__":
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    sys.exit(subprocess.run(["cargo", *sys.argv[1:]], cwd=ROOT, env=environment()).returncode)
