# Dragoon: an emulator JIT library

Dec 21, 2026

> This is the proposal as written, with the diagram redrawn as text and one section added:
> [Architecture](#architecture), decided the same day. Where the two differ, the added section holds. What has been
> decided and measured since is in [decisions.md](decisions.md) and [profile-greedent64.md](profile-greedent64.md).

Dragoon is a proposed Rust library that gives any emulator an optimizing JIT built around emulation, without tying it to one guest CPU or taking over its runtime. This document describes the finished library. It is not built yet, and the first step is a small MIPS prototype that tests the claims.

## Responsiveness comes first

Compiling should never delay a frame, including at first launch and when a new scene loads. When raw speed and smoothness conflict, smoothness wins.

Four design choices support that goal:

1. **Two compile levels share one IR.** A fast level gets new code running, and an optimized level replaces it later from a background thread.
2. **There is always something to run.** If compiling would delay a frame, the emulator interprets the code until a compile is ready.
3. **Compile time grows in step with code size.** Any pass that can blow up on unusual code has a limit and a cheaper fallback.
4. **Timing never changes results.** Interpreted, fast and optimized code give identical guest state and cycle counts, so rollback stays in sync whichever one runs.

## Value add

**An emulator gets optimizations that understand guest registers, memory and exits, and keeps control of its own runtime.** Each existing approach offers only part of that.

| Approach | What you get | What it leaves you with |
| --- | --- | --- |
| Hand-written recompiler (PCSX2) | Full control over every instruction | A separate backend for every host CPU, maintained by you |
| Lightweight code generator (`sljit`, used by ares) | Portable machine code, quickly | All optimization is yours to write |
| General compiler (Cranelift, used by Greedent64) | Mature optimization and several host CPUs | It sees guest registers as plain memory, so you build register caching, exits and memory checks by hand |
| Library for one guest (dynarmic, used by Eden) | A proven, already optimized ARM recompiler, with direct links between blocks, return prediction and fast memory access | ARM guests only. It optimizes one basic block at a time, so changed registers return to memory between blocks, even in hot loops |
| Complete engine (Poyo, used by Cemu-Poyo) | Excellent speed for GameCube, Wii and Wii U code | PowerPC is built into its IR and both backends |
| **Dragoon** | Emulator-aware optimization for any guest, on several hosts | You write the decoder and the runtime |

The saving is large. Poyo and dynarmic each maintain substantial x86-64 and ARM64 backends that serve only one family of guest CPUs.

## How it fits into an emulator

The library owns the optimizer and code generation. The emulator decides what to compile, when, and what to do with the result.

```
Emulator   Decode: pick code, describe state
              | guest code as IR
Library    Emulator IR: registers, memory, exits
           Optimizer: stores, checks, constants
           Backend: Cranelift or our own
              | machine code, exit tables, what it assumed
Emulator   Link and run: code cache and threads
           Handle exits: devices, faults, old code
```

The library also defines how regions link and how guest calls and returns work, because both affect the generated code. Invalidation and rollback stay with the emulator, which also decides when to use each compile level.

## Architecture

Dragoon starts fresh, as a Rust compiler with a small C core built with Clang.

- **Rust covers the IR, optimizer, code generation, background compiling and test tools.** Agents write most of this
  code, and Rust catches many memory and threading mistakes before it runs.
- **C covers the interpreter, copy-and-patch pieces and unusual floating point**, where Clang gives full control,
  including guaranteed tail calls. It arrives once the IR settles.
- **A C API** makes Dragoon usable from C++ emulators such as Eden and Cemu-Poyo.

## What Dragoon does differently

Four ideas do most of the work:

1. **Guest registers are part of the IR.** The optimizer knows when a register must be exact, so it can remove the loads and stores in between.
2. **Exits are tables.** An instruction that might leave compiled code records where each guest register lives. Slow paths no longer fill the IR.
3. **Guest memory access is one operation.** Address checks, byte order and dirty tracking stay attached to it, so checks on neighboring accesses can be merged.
4. **Assumptions are explicit.** The emulator can say a value is constant for now. The library uses it and reports what to discard if it changes.

In Greedent64 today, one MIPS load becomes many Cranelift instructions and several new blocks. Here it would be one instruction and a table entry:

```
v7 = load.32be [v3 + 16]  exit=s4
s4: pc=0x80001234, cycles+9, r3=v3, r5=v6, others=clean
```

Register-carrying links between regions are an optional experiment. They may help hot loops and calls, but the case does not depend on them.

## What it aims to improve

Dragoon aims to make emulators smoother and faster, with less work for each one. The prototype will show how far it gets.

- **Smoother play:** less stutter when new code appears
- **Faster code:** especially in loops heavy on memory access or small calls
- **Quicker compilation:** less work per region than a general-purpose compiler
- **Lower CPU use:** more room for rollback and slower devices

Games limited by the graphics card, or already at full speed, will not show higher frame rates. Smoother play and faster rollback are the likelier benefits there.

An emulator that hand-tunes its Cranelift code could close most of the speed gap. The lasting advantage is that each emulator does not have to do that work again.

## Where it wins

The goal is to be the best choice for any emulator that needs a JIT, including those that already have one.

| Today's choice | Why Dragoon wins |
| --- | --- |
| Cranelift | Less to build, because registers, exits and memory checks are already handled, and faster code on emulator workloads |
| A mature hand-written recompiler | It optimizes whole loops and common paths, and one set of backends replaces one per host. Poyo shows the headroom: its author measured CPU workloads running faster than on Dolphin's mature x86-64 JIT |
| dynarmic | Registers stay live across blocks and loops, memory checks are merged, and all emulated cores can share the same code |
| Poyo | It aims to match Poyo's speed on PowerPC, with the same optimizer serving every other guest |

The plan below tests these claims. The library will not speed up an emulator whose time goes to graphics or system emulation.

## Plan

Each step can end the project cheaply, and the custom backend has to earn its place.

1. **Profile Greedent64**, with Cranelift's fast register allocator both off and on. Stop if compiling and generated code take little of the time.
2. **Specify the IR** and the rules connecting it to a runtime.
3. **Build the test harness.** It compares compiled code with an evaluator and N64 hardware test ROMs, including every store. It also records any frame time lost to compiling. A solver checks integer and flag optimizations.
4. **Build a MIPS prototype on Cranelift**, with exit tables, merged memory checks and constant assumptions.
5. **Add a small x86-64 backend** using `regalloc2`, and run the same game blocks through both.
6. **Test AArch64 and PowerPC slices** before freezing the API. On x86-64 hosts, the goal for the AArch64 slice is to run hot loops clearly faster than dynarmic, at equal accuracy and without adding stutter.

**What we want from the prototype:** results that match the evaluator, smooth play, and a clear improvement over Greedent64's current Cranelift JIT in code speed, compile speed or both.

If our own backend does not offer a clear improvement, the IR on top of Cranelift becomes the product.

**Likely adopters, in order:** Greedent64, ares, then Eden or a Poyo successor, then PCSX2. Working in ares with little new code would be the first real sign that this is a shared library.

## Risks and decisions

| Risk | Response |
| --- | --- |
| The gains are too small to justify a backend | Compare the two early, with Cranelift as the fallback |
| The IR drifts toward one guest | An automated check bars guest names from the core, and three guests are tried before the API freezes |
| Agents repeat the same mistake in code and tests | Outside sources of truth, and expected results that agents cannot change |
| Emulators do not adopt it | Prove it in Greedent64 first, and follow each project's rules on AI-assisted work |

**Decisions needed:**

- [x] Choose a name
- [ ] Choose a license. MIT or Apache-2.0 is proposed, so that GPLv3 projects such as Greedent64 and Eden can use it
- [ ] Pick a game or homebrew ROM for the Greedent64 profile

## Sources

Source code was read in December 2026. None of these projects was built or benchmarked for this proposal.

- [Greedent64](https://github.com/AlephZeroChill/greedent64): `src/jit/`
- [Cemu-Poyo](https://github.com/AlephZeroChill/Cemu-Poyo): `dependencies/poyo/`, including the author's Dolphin benchmarks in `DESIGN.md`
- [Eden](https://github.com/eden-emulator/mirror): `src/dynarmic/` and `src/core/arm/`
- [PCSX2](https://github.com/PCSX2/pcsx2) and [ares](https://github.com/ares-emulator/ares): source layout only
- [Cranelift 0.138.2](https://static.crates.io/crates/cranelift-codegen/cranelift-codegen-0.138.2.crate): the version Greedent64 uses
