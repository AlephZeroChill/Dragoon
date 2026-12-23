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

**Dragoon is 4% slower,** which does not show at 60 frames a second on this computer. One fight without that limit, the mean of
4 runs of each in turns. Both have the same runtime with the [changes below](#what-made-it-faster), and all 20 runs in this
section gave the same log:

| | Dragoon | Recompiled | |
| --- | --- | --- | --- |
| Frames a second | 326 (322 to 334) | 340 (333 to 345) | 0.96 |
| Processor time per frame | 10.8 ms (10.7 to 10.9) | 10.6 ms (10.4 to 10.9) | 1.01 |
| Of that, the game's own threads | 5.2 ms (5.2 to 5.3) | **5.1 ms** (5.0 to 5.2) | 1.03 |
| Memory | 4.5 GB | **3.3 GB** | 1.39 |
| From the start to the fight | 10.8 s (10.6 to 11.3) | **8.6 s** (8.4 to 8.9) | 1.26 |
| Building the game | **seconds** | about 20 minutes | |

At normal speed, with 4 runs each of the version before, 2 frames of a fight took over 25 ms with Dragoon and 1 recompiled. The
longest were 33 and 35 ms.

Half of the additional gigabyte is machine code and tables. Where the other half goes has not been looked into.

### What made it faster

The first version had 205 frames a second (195 to 212) in the same set of runs, so this one is **1.6 times as fast**. Most of
that is not about compiled code:

- **The runtime around it.** The renderer copied all vertices for every draw, the write watch kept the game's memory in pages
  of 4 KB, and the game's Lua collector took up to a third of a frame when there was no limit. The recompiled game is 1.5 times
  as fast with these: it had 228 and 226 in two runs without them.
- **Fewer ways out of compiled code.** From the start to the end of the fight it is entered 5 million times and not 65 million.
  Small native functions are called from it, and [a hook that gives `ORIGINAL`](engine.md) goes on in it. So Dragoon went from
  0.87 of the recompiled game's speed to 0.96.
- **[Host calls and returns](x64.md#guest-calls-are-host-calls)** gained nothing that could be measured.

The game's main thread now spends about 40% of its time in loops that wait for others, mostly for the renderer. So faster
compiled code will show less in frames a second than in processor time.

The fork can also keep the game's threads and the renderer's on different L3 caches, on processors that have several. That is on
by default and gives 346 frames a second (343 to 351), and 366 (358 to 371) recompiled. The numbers above are without it.

**Drawing is the next limit.** With that, a frame takes 2.8 ms, and the thread that draws is busy for 2.4 ms of them (2.3 to
2.5). So compiled code alone can bring about 15% more at most.

**Two changes to the compiled code did not help** and are not in Dragoon. In five runs each, in turns, the version without
them had 353 frames a second (331 to 372):

- **Not counting cycles,** which nobody needs here, and one more register for the guest: 348 (330 to 373).
- **Also blocks in the order of the guest's code,** with registers written back once before a branch and not on both sides:
  335 (318 to 347).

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
- **Native functions** are hooks. Compiled code comes out for most of them, and calls the small and frequent ones such as
  `memcpy` itself. A native function that calls the guest runs the engine again, inside its own call.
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
