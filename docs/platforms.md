# Systems

| System | State |
| --- | --- |
| Linux on x86-64 | Works |
| Windows on x86-64, Microsoft's ABI | Passes the same tests [in Wine](#testing-for-windows). Nobody has run it on real Windows |
| macOS, or 64-bit Arm as a host | [Not started](decisions.md) |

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

## Testing for Windows

```
export DRAGOON_MSVC=...                # a folder with Microsoft's C runtime and Windows SDK
python3 tools/windows.py test          # the same tests, built here and run in Wine
python3 tools/mutants.py --windows     # deliberate bugs in the code that only Windows runs
```

`tools/windows.py` says what else it needs. On Windows itself, `cargo test` is enough. One test compiles a C program, and
runs only on Linux.
