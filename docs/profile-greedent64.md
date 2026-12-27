# Greedent64 profile

Step 1 of the [plan](proposal.md#plan), measured on December 21, 2026. The question was whether compiling and generated
code take enough time to be worth improving.

**They do, so the project goes on.** In normal play they take about half of the emulation thread: 30% compiling and 22%
running generated CPU code. Greedent64 can also win back a good part of the compiling with two settings, and that improved
version is the one Dragoon has to beat.

## Results

Three runs of 8,400 frames for each configuration, in alternating order. Values are means, with the range in brackets.

| | Today | Fast allocator in tier 0 | Also no optimizer in tier 1 |
| --- | --- | --- | --- |
| Compiling, ms | 6,255 (6,140–6,412) | 4,864 (4,836–4,892) | 4,029 (3,995–4,095) |
| Everything else, ms | 13,811 (13,208–14,553) | 13,776 (13,626–13,898) | 13,817 (13,595–14,242) |
| Compiling, share of CPU | 31% | 26% | 23% |
| Frame time, mean ms | 2.45 (2.36–2.56) | 2.27 (2.26–2.29) | 2.18 (2.15–2.24) |
| Frame time, 99th percentile ms | 9.9 (9.6–10.5) | 7.8 (7.6–7.9) | 7.1 (6.9–7.2) |
| Frame time, 99.9th percentile ms | 13.7 (13.0–14.4) | 11.2 (10.5–12.3) | 10.8 (10.0–11.3) |
| Frames with over 4 ms of compiling | 371 (361–386) | 150 (141–155) | 75 (69–87) |
| Frames over 16.7 ms | 3–5 | 3 | 3 |
| Frames over 5.6 ms | 579 (527–665) | 400 (391–407) | 295 (259–329) |

The last row stands for a machine three times slower at 60 fps. That is a rough guide, not a measurement of one. Of those
late frames, 94–98% would have been on time without the compiling.

## Findings

1. **Tier 0 uses the slow register allocator by mistake.** Comments in `src/jit/cpu/mod.rs` say it uses the fast one, but
   only `opt_level` is set, and Cranelift's `regalloc_algorithm` defaults to `backtracking`. Setting it to `single_pass`
   cuts tier 0 from 22 to 12 µs per guest instruction. Its code is twice as large (119 to 233 bytes per guest
   instruction), with no measurable cost here because hot code moves to tier 1.
2. **`opt_level=speed` does not pay for itself in tier 1.** Turning it off saves another 0.8 s of compiling, and the time
   spent on everything else does not change measurably. Cranelift sees guest registers as memory and slow paths as
   blocks, which probably leaves it little to optimize.
3. **The worst stutters come from the RSP.** The one frame of about 62 ms compiles 69 RSP blocks. The RSP recompiler has
   no limit per frame and always optimizes. A Dragoon that serves only the CPU would not fix this.
4. **One guest instruction becomes about 20 Cranelift instructions in 2 blocks.** About 91% of compile time is spent
   inside Cranelift, so a smaller IR is the lever. This supports the proposal's main claim but does not prove it.
5. **Once a scene is warm, there is less to win.** During a four-player fight (frames 7,300–8,299), compiling is 18% of
   the CPU time today and 12% with both settings.

## Where the time goes

Share of the emulation thread's user cycles, from one `perf` run each:

| | Normal play | Rollback test, 7 frames, tier 0 only |
| --- | --- | --- |
| Compiling | 29.8% | 20.7% |
| Generated CPU code | 21.7% | 29.7% |
| RSP outside generated code | 14.3% | 14.9% |
| Generated RSP code | 11.7% | 11.2% |
| Interpreting cold code | 2.1% | 2.3% |

## Limits

- **One game on one fast machine:** Smash Remix 2.0.1 in attract mode, on a modern x86-64 CPU. A phone or a handheld will
  differ, and so will other games.
- **No player input.** The run covers menus, demos and CPU-controlled fights.
- **Rollback was run once per configuration.** Compiling fell from 26% to 22% of CPU with the fast allocator.
- **The rollback self-test fails, with or without the changes.** Both report 14 mismatches in 870 cycles, so the allocator
  is not the cause. Later we found that the differing data in Super Smash Bros. are pixels: repeated frames do not draw,
  and the graphics card writes its pictures to the guest's memory without telling the rollback code. The registers agree.
- **One screenshot differed.** Five configurations gave identical images at frames 6000, 7200, 7600 and 8000, but one
  differed at frame 4000. This is not explained.

## Repeating it

`tools/profile/greedent64` holds the scripts: `run.py` runs one session, `summary.py` summarizes its frames and compiles,
and `share.py` breaks down a `perf` recording. They expect an instrumented Greedent64 in `build/greedent64-profile` and
ROMs in `build/profile`. Git ignores both.

The instrumentation is a small change to Greedent64 at commit 90a12d2. It writes one row per frame and per compile, and
reads `DRAGOON_RA=single` (fast allocator in tier 0), `DRAGOON_T1_NONE=1` (no optimizer in tier 1) and `DRAGOON_TIER`. It
is not included here because it is derived from GPL-3.0 code, and this repository is MIT.
