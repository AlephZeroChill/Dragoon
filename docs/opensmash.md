# Dragoon in place of a static recompiler

[OpenSmash-Ultimate](https://github.com/OpenSmash-Ultimate/OpenSmash-Ultimate) runs a Switch game on PCs. It is not an
emulator: it turns the game's ARM64 code into C, compiles that for hours, and links it with a native runtime. Can Dragoon take
the place of all that? **Yes, for a made-up game of real ARM64 code. The real game has not been run.** It has to come from the
player's own console, and none was at hand.

The fork, OpenSmash-Dragoon, builds in seconds, because only the runtime is compiled. Its test game prints the same 53 lines
as when OpenSmash recompiles it: C++ exceptions, `longjmp`, threads, fibers, a module loaded later, plugins' hooks, Lua and
eleven small programs.

## Speed

Milliseconds, the mean of 10 runs of each in turns, on a modern x86-64 CPU. The recompiled code is C from OpenSmash's
translator, compiled by Clang.

| | Dragoon | Recompiled | |
| --- | --- | --- | --- |
| Matrices | **1.06** (1.01 to 1.34) | 1.75 (1.57 to 2.27) | 0.61 |
| Skinning | **3.21** (3.08 to 3.41) | 5.23 (4.80 to 6.96) | 0.61 |
| Bouncing balls | **7.11** (6.76 to 8.44) | 8.50 (7.91 to 11.23) | 0.84 |
| 400 fibers | 13.33 (11.73 to 17.18) | 14.37 (11.78 to 17.53) | 0.93 |
| Linked list | 5.58 (5.39 to 5.89) | 5.95 (5.40 to 7.67) | 0.94 |
| Fixed-point mixing | 5.29 (5.15 to 5.51) | 5.55 (5.23 to 7.17) | 0.95 |
| CRC-32 | **12.57** (12.49 to 12.69) | 13.06 (12.85 to 13.72) | 0.96 |
| Unpacking | 12.35 (12.14 to 12.74) | 11.33 (10.22 to 15.31) | 1.09 |
| Lua | 46.31 (44.80 to 48.75) | **41.22** (39.83 to 42.89) | 1.12 |
| Display list | 3.48 (3.03 to 4.29) | 2.97 (2.77 to 3.92) | 1.17 |
| Sorting | 8.89 (8.66 to 9.20) | 7.09 (6.39 to 9.28) | 1.25 |
| A small interpreter | 3.68 (3.56 to 3.85) | **2.13** (1.91 to 2.83) | 1.73 |
| Copying | 6.02 (5.52 to 6.83) | **3.11** (3.02 to 3.33) | 1.93 |

Bold where the ranges do not touch. So a JIT is close to an optimizing C compiler here, ahead with floating-point numbers and
behind with short loops that copy and with jump tables. Nobody has looked into those two yet.

## How it fits

- **The runtime's registers are the guest state,** in the runtime's own order. Dragoon is only told where each one is.
- **Memory is the host's own.** Guest addresses are host addresses, so accesses need no checks.
- **Native functions** are hooks. Compiled code comes out for most of them, and calls ten small ones such as `memcpy`
  itself. A native function that calls the guest runs the engine again, inside its own call.
- **C++ exceptions go through both worlds.** The guest's unwinder only sees the guest's stack. When it goes to a frame
  further out than a native function, the runtime throws a C++ exception of its own up to the run that has the frame.
- **All functions are compiled when the program starts,** in the background, first those the last run used.

## What it needed from Dragoon

The IR and the backend had to learn 64-bit Arm code first: 128-bit vectors, exclusives and memory order. That was the large
part, and [Arm code](arm64.md) has the details. The engine from [Cemu](cemu.md) then needed little:

- **A list of what was compiled** (`dragoon_regions`), for the next start.
- **Background threads that take neighbors together.** They had done 2.7 times the work.
- **Regions that get smaller** when they keep being out of date before they are ready. When the fork dropped all code every
  millisecond, as a test, the game stood still.

## Not known

- Whether the real game starts, and how fast it is. Large games [behave unlike small programs](cemu.md#large-games-are-about-the-size-of-code).
- Whether real plugins work, and rollback. The state is in one structure per thread, as for the recompiled code, but nobody
  has tried to go back.
