# Memory ordering for guests with several cores

*Planned, not built.* Version 0 of the [IR](ir.md) has one guest core. This note says what several cores need, what we can
take from published work, and the one rule that applies already.

## When it matters

A guest with several cores can run in two ways:

- **All cores on one host thread, taking turns.** Memory order takes care of itself, and results can be repeated exactly.
  Rollback needs this. Cemu-Poyo forces it for rollback play.
- **Each core on its own host thread.** This is faster, but the order in which cores see each other's writes now depends
  on the host CPU and on what the compiler did. Results cannot be repeated exactly, so rollback is not possible.

Memory ordering is for the second way only. "Timing never changes results" cannot hold there. The promise becomes: **a
guest never sees an outcome its own hardware would not allow.**

It has value for the Wii U, Switch and other machines with several equal cores. Greedent64, GameCube, Wii and PS2 gain
nothing from it.

## Existing recompilers skip it

Cemu's own recompiler and Poyo both translate PowerPC's `sync`, `eieio` and `isync` to nothing (`PPCRecompilerImlGen.cpp`
and `lower.cpp`). Cemu runs guest cores in parallel by default on hosts with at least four cores.

- On x86-64 that is mostly harmless, because the hardware only lets a load pass an earlier store.
- On AArch64 it can fail. If one core writes data, runs `sync` and sets a flag, another core may see the flag before the
  data.

This comes from reading the code. No failure has been reproduced.

## What Arancini offers

[Arancini](https://www.st.ewi.tudelft.nl/sschakraborty/papers/ASPLOS2026-Arancini.pdf) (ASPLOS 2026) translates x86
programs to Arm and RISC-V. Its IR has a formal memory model of its own, and the mappings into and out of it are proved
correct. The details below come from the authors' slides and from
[the thesis](https://doi.org/10.4233/uuid:8dc4a658-85bf-4243-993c-2bb511abe5f1) of one of its two lead authors. The paper
itself could not be downloaded, so it still has to be read.

Worth taking:

- **An IR with its own memory model.** Guests map into it and hosts map out of it, so each new guest or host needs one
  mapping instead of one per pair.
- **Fences that name what they order.** Each says which earlier accesses (reads, writes or both) stay ahead of which later
  ones. Neighboring fences then merge into their union.
- **A list of safe optimizations.** Risotto, the same group's earlier translator, proves which repeated accesses may be
  removed and across which fences. It also found that QEMU did one of these removals wrongly.
- **Never split an access.** Two halves can be seen separately, on every CPU studied.

Two things do not carry over:

1. **The proofs cover the opposite direction.** They keep a strict guest (x86) correct on a loose host. The guests here
   are mostly PowerPC and Arm, which are loose themselves.
2. **The model ignores dependencies.** On PowerPC and Arm, a load whose address comes from an earlier load stays behind
   it, and guest code relies on this. The Arancini model gives no such promise, because x86 code does not need it. Used
   unchanged, it would need a fence after nearly every load. That costs no instruction on x86-64, but it does on AArch64.

So the method transfers, and the proofs do not. The speedup the authors report, up to 5 times, compares whole translators
and does not show what ordering is worth.

## Plan

**Now, one rule:** no pass may reorder, merge, split or drop guest memory accesses. Merging address *checks* is fine. This
costs little, and keeps the first optimizations from depending on there being one core.

**With the PowerPC slice (step 6):**

- Add a `fence` with four flags: read-read, read-write, write-read and write-write.
- Add acquire and release forms of `load` and `store`, for Arm guests, and atomic operations.
- Let the emulator say whether cores run in parallel. If they take turns, all of this compiles to nothing.

Expected fences on each host, all still to be checked:

| Guest | x86-64 | AArch64 |
| --- | --- | --- |
| Ordinary load or store | none | none, if dependencies are kept |
| PowerPC `sync` | full fence | `dmb ish` |
| PowerPC `lwsync` | none | `dmb ishld` and `dmb ishst` |
| PowerPC `eieio`, ordinary memory | none | `dmb ishst` |
| Arm `ldar`, `stlr` | full fence after `stlr` | the same instruction |

**Testing, cheapest first:**

1. Small two-to-four-core programs (litmus tests). List every outcome the guest allows with
   [herd7](https://github.com/herd/herdtools7), which is an outside source of truth, and check that compiled code never
   gives another.
2. The same programs on real AArch64 hardware. x86-64 hides most of these bugs, and so does an emulated Arm host.
3. A machine-checked proof, only once the model has stopped changing. The Risotto proofs took 14,000 lines.

**Open question:** keep guest dependencies through the optimizer, or put a fence after loads on AArch64? Keeping them
should be faster, but no pass may then simplify `x ^ x` to 0 where the result feeds an address. Decide by measuring.
