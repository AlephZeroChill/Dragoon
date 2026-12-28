# Dragoon in Cemu

Does the design hold up in a second real emulator, with another processor and code in C++? **Yes: Super Smash Bros. for
Wii U runs with it, and rollback stays exact.** In pure active two-player matches, Dragoon runs 4–6% faster than Poyo out
of the box with full precompiling, and **19–20% faster in Core 0 cycles (19% less guest CPU time) with ~500 MiB less RAM**
when given an optional saved region list and [`seen`](engine.md#what-has-run) marks — including on an unseen stage and
unseen fighters.

Cemu-Dragoon is a fork of Cemu-Poyo, whose own JIT is the well-tuned Poyo. Dragoon comes in as a static library through its
[C interface](engine.md), replaces the recompiler, and is on by default. `CEMU_DRAGOON=0` gives Poyo back.

## Speed

Two-player active fights without a speed limit (`hz=1000` in the telemetry control file, `CEMU_VK_NULL_PRESENT=1`, driven
directly by `CEMU_GC_SCRIPT` without `CEMU_ROLLBACK_FUZZ` overriding inputs). Pictures are drawn but not shown. Both
matches were verified mid-fight at the start and end of the 1,200-frame window on both engines.

Five alternating rounds each (`>=1,200` fight frames per run) on a Zen 5 x86-64 CPU. Mean and `[min..max]` across rounds;
hardware counters are from `perf stat` on the Core 0 scheduler thread (`OSSched[core=0]`).

### Covered match: Battlefield (Mario against Luigi)

| | Poyo | Dragoon (full precompile) | Dragoon + region list | Dragoon + list + `seen` |
| --- | --- | --- | --- | --- |
| Core 0 cycles/frame (Mcyc) | 10.65 `[9.66..11.77]` | 10.14 `[9.66..10.45]` (-4.8%) | 9.28 `[8.98..9.50]` (-12.9%) | **8.54** `[8.36..8.86]` (**-19.8%**) |
| Guest CPU, all 3 cores (ms) | 2.21 `[2.02..2.42]` | 2.12 `[2.03..2.20]` (-4.1%) | 1.93 `[1.88..2.00]` (-12.5%) | **1.78** `[1.74..1.84]` (**-19.4%**) |
| Whole frame, median (ms) | 2.13 `[1.96..2.32]` | 2.04 `[1.94..2.08]` (-4.4%) | 1.88 `[1.83..1.92]` (-11.9%) | **1.74** `[1.71..1.81]` (**-18.1%**) |
| 99% of frames below (ms) | 3.64 `[3.27..4.03]` | 4.01 `[3.31..4.72]` | 3.29 `[2.98..3.78]` | **2.73** `[2.60..2.86]` (**-25.0%**) |
| Longest frame (ms) | 5.3 `[4.3..6.1]` | 5.8 `[4.8..6.2]` | 4.7 `[3.6..5.2]` | **3.8** `[3.4..4.8]` (**-28.3%**) |
| Host instructions/frame (M) | 22.40 `[22.35..22.49]` | 18.95 `[18.87..19.08]` | 18.74 `[18.65..18.81]` | **18.73** `[18.55..18.93]` (-16.4%) |
| Front-end stall % | 24.4% `[22.1..26.8]` | 30.0% `[28.0..32.4]` | 26.3% `[25.5..26.8]` | **24.2%** `[23.0..25.7]` |
| L2-miss I-cache fills (`icSys`, k/f) | 91.5 `[90.9..92.3]` | 109.3 `[107.6..110.9]` | 99.7 `[98.0..101.4]` | **87.9** `[86.5..89.5]` (-3.9%) |
| iTLB load misses (/frame) | 2,185 `[1,852..3,175]` | 85 `[33..120]` | 29 `[21..35]` | **16** `[9..29]` (-99.3%) |

### Held-out match: Kalos Pokémon League (Shulk against Mega Man)

Neither the stage nor either fighter appeared in any match used to build the region list or `seen` marks.

| | Poyo | Dragoon (full precompile) | Dragoon + region list | Dragoon + list + `seen` |
| --- | --- | --- | --- | --- |
| Core 0 cycles/frame (Mcyc) | 10.17 `[9.83..10.38]` | 9.53 `[9.29..10.08]` (-6.3%) | 8.80 `[8.27..9.08]` (-13.5%) | **8.21** `[7.98..8.59]` (**-19.3%**) |
| Guest CPU, all 3 cores (ms) | 2.14 `[2.05..2.17]` | 2.00 `[1.94..2.11]` (-6.2%) | 1.85 `[1.74..1.92]` (-13.3%) | **1.74** `[1.68..1.81]` (**-18.6%**) |
| Whole frame, median (ms) | 2.01 `[1.96..2.06]` | 1.92 `[1.87..1.99]` (-4.7%) | 1.76 `[1.69..1.81]` (-12.5%) | **1.68** `[1.64..1.71]` (**-16.6%**) |
| 99% of frames below (ms) | 4.13 `[3.61..4.72]` | 3.70 `[3.31..4.25]` | 3.72 `[2.86..4.88]` | **3.06** `[2.67..3.77]` (**-25.9%**) |
| Longest frame (ms) | 9.9 `[8.9..11.6]` | 5.0 `[4.0..6.4]` | 6.3 `[6.0..6.9]` | **5.9** `[5.6..6.2]` (**-40.4%**) |
| Host instructions/frame (M) | 23.81 `[23.75..23.89]` | 19.53 `[19.35..19.68]` | 19.42 `[19.40..19.45]` | **19.29** `[19.21..19.48]` (-19.0%) |
| Front-end stall % | 22.5% `[21.8..23.5]` | 29.3% `[28.4..29.9]` | 25.5% `[24.4..26.3]` | **23.5%** `[23.0..24.0]` |
| L2-miss I-cache fills (`icSys`, k/f) | 96.0 `[94.9..96.7]` | 112.5 `[109.8..113.7]` | 103.1 `[102.3..104.0]` | **91.1** `[90.3..91.9]` (-5.1%) |
| iTLB load misses (/frame) | 2,324 `[2,033..3,372]` | 78 `[31..104]` | 46 `[26..73]` | **43** `[21..103]` (-98.1%) |

### Large games are about the size of code

The [small programs](ppc.md#speed) run faster with Dragoon than with Poyo. The game at first did not, and the processor's
counters say why. It does not wait for data or for results, but **for code**: every frame runs several MB of it, once.

| | Poyo | Dragoon, at first |
| --- | --- | --- |
| Time lost because no instructions came | 35% | 47% |
| Code not in the second-level cache, per 1.1 s | 18.8 million | 31.6 million |

So what makes code smaller makes it faster, even if it saves no instruction that a small program would notice (earlier
measurements during bring-up, all with full precompiling):

| | CPU time | Machine code |
| --- | --- | --- |
| At first | 3.25 to 3.35 | 313 MiB |
| Without values that only impossible exits need | 3.17 to 3.27 | 308 MiB |
| Entries lead straight to their code | 3.06 to 3.12 | 303 MiB |
| Shorter accesses and jumps to computed addresses | 2.82 to 3.07 | 264 MiB |
| Calling-convention and target-scan liveness, direct hooks and float lowering | 2.48 to 2.69 | 212 MiB |

Even at 212 MiB, Dragoon with full precompiling executes **15–18% fewer host instructions** and **96% fewer iTLB misses**
than Poyo, yet gives most of that back in L2-miss I-cache fills (`109–113k/f` against Poyo's `92–96k/f`) and front-end
stalls (`29–30%` against `23–24%`), netting only 4.8–6.3% fewer cycles.

### Region lists and what has run

Both mechanisms live in `dragoon-engine` (`dragoon_regions` / `dragoon_precompile` and `dragoon_seen`); Cemu exposes them
as opt-in switches (`DRAGOON_PRECOMPILE_LIST`, `DRAGOON_SEEN_LOAD`, `DRAGOON_SEEN_SAVE`, `DRAGOON_SEEN_CLEAR_ON_START`)
while keeping full precompiling as the default.

1. **Building the consensus region list (`22,718` pcs):**
   - Run 20 two-player matches across 11 stages and 40 distinct fighters with `DRAGOON_PRECOMPILE=0` so `dragoon_regions`
     records only code that actually ran (saving after a full precompile lists every function in the executable).
   - The union across all 20 matches was 31,663 pcs (of which 8,945 ran in only one match and 11,487 ran only in boot and
     menus). Keeping pcs that appeared in at least 2 of 20 matches yields **22,718 pcs**, retaining **96.0–96.7%** coverage
     on held-out unseen matches while shrinking compiled code + tables from **358 MiB** (`212 + 146`) to **75–77 MiB**
     (`45–46 + 30–31`) and dropping process Peak RSS to **~1.30 GiB** (~535 MiB below Poyo's ~1.83 GiB).
   - Benefit over full precompile: **-8.5% cycles on Battlefield** and **-7.7% on Kalos** (bringing Dragoon to **-12.9% /
     -13.5% cycles** and **-12.5% / -13.3% guest CPU** vs Poyo, non-overlapping).

2. **Building fight-only `seen` marks (`115,368` non-zero bytes):**
   - Record each of the same 20 matches from empty marks, clearing the bitmap and calling `dragoon_flush` when the fight
     begins (`DRAGOON_SEEN_CLEAR_ON_START=1`) so menu paths are excluded. Merge across the 20 fights by keeping mark bits
     set in at least 5 of 20 fights (`115,368` non-zero instruction slots out of `19,630,383`).
   - Keeping direct `compile_hook` stubs active when `seen` marks are enabled (`dragoon-engine`) avoids paying hook-stub
     overhead when marks are loaded.
   - Moving never-run blocks to the end of each region grows compiled code slightly (`52–53 MiB`, total **82–83 MiB** with
     tables, Peak RSS **~1.34 GiB**), but cuts L2-miss I-cache fills another **11.6–11.8%** (`87.9k` / `91.1k` per frame —
     now **4–5% below Poyo**) and cuts front-end stalls by ~2 pp.
   - Benefit over the region list alone: another **-6.7% to -8.0% cycles**, bringing the total gain over Poyo to **-19.8%
     cycles / -19.4% guest CPU** on Battlefield and **-19.3% cycles / -18.6% guest CPU** on held-out Kalos, with **-25–26%**
     shorter p99 and **-28–40%** shorter worst-case frames.

3. **What did not help:**
   - Reordering the precompile list (hot-first vs PC-sorted, even single-threaded) left `icSys` (`102–106k/f`) and front-end
     stalls flat: cold blocks *inside* hot regions mattered far more than region-to-region order.
   - Splitting cold blocks into a separate far-away area at the top of the code arena cut `icSys` only ~1.5% while adding
     longer hot↔cold jumps and far branch-target crossings, regressing cycles by **+1.3% to +1.6%** against keeping cold
     blocks at the tail of each region.

### Parallel Core 2 (`CEMU_PARALLEL_CORE2`)

In Smash 4, Core 0 and Core 1 are serialized by the low-latency loop-top patch, while Core 2 accounts for ~30% of guest CPU
time (`0.54–0.56 ms/frame`) and is 94.1% `nus::DeviceUpdateThread` (software DSP audio mixing) plus 4.5% `AXIst`, with zero
GX2 calls, zero shared events, zero cross-core wakeups, and only two shared mutexes with Core 1 (`3.5` locks/frame).

Cemu-Dragoon can run Core-2-exclusive threads on a second scheduler thread (`OSSched[core=2]`) concurrently with Cores 0 and
1 on `OSSched[core=0]`, pausing Core 2 cleanly before every rollback frame boundary (`CEMU_PARALLEL_CORE2=1`; auto-enabled
for Smash 4 when `CEMU_ROLLBACK_GAME_OPT=1` on >=4-thread hosts, and auto-disabled for full-RAM verification). Dragoon
itself needed no changes (`Engine::run` and `stwcx.` already handle multiple host threads).

Five alternating rounds (`1,200` active fight frames per run, Dragoon with consensus region list + `seen` marks):

| Match | Poyo 1T | Dragoon 1T | Poyo + Core 2 | Dragoon + Core 2 |
| --- | --- | --- | --- | --- |
| Battlefield (median ms) | 2.25 `[2.10..2.67]` (445 FPS) | 1.93 `[1.80..2.06]` (518 FPS) | 1.53 `[1.47..1.59]` (653 FPS) | **1.39** `[1.32..1.49]` (**719 FPS**, **-38.1%** vs Poyo 1T) |
| Battlefield (Thread 0 Mcyc/f) | 11.07 `[10.30..13.40]` | 9.55 `[8.91..10.19]` | 7.35 `[7.21..7.55]` | **6.10** `[5.90..6.48]` (-17.1% vs Poyo 2T) |
| Kalos held-out (median ms) | 2.11 `[2.05..2.18]` (474 FPS) | 1.70 `[1.66..1.73]` (589 FPS) | 1.35 `[1.33..1.43]` (739 FPS) | **1.35** `[1.23..1.45]` (**743 FPS**, **-36.1%** vs Poyo 1T) |
| Kalos held-out (Thread 0 Mcyc/f) | 10.49 `[10.17..10.82]` | 8.20 `[8.04..8.30]` | 6.65 `[6.50..6.95]` | **6.15** `[5.69..6.62]` (-7.6% vs Poyo 2T) |

What is left, by how much of the time goes there: writing registers back at the ends of blocks, hot-region code size
(inlining heuristics and FPR state offsets), and paired singles (4.6% of guest JIT samples across a 3,600-frame Battlefield
match: 1.6% arithmetic/FMA/select, 0.9% merges, 1.2% paired loads, 0.9% paired stores).

## Is it exact?

- **Rollback:** the emulator goes back up to 8 frames, runs them again and compares all of the guest's memory. All of 111
  rollbacks in 1,200 frames of Battlefield and all 56 of 56 depth-8 chained rollbacks on held-out Kalos (with the region
  list and `seen` marks loaded, single-threaded) matched with zero incremental errors (`incErr=0`). With parallel Core 2
  enabled, Smash 4's gameplay checksum (`ComputeGameplayChecksum`: live PRNG and fighter states/positions) matched **54 of
  54** depth-8 rollbacks (`incErr=0`, `clean=54/54`) under both `CEMU_ROLLBACK_GAME_OPT=1` and `0`; full-RAM hashes differ
  in Core 2 audio buffers as expected from asynchronous audio execution.
- **The picture is right** in menus and matches.
- Results have not been compared between the two JITs over a whole match. They are not meant to be the same bit for bit:
  Poyo and Dragoon treat some rare floating-point cases differently.

Rollback memory checks need `CEMU_ROLLBACK_GAME_OPT=0`. By default, frames that run again leave out work that only the
screen needs, so memory differs on purpose, with both JITs.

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
- **One host thread for full-RAM exact rollback.** Running Core 2 in parallel (`CEMU_PARALLEL_CORE2=1`, auto-enabled for
  Smash 4 under `CEMU_ROLLBACK_GAME_OPT=1`) keeps Smash 4 gameplay state bit-exact, while full-RAM exact rollback uses one
  host thread because general [memory order](memory-ordering.md) is not done.
- **Memory:** 212 MiB of machine code and 146 MiB of tables (~2.00 GiB process Peak RSS) with full precompiling, against
  ~1.83 GiB Peak RSS with Poyo, which compiles only what runs. Using an optional saved region list
  (`DRAGOON_PRECOMPILE_LIST`) cuts that to 45–46 MiB of code and 30–31 MiB of tables (~1.30 GiB Peak RSS); adding
  `DRAGOON_SEEN_LOAD` uses 52–53 MiB of code and 30 MiB of tables (~1.34 GiB Peak RSS).

## Repeating it

Pure-fight speed (write `hz=1000` into `<telemetry-dir>/control`, without `CEMU_ROLLBACK_FUZZ=1` so the script drives both
players cleanly):

```
CEMU_VK_NULL_PRESENT=1 CEMU_TELEMETRY_DIR=<dir> \
    CEMU_GC_SCRIPT=<path-to-fight-script.txt> CEMU_GC_PORTS=2 \
    CEMU_SMASH4_BOOT_TO_ONLINE=0 CEMU_SMASH4_GP_ROLLBACK=0
```

Optional region list and `seen` marks:

```
DRAGOON_PRECOMPILE_LIST=<dir-with-regions-file> DRAGOON_SEEN_LOAD=<path-to-seen.bin>
```

Recording a region list or fight-only `seen` marks (skip full precompiling so only executed code is recorded):

```
DRAGOON_PRECOMPILE=0 DRAGOON_PRECOMPILE_LIST=<out-dir> \
    DRAGOON_SEEN_SAVE=<out-seen.bin> DRAGOON_SEEN_CLEAR_ON_START=1
```

Depth-8 rollback verification:

```
CEMU_GC_SCRIPT=<path-to-fight-script.txt> CEMU_GC_PORTS=2 CEMU_ROLLBACK_START_FRAME=2300 \
    CEMU_SMASH4_BOOT_TO_ONLINE=0 CEMU_SMASH4_GP_ROLLBACK=0 \
    CEMU_ROLLBACK_FUZZ=1 CEMU_ROLLBACK_FUZZ_MAX_DEPTH=8 CEMU_ROLLBACK_FUZZ_CHAIN_PCT=0 CEMU_ROLLBACK_FUZZ_VERIFY=1 \
    CEMU_ROLLBACK_FUZZ_FRAMES=1200 CEMU_ROLLBACK_GAME_OPT=0
```

All with `--rollback-netplay --boot-to-css`. `DRAGOON_PERF=1` names compiled code for `perf`.
