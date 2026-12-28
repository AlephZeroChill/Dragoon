# Systems

| System | State |
| --- | --- |
| Linux on x86-64 | Works |
| Windows on x86-64, Microsoft's ABI | Passes the same tests [in Wine](#testing-for-windows). Nobody has run it on real Windows |
| macOS on Apple Silicon (AArch64) | Runtime, W^X (`MAP_JIT`), I-cache, `SIGSEGV`/`SIGBUS`, and [`dragoon-a64`](a64.md) implemented and cross-compile-checked only; not run on real hardware |
| Linux on AArch64 | Passes the test suite [in QEMU](#testing-for-aarch64) (see the note there on `several_cores*`). Not run on real hardware |
| Windows on AArch64 | Runtime, `FlushInstructionCache`, stack probing, VEH, and [`dragoon-a64`](a64.md) implemented and cross-compile-checked only; not run on real hardware |

The API and the compiled guest code are the same on both. These things differ, and `cfg!(windows)` marks nearly all of them.

## Calls

- **Compiled code has one convention everywhere,** Linux's: `Enter`, and the functions of Dragoon's own that compiled code
  calls, are `extern "sysv64"`. So there is one stack frame, and there are no registers to save for Windows alone.
- **The emulator's functions are ordinary C functions of the system:** handlers, helpers and hooks. For a helper the backend
  moves the six arguments to where Windows wants them.
- **Nothing may unwind through compiled code** on either system. On Windows it has no unwind tables either, so a debugger
  cannot look past it.

## Memory

- **Windows counts memory that could be touched,** Linux only what has been. `os::Sparse` is for the large tables of which
  little is used, such as 8 GiB for the links of all PowerPC code. On Windows, the first access to a block of 64 KiB
  faults, and a handler gives it memory. Windows itself does not do that when the kernel writes there, so such memory is
  not for reading files into.
- **Memory for code** gets its pages when a compiler takes its piece, not all at the start.
- **Large pages** for code are only used on Linux. Windows gives them only to users with a special right.
- **The stack grows page by page** on Windows, and an access further down is an error. So code that moves the stack by more
  than a page touches every page on the way. Wine has the whole stack from the start, so no test here would notice
  if that were wrong.

## Faults

`faults::catch` uses a signal handler on Linux, and a vectored exception handler on Windows. On both it passes on what is not
Dragoon's. A vectored handler of the emulator's that comes first must do the same, for the sparse tables as well.

## Allocation

The C library brings its own allocator for Windows (`crates/dragoon-capi/src/heaps.rs`): 32 heaps, and a thread always
allocates from the same one. The process's one heap makes threads wait for each other. In Wine, a dozen of them that
compiled a game took 135 seconds of thread time together, and 42 with their own heaps (three runs each: 133 to 136, and 41 to
42). Windows' own heap may do better, which nobody has measured. A Rust program that uses the engine chooses its allocator
itself.

## Threads

The engine's threads start with the priority of the thread that made the engine on Linux, but not on Windows. `begin` in the
options lets the emulator set what it wants, on both.

## AArch64 hosts

See [`docs/a64.md`](a64.md) for the native AArch64 backend (`dragoon-a64`), register convention (`x18` is reserved on every OS), ARMv8.0-A baseline with optional `FEAT_LSE` detection, 128 MiB jump-slot fallback, W^X (`MAP_JIT` on Apple Silicon), and instruction-cache maintenance.

On Linux, it takes pages to have 4 KiB. Some AArch64 kernels use 16 or 64 KiB, and there, changing the rights of memory that does not start at such a page fails with a panic.

## Testing for AArch64

```
python3 tools/aarch64.py test                    # built for aarch64-unknown-linux-gnu and run in QEMU
QEMU_AARCH64_FLAGS="-cpu cortex-a53" python3 tools/aarch64.py test -p dragoon-a64 --test random cas_llsc_and_lse
python3 tools/mutants.py --aarch64               # deliberate bugs in AArch64 backend and runtime code
```

`tools/aarch64.py` documents the environment variables (`DRAGOON_AARCH64_CC`, `DRAGOON_AARCH64_AR`, `DRAGOON_AARCH64_SYSROOT`, `QEMU_AARCH64`, `QEMU_AARCH64_FLAGS`). On an AArch64 Linux machine, `cargo test` is enough. Under QEMU user-mode emulation, the two `dragoon-ppc` `engine` stress tests `several_cores` and `several_cores_that_do_not_count` can time out because their mutator thread sleeps 0–100 µs of host wall time between `engine.flush()`/`invalidate()` calls while four emulated cores each execute 10M loop iterations (they remain unmodified for real hardware; both pass under QEMU in a few seconds with a 5 ms flush sleep).

## Testing for Windows

```
export DRAGOON_MSVC=...                # a folder with Microsoft's C runtime and Windows SDK
python3 tools/windows.py test          # the same tests, built here and run in Wine
python3 tools/mutants.py --windows     # deliberate bugs in the code that only Windows runs
```

`tools/windows.py` says what else it needs. On Windows itself, `cargo test` is enough. One test compiles a C program, and
runs only on Linux.
