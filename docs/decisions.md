# Decisions

## Open

- **How to run several guest cores.** Running them in rounds would allow parallel cores and rollback together. Three
  measurements in Cemu-Poyo decide whether it is worth building. See
  [memory-ordering.md](memory-ordering.md#rounds-parallel-cores-with-rollback).
- **How to keep guest memory order on AArch64** if cores run freely instead without more barriers than they need. For now, the decoders ask for [a full one each time](memory-ordering.md#plan).
- **Whether an AArch64 host can keep x86-64's rule for NaN cheaply.** [`dragoon-a64`](a64.md) handles `NanRule::Signaling` natively (checking only `Fma` with `sub`/`less`) and routes `NanRule::First` NaN results to a shared cold stub; the cost has not yet been measured on real AArch64 hardware.

## Made

### MIT license

GPLv3 projects such as Greedent64 and Eden can use MIT code. The reverse does not hold: Greedent64 is GPL-3.0, Poyo is
GPL-2.0-or-later, and Emissary states no license. Learn from them, but copy nothing unless its owner releases it under
MIT.

### Smash Remix is the profile game

Version 2.0.1 in attract mode, because it runs the same way every time without input.

### Memory accesses stay as the guest wrote them

No pass may reorder, merge, split or drop them. This keeps guests with several cores possible, and costs little now. See
[memory-ordering.md](memory-ordering.md).

### Rust compiler, small C core, C API

See [Architecture](proposal.md#architecture). C waits until the IR settles, so there is none yet.

### The evaluator defines the meaning

`dragoon-ir`'s evaluator is written for reading. The C interpreter, both compile levels and every pass are tested
against it. The interpreter should run the same IR as the compilers, so that a decoder is written once and the ways of
running a guest cannot drift apart. The cost to watch is that code must be decoded to IR before its first run.

### The engine is a crate of its own

An emulator can bring its own loop, as Greedent64 does. For all others, `dragoon-engine` has one. Whenever the emulator has
to do something, the engine returns to it instead of calling it. So nothing of the engine is on the stack then, and guest
threads with stacks of their own and rollback need no special care. The price is entering compiled code again after each
such event, about 20 ns. Functions that need none of that can be called straight from compiled code.

### Every test compile is checked twice more

The random tests only see a wrong result if the program happens to use it. So all of them also run two checkers, which
name the step that went wrong:

- the IR's [verifier](ir.md#rules-the-verifier-checks), after decoding and after each pass
- `regalloc2`'s own checker, which follows every value through the registers and stack slots it was given

Builds without debug assertions leave the second one out, and emulators need not run the first.

### Timing never changes results

Three choices in the [IR](ir.md) carry this:

- Polls belong to the guest's path, never to region shape or compile level.
- Slow paths see exact state and cycle counts.
- A store that changes compiled code leaves the region.

So an emulator can compile whenever it likes, for example only for a millisecond per frame, and rollback still replays
exactly. [Greedent64](greedent64.md) does both.

### Our own backend instead of Cranelift

The proposal's condition was a clear improvement. On Smash Remix's code it is 12 times faster to compile, and the code
takes 46% fewer cycles ([x64.md](x64.md)). Cranelift stays as a second implementation to test against.

- **Exits are tables, not code.** They made compiling slow in Cranelift, up to 65% of it, and cost next to nothing now.
- **x86-64-v3 is required.** One code path to test, and `MOVBE` reads big-endian memory in one instruction. An older
  processor would need Cranelift or an interpreter.

### Registers go back to the state at block boundaries

Keeping them in host registers across a region makes game code slower and compiling take longer
([registers.md](registers.md)). There are two exceptions, which pay everywhere: a block that only one other goes to, and
loops of up to 32 instructions. The IR still does it either way, because an AArch64 core may answer differently.

### Small functions are compiled into their callers

A region holds a copy of each small function where it is called. The code after the call then knows what the registers
are, and the return compares one number instead of searching a table ([registers.md](registers.md#calls)). This is also
why host calls and returns matter less than they did.

### Regions have several entries

Otherwise a real game compiles the same code about ten times, because it comes back to the middle of functions after calls
and interrupts. It costs 5% of the speed of compiled code ([registers.md](registers.md#several-entries)).

### The emulator chooses how memory works

One fast path cannot fit every emulator. So a space says whether addresses need a check, whether accesses must be aligned
and where its tables are, and each choice costs nothing for those that do not make it. This let the
[PowerPC test emulator](ppc.md) use Cemu-Poyo's memory layout without a change to the core's structure.

### Checks that cover several accesses

One check stands for all accesses near a register, which saves game code 26% of its cycles
([x64.md](x64.md#memory-checks)). A failed check does not fix anything itself. The emulator goes on in a second region
without merged checks, so there is only one kind of slow path, and an access that a check covers needs no code for
failure at all. Poyo needs no second region, but every store in a group still tests whether the group's check passed.

### Wrong addresses may fault, if the emulator wants it

A [guarded space](ir.md#guarded-spaces) leaves wrong addresses to the host's page protection, which saves game code another
5% ([x64.md](x64.md#leaving-wrong-addresses-to-the-processor)). It is an option and off by default, because it needs a
signal handler, 12 GiB of address space and tables for every address. It gives up no exactness: alignment and strange
addresses are still checked, and a fault goes to the same slow path as a failed check. A faster version that ignored
those was not worth a wrong result.

### One entry convention

*Partly built.* The interpreter, copy-and-patch pieces and compiled regions should jump to each other through one
calling convention per host, so that changing level costs one jump.

- Clang's `musttail` with `preserve_none` compiles to a single jump on x86-64 Linux and Windows and on AArch64 Linux and
  macOS (Clang 23.1.6). Rust's own guaranteed tail calls are still unstable (1.100).
- Clang says the ABI of `preserve_none` [may change](https://clang.llvm.org/docs/AttributeReference.html#preserve-none),
  so the build must test which registers it uses instead of assuming.
- The own backend's regions share fixed registers and one stack frame, so a link is only a jump.
- **If the next pc is constant, the jump goes straight to the next region.** `Linker` changes its distance when that
  region appears or goes away, with one store, so other threads can run it meanwhile. This made game code 8% faster than
  looking every pc up.
- **A computed pc is looked up in a table.** Without links, game code runs [4.7 times slower](registers.md).

**Jumps or real calls** is up to the emulator. Jumping everywhere gives up the host's return prediction. The benchmark hid
that: it repeats the same code, and a modern x86-64 CPU mispredicts less than 2% of these jumps then. In a real game it was 41% of all
returns. [Host calls and returns](x64.md#guest-calls-are-host-calls) bring that to 0.4%. On the test CPU it gained no time that could
be measured, and it needs some of the caller's stack, so it is an option.

**A list of return addresses beside the stack did not help.** Calls noted where they return to, and returns compared that with
the pc before looking it up. [Smash 4](cemu.md) took 3.25 to 3.32 ms per frame with it and 3.17 to 3.27 without, because its
code grew by 13%.

### The cycle counter lives in a host register

In memory it made code 9 to 16% slower. The own backend keeps it minus the deadline, so that a poll is one comparison.
Both must therefore stay below 2^63.

### Beat the improved Greedent64

Dragoon is compared with Greedent64 using the two settings from the [profile](profile-greedent64.md), not with today's
version. Otherwise part of the gain would be a configuration fix.

## Evidence for and against

The main claim was that keeping guest registers live across a region makes code faster. The references disagree, and
Dragoon's own answer is **no**, except in [two simple cases](registers.md). What does pay off is compiling whole functions
together, and a backend that knows it is compiling for an emulator, by 46%.

- **For: Poyo.** It optimizes whole regions in SSA form. Its author measured 0.710 times Dolphin's time over 30 CPU
  workloads, and 9.6% less time per update than static recompilation in Project+ (`DESIGN.md`).
- **Against: Emissary.** It built region compilation and kept guest registers in host registers across a region. Neither
  gained anything on its benchmark (`docs/jit-design.md`). Dragoon agrees about the registers but not about regions.

Other lessons taken from them:

- Poyo merged its two compile levels into one. Dragoon's fast level has to prove it is needed.
- Poyo removed its disk cache of machine code, because compiling in memory was as fast and simpler. Dragoon plans none.
