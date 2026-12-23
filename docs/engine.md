# The engine

`dragoon-engine` is everything around the compiler that an emulator would otherwise write itself. It compiles regions when
the guest gets to them or ahead of that, keeps them, links them, runs them, and drops them when their code changes. Several
guest cores can use one engine, each on its own thread.

It is optional. Greedent64 has a loop of its own, which works with the parts below: `Backend`, `Linker` and `Entry`.

| Crate | What it is for |
| --- | --- |
| `dragoon-engine` | The engine. It names no guest: a `Decoder` turns guest code into IR |
| `dragoon-capi` | The same for C and C++, with the decoders for PowerPC and 64-bit Arm: [`dragoon.h`](../crates/dragoon-capi/include/dragoon.h) |

## Running

`run` goes on until something happens that the emulator has to see to, and says what:

| Event | What the emulator does |
| --- | --- |
| `Deadline` | Whatever was due |
| `Stopped` | Someone set the state's stop byte. The engine does that as well when it runs out of memory, so go on if nobody else did |
| `Interpret` | Run the instruction at the pc, then call `run` again, **whatever the deadline says** |
| `Hook` | The guest has come to a hook that stops |

**Nothing of the engine is on the stack between two calls, and nothing in the engine refers to the state.** So the emulator
can do anything in between: switch to another guest thread's stack, run other guest code, go back to an older state, or
never call `run` for this state again.

The rule for `Interpret` keeps timing out of the results. Events wait for the next poll. If the emulator looked at the
deadline after every instruction it runs itself, the guest would depend on what is compiled.

## Hooks

A hook puts the emulator in place of guest code, such as a function of the console's operating system.

- **`Stop`** makes `run` come back with a reason. The emulator may do anything then. `run_original` goes on with the guest's
  own code, for hooks that only want to watch.
- **`Call`** calls a function from compiled code, which takes a few nanoseconds. The function says where the guest goes on,
  usually at the return address. It must not run the engine, switch stacks or unwind. It may add hooks and drop regions.
  If it says `ORIGINAL`, the guest's own code runs there, also without leaving. So a function that only looks at some of the
  calls costs little for the others.

A hooked pc is always the start of a region, so no region runs past it. An instruction that goes back to itself asks its hook
in every round. After a `Call` there is a poll: a function that wants control back only has to set the stop byte.

## Code that changes

The engine does not watch memory. The emulator says what has changed:

- **`invalidate`** drops all regions with code from a range.
- **`check`** drops those whose code is not what it was. Each region has a hash of its code. This is for guests that flush
  the instruction cache after every load, and for going back to an older state.

The engine checks the hash again just before a region becomes known, because its code may have changed while it was compiled.

If the emulator uses protection entries instead, it sets them in `fetch`, before it reads. With several cores it also has to
follow [these rules](ir.md#what-the-emulator-must-do).

## Contexts

Some instructions depend on registers that hardly ever change, such as the formats of PowerPC's quantized accesses. A
region is compiled for what they hold at that moment, its `Context`, and leaves if it finds something else. The engine then
drops it and compiles it again. If that happens four times at one instruction, the instruction is left to the emulator.

## Threads

- **Compiling** happens on the thread that needs the region, or ahead of time on threads of the engine's own: `precompile`.
  Each compiler has its own piece of memory, so they do not wait for each other. An engine thread takes several pcs at
  once: a region ends where another begins, so threads that compile neighbors at the same moment both compile what lies
  between. With one pc at a time, twelve threads did 2.7 times the work. `begin` can give these threads a lower priority.
- **Keeping a list:** `regions` gives the pcs that were compiled for. An emulator can write them to a file and precompile
  them at the next start, so that play begins with the code it needs.
- **Links** are one 64-bit entry for each pc, or jumps that are changed with one store. Other threads may run them at the
  same moment, and may go to the old region a moment later. So regions that are dropped stay in memory.
- **Calls that are still open** when the code they came from is dropped come back to the new code: `Region::retire` changes
  where they go on. That matters only with [host calls](x64.md#guest-calls-are-host-calls).
- **A flush** drops everything and starts with new memory. It keeps all threads out of compiled code, asks those inside to
  leave with their stop byte, and waits. This happens when the memory is full, so it should be rare. All of
  [Smash 4](cemu.md) is 193,338 regions with 264 MiB of machine code.
- **Out of date before it is ready:** what a flush, a hook or changed code overtakes is compiled again. From the third time on
  each region is a quarter as long, down to one instruction, so a thread always gets on.

## A whole game at once

`cargo run --release -p dragoon-capi --example whole -- LIBRARY` compiles all functions of a 64-bit Arm library. LLVM 23 has
17.5 million instructions, about as many as a large Switch game. On a multi-core x86-64 computer:

| Threads | Time | Regions | Machine code | Tables | Longest region |
|---|---|---|---|---|---|
| 12 | 2.6-2.7 s | 87,400 | 202 MB | 108 MB | 10-29 ms |
| 1 | 24-25 s | 86,738 | 201 MB | 108 MB | 5 ms |

The process had 970 MB at the end, 140 of it the library. What the engine keeps about regions, entries and jumps takes more
than the code itself. That has not been worked on.

## Looking at the code

With the environment variable `DRAGOON_PERF` set, `perf` knows which guest code it is in: `guest_<pc>`. If the variable
names a directory with a file `<pc>.ir`, however empty, that region's IR goes there, and its machine code to `<pc>.bin`.

## Tests

`crates/dragoon-ppc/tests/engine.rs` runs random programs against the interpreter while hooks come and go, code changes,
formats change, and all regions are flushed. Then four cores count in a shared loop while another thread drops, hooks and
compiles its code, and three cores call a function whose code changes 4,000 times. `crates/dragoon-capi/tests/header.rs`
compares the header with the Rust code and runs programs through it. `tools/mutants.py` has more than 20 deliberate bugs for
all of this.

They found one bug outside of the engine: a region could get an entry at a place whose code it did not have, and then went
there from there forever.
