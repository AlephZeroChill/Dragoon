# Memory ordering for guests with several cores

*Planned, not built.* Version 0 of the [IR](ir.md) has one guest core. This note says how several cores could run, whether
that can work with rollback, what we can take from published work, and the one rule that applies already.

## Three ways to run several cores

| | Repeatable, so rollback works | Uses several host threads | Needs memory ordering |
| --- | --- | --- | --- |
| **Taking turns:** one host thread runs each core for a while | yes | no | no |
| **Rounds:** cores run apart, then exchange their writes in a fixed order | yes | yes | only at `sync` and atomics |
| **Free-running:** each core has a host thread and shares memory directly | no | yes | everywhere |

Cemu-Poyo takes turns for rollback play. Rounds look like the best target for Dragoon, and the next section covers them.
The rest of this note is about free-running cores. There, "timing never changes results" cannot hold, and the promise
becomes: **a guest never sees an outcome its own hardware would not allow.**

All of this has value for the Wii U, Switch and other machines with several equal cores. Greedent64, GameCube, Wii and PS2
gain nothing from it.

## Rounds: parallel cores with rollback

1. Every core starts the round with the same memory and runs for a fixed number of guest cycles on its own host thread.
   Its writes are visible only to itself.
2. A core stops early at a `sync`, an atomic operation or a call into the emulated operating system.
3. When all cores have stopped, their writes are applied in core order. Then the atomic operations and system calls run,
   one core at a time. The next round starts.

**This is repeatable** because no core can see another during a round, and everything between rounds has a fixed order. Host
timing and the number of host threads cannot affect the result.

**It is also correct**, and weak memory order is the reason. Each core behaves as if its writes waited in a store buffer
until the round ended, which real x86 CPUs also allow. PowerPC and Arm allow more than that, so their programs already
cope with it. [CoreDet](https://homes.cs.washington.edu/~luisceze/publications/asplos103-bergan2.pdf) (2010) and
[RCDC](https://ready.cs.washington.edu/~luisceze/publications/devietti.rcdc.asplos.2011.pdf) (2011) used the same idea for
ordinary programs. In software it was slow, because every load had to search the store buffer.

**An emulator can avoid that cost.** Each core gets its own view of guest memory, so loads stay plain loads. Stores already
mark dirty memory for rollback, and the same marks show what to exchange.
[DThreads](https://people.cs.umass.edu/~emery/pubs/dthreads-sosp11.pdf) (2011) used separate views in a similar way.

### What it means for Dragoon

- **The end of a round is a deadline.** `poll` and exact cycle counts already stop every compile level at the same guest
  instruction.
- **No fences are needed on any host**, and guest dependencies stop mattering, because memory cannot change under a core.
- **The optimizer gets its freedom back.** Between two polls a core is alone, so repeated loads can be merged.
- **The memory base and the dirty table must be per core.** The IR has to allow this before the API freezes.

### What it could gain

**At most 1.6 to 1.8 times.** In a recorded Wii U battle, the three cores took 1.05, 2.61 and 1.13 ms per frame. Taking
turns costs their sum, 4.78 ms, and perfect parallelism costs the longest, 2.61 ms. Replaying frames for rollback skips
most rendering, so the limit there may be lower. It has not been measured.

**The exchange eats into that.** `tools/rounds` models it with the same split of work. Speedup over taking turns, best of
three runs, where 1.84 would be perfect:

| Rounds per frame | 0.25 MiB written per frame | 1 MiB | 4 MiB | 16 MiB |
| --- | --- | --- | --- | --- |
| 100 | 1.60 | 1.45 | 1.09 | 0.86 |
| 400 | 1.56 | 1.34 | 0.94 | 0.62 |
| 1,600 | 1.37 | 1.15 | 0.81 | 0.52 |

Every parallel run ended in the same state as the same rounds on one thread. The model is kind to the idea: work is
invented, every round has the same balance, and all three threads share one L3 cache.

So the amount written decides it. Smash 4 dirties about 3.9 MiB per frame, counted in whole 4 KiB pages. Copying all of
that would leave almost no gain. Most of it is probably used by one core only, such as its stack, and would not need
copying, but that is a guess.

### Measure before building

In Cemu-Poyo, while it replays Smash 4 frames for rollback:

1. **Time per core.** Go on if perfect parallelism would give at least 1.5 times.
2. **Stops per frame:** `sync`, atomics and system calls. A few hundred is fine, many thousands is not.
3. **Memory another core touches**, out of everything written in a round. Go on if it is under about 1 MiB per frame.

Most of the work would be in the emulator, not in Dragoon. Cemu's operating system functions, thread switching and
graphics queue would all have to run between rounds. Every player must also use the same round length, since it affects the
result.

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

**Now, one rule:** no pass may reorder, merge, split or drop guest memory accesses by default. Merging address *checks* is
fine. When an emulator explicitly opts in via `isolated` (promising no other thread or device modifies plain memory while a
region runs — single-core guests, taking turns, or rounds between polls), `forward::forward` may forward or split `known fast`
loads while leaving every store untouched. This keeps free-running multi-core guests safe while avoiding hardware
store-to-load forwarding stalls.

**With the PowerPC slice (step 6):**

- Add a `fence` with four flags: read-read, read-write, write-read and write-write.
- Add acquire and release forms of `load` and `store`, for Arm guests, and atomic operations.
- Let the emulator say how cores run. If they take turns, all of this compiles to nothing. In rounds, `sync` and atomics
  end the round for their core, and the rest compiles to nothing.

**Until then,** the decoders do the simple thing. On x86-64, PowerPC's `sync`, `eieio` and `isync` and Arm's `dmb ishld` and
`dmb ishst` are nothing, `ldar` is a load, and `stlr` a store with a full `fence` behind it. On an AArch64 host, all of those
barriers are a full `fence`, `ldar` has one behind it, and `stlr` one on each side. If the open question
about dependencies below turns out well, that is enough for free-running cores. It costs more than the table says, and cores
that take turns pay for it too.

Expected fences on each host for free-running cores, all still to be checked:

| Guest | x86-64 | AArch64 |
| --- | --- | --- |
| Ordinary load or store | none | none, if dependencies are kept |
| PowerPC `sync` | full fence | `dmb ish` |
| PowerPC `lwsync` | none | `dmb ishld` and `dmb ishst` |
| PowerPC `eieio`, ordinary memory | none | `dmb ishst` |
| Arm `ldar`, `stlr` | full fence after `stlr` | the same instruction |

**Testing free-running cores, cheapest first:**

1. Small two-to-four-core programs (litmus tests). List every outcome the guest allows with
   [herd7](https://github.com/herd/herdtools7), which is an outside source of truth, and check that compiled code never
   gives another.
2. The same programs on real AArch64 hardware. x86-64 hides most of these bugs, and so does an emulated Arm host.
3. A machine-checked proof, only once the model has stopped changing. The Risotto proofs took 14,000 lines.

**Open question:** keep guest dependencies through the optimizer, or put a fence after loads on AArch64? Keeping them
should be faster, but no pass may then simplify `x ^ x` to 0 where the result feeds an address. Decide by measuring.
