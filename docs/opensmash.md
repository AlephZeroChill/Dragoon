# Dragoon in place of a static recompiler

[OpenSmash-Ultimate](https://github.com/OpenSmash-Ultimate/OpenSmash-Ultimate) runs a Switch game on PCs. It is not an
emulator: it turns the game's ARM64 code into C, compiles that for hours, and links it with a native runtime. Can Dragoon take
the place of all that? **Yes. The real game runs at a steady 60 frames a second,** from the menus through the fights to the
results. [The real game](#the-real-game) has the numbers.

The fork, OpenSmash-Dragoon, builds in seconds, because only the runtime is compiled. Its test game prints the same 53 lines
as when OpenSmash recompiles it: C++ exceptions, `longjmp`, threads, fibers, a module loaded later, plugins' hooks, Lua and
eleven small programs.

## The real game

Version 13.0.5 with all fighters, on a modern x86-64 PC. The shaders were prepared before.

| | |
| --- | --- |
| Compiled, nearly all of it ahead | 21 to 24 million instructions, about 210,000 regions |
| Machine code, and tables | 290 to 330 MB, and 190 to 220 MB |
| Compiling | about 40 s of processor time on 12 threads with low priority |
| Longest region | 37 to 60 ms, on a thread of its own |
| Frames of a fight that took over 25 ms, in four runs | 0, 1, 2 and 0 of 1,798; the longest took 42 ms |

One of the four was a first start, with no list from an earlier run. It had no slow frame in the fight.

- **Every fighter but the three Miis** played, on 24 stages, most of them with their Final Smash. Four matches in a row in one
  start work too.
- **The same fight, move for move.** With a fixed seed the log of the fight's state, about 4,035 lines, was the same whether
  code was compiled ahead or not, with all code dropped every 3 seconds, and with 200 MB for code instead of 1,536.
- **One fight stopped** with an error of the game's own, when the test forced one Final Smash into another. With the usual
  time between them the same fight went on to its end. The runtime's documentation knows this error.

### Against the recompiled game

**Both play the same fights.** Seven fights with a fixed seed, 26 fighters and seven stages, gave the same log to the last
line: 49,600 lines with each fighter's position, state, damage and random numbers.

**Dragoon is 13% slower,** which does not show at 60 frames a second on this computer. One fight without that limit, the mean
of 8 runs of each in turns:

| | Dragoon | Recompiled | |
| --- | --- | --- | --- |
| Frames a second | 219 (212 to 225) | **253** (243 to 259) | 0.87 |
| Processor time per frame | 14.3 ms (14.0 to 14.6) | **13.1 ms** (12.8 to 13.6) | 1.09 |
| Of that, the game's own threads | 7.5 ms (7.3 to 7.7) | **6.3 ms** (6.1 to 6.6) | 1.18 |
| Memory | 4.3 GB | **3.2 GB** | 1.36 |
| From the start to the fight | 12.8 s (12.1 to 13.4) | **9.4 s** (9.1 to 10.0) | 1.35 |
| Building the game | **seconds** | about 20 minutes | |

At normal speed, with 4 runs each, 2 frames of a fight took over 25 ms with Dragoon and 1 recompiled. The longest were 33
and 35 ms.

Half of the additional gigabyte is machine code and tables. Where the other half goes has not been looked into.

## Speed of small programs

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

The real game then showed four mistakes that no test had:

- **A wrong jump.** With all registers in use, writing a condition to memory overwrote the address of the next region. The
  game crashed after ten seconds.
- **Half the work done over and over.** Functions of many thousand instructions were compiled again for each side of each
  branch. [Taking the nearest code first](registers.md#how-large-should-regions-be) went from 54 to 21 million instructions,
  and from 976 to 294 MB of code.
- **A list that was slow to search.** Asking which region an address belongs to looked at all of them. The fork's status
  report did that for each thread, and the game stood still for seven seconds.
- **A list that was never written.** In the fork: closing the window ended the program before it noted what was compiled.

## Not known

- Whether real plugins work, and rollback. The state is in one structure per thread, as for the recompiled code, but nobody
  has tried to go back.
- How it sounds: all runs were silent. Nobody has played it by hand for long either.
