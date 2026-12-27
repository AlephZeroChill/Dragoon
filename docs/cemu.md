# Dragoon in Cemu

Does the design hold up in a second real emulator, with another processor and code in C++? **Yes: Super Smash Bros. for
Wii U runs with it, and rollback stays exact.** Typical frame times are now roughly even with Poyo (ranges overlap across
runs), while the longest frames stay shorter.

Cemu-Dragoon is a fork of Cemu-Poyo, whose own JIT is the well-tuned Poyo. Dragoon comes in as a static library through its
[C interface](engine.md), replaces the recompiler, and is on by default. `CEMU_DRAGOON=0` gives Poyo back.

## Speed

A match between two characters without a speed limit, in ms per frame. Pictures are drawn but not shown.

| | Poyo | Dragoon |
| --- | --- | --- |
| CPU time of all three guest cores, mean | 2.89 (2.77 to 2.99) | 2.86 (2.63 to 3.16) |
| Whole frame, median | 3.04 (2.93 to 3.14) | 2.98 (2.72 to 3.32) |
| 99% of the frames are below | 4.64 (4.16 to 5.15) | 4.87 (4.65 to 5.06) |
| The longest frame | 6.75 (6.44 to 7.25) | **5.63** (5.24 to 5.88) |

Three runs each, taking turns, of about 570 frames, on a modern x86-64 CPU. Ranges are over the runs.

- **Typical frames are roughly even:** the ranges for guest CPU time, median and p99 overlap across runs.
- **The longest frame is shorter with Dragoon:** 5.24 to 5.88 ms against 6.44 to 7.25 ms. The likely reason is that Dragoon
  compiles everything it finds before the game starts, and Poyo compiles more code only when it runs.

### Large games are about the size of code

The [small programs](ppc.md#speed) run faster with Dragoon than with Poyo. The game did not, and the processor's counters
say why. It does not wait for data or for results, but **for code**: every frame runs several MB of it, once.

| | Poyo | Dragoon, at first |
| --- | --- | --- |
| Time lost because no instructions came | 35% | 47% |
| Code not in the second-level cache, per 1.1 s | 18.8 million | 31.6 million |

So what makes code smaller makes it faster, even if it saves no instruction that a small program would notice:

| | CPU time | Machine code |
| --- | --- | --- |
| At first | 3.25 to 3.35 | 313 MiB |
| Without values that only impossible exits need | 3.17 to 3.27 | 308 MiB |
| Entries lead straight to their code | 3.06 to 3.12 | 303 MiB |
| Shorter accesses and jumps to computed addresses | 2.82 to 3.07 | 264 MiB |
| Calling-convention liveness, direct hooks and float lowering | 2.63 to 3.16 | 211 MiB |

What is left, by how much of the time goes there: writing registers back at the ends of blocks, a quarter of the time, and
paired singles, whose two halves are computed one after the other where Poyo computes both at once.

## Is it exact?

- **Rollback:** the emulator goes back up to 8 frames, runs them again and compares all of the guest's memory. All of 111
  rollbacks in 1,200 frames matched, with Dragoon as with Poyo.
- **The picture is right** in menus and matches.
- Results have not been compared between the two JITs over a whole match. They are not meant to be the same bit for bit:
  Poyo and Dragoon treat some rare floating-point cases differently.

This needs `CEMU_ROLLBACK_GAME_OPT=0`. By default, frames that run again leave out work that only the screen needs, so
memory differs on purpose, with both JITs.

## How it fits

- **Addresses need no check.** Cemu reserves all 4 GiB of the guest's addresses in one piece, so memory is an
  [open space](ir.md#open-spaces) and loads and stores have no slow path.
- **Functions of the console's system** are hooks. The ones that may switch threads stop the engine, the others are
  called from compiled code.
- **Every guest thread has its own stack in Cemu.** That works because the engine keeps nothing on the stack between
  two calls.
- **Unknown instructions** go to Cemu's interpreter: 4,216 of the 11.4 million instructions found in the game.
- **Rounding:** Cemu rounds to nearest and replaces tiny results by zero, for everything. Compiled code does the same.

## Limits

- **One game.** Everything above is Super Smash Bros. for Wii U.
- **One host thread for all guest cores.** That is how Cemu's rollback works. With a thread for each,
  [memory order](memory-ordering.md) is not done.
- **Memory:** 211 MiB of machine code and 143 MiB of tables, against about 28 MiB with Poyo, which compiles only what runs.

## Repeating it

```
CEMU_ROLLBACK_FUZZ=1 CEMU_ROLLBACK_FUZZ_NO_ROLLBACK=1 CEMU_ROLLBACK_FUZZ_VERIFY=0 CEMU_ROLLBACK_FUZZ_FRAMES=600   # speed
CEMU_ROLLBACK_FUZZ=1 CEMU_ROLLBACK_FUZZ_MAX_DEPTH=8 CEMU_ROLLBACK_FUZZ_CHAIN_PCT=0 CEMU_ROLLBACK_FUZZ_VERIFY=1 \
    CEMU_ROLLBACK_FUZZ_FRAMES=1200 CEMU_ROLLBACK_GAME_OPT=0                                                       # rollback
```

Both with `--rollback-netplay --boot-to-css`. `DRAGOON_PERF=1` names compiled code for `perf`.
