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

**An emulator that never uses the cycles** can turn the counting off (`Layout::counts`, `uncounted` in C). The counter and the
deadline then stay as they are, and polls only look at the stop byte. That also makes for
[quicker calls](x64.md#calls-when-nobody-counts).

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
- **Keeping a list:** `regions` gives the pcs that the guest or `precompile` wanted. An emulator may optionally write them
  to a file and pass them back to `precompile` on the next start instead of precompiling the whole game. That choice is up
  to the emulator: it uses far less memory, but code not in the list is compiled when the guest first gets there, which can
  cause a hitch. Because `regions` includes pcs given to `precompile`, a list saved after a full precompile holds
  everything; an emulator that wants only what ran has to record it in a run without full precompiling.
- **[What has run](#what-has-run)** goes into a file as well.
- **Links** are one 64-bit entry for each pc, or jumps that are changed with one store. Other threads may run them at the
  same moment, and may go to the old region a moment later. So regions that are dropped stay in memory.
- **Calls that are still open** when the code they came from is dropped come back to the new code: `Region::retire` changes
  where they go on. That matters only with [host calls](x64.md#guest-calls-are-host-calls). Without counting, the engine
  sets the stop byte of every thread in compiled code instead.
- **A flush** drops everything and starts with new memory. It keeps all threads out of compiled code, asks those inside to
  leave with their stop byte, and waits. This happens when the memory is full, so it should be rare. All of
  [Smash 4](cemu.md) is 193,338 regions with 264 MiB of machine code.
- **Out of date before it is ready:** what a flush, a hook or changed code overtakes is compiled again. From the third time on
  each region is a quarter as long, down to one instruction, so a thread always gets on.

## The guest should not wait

A region that the guest has to wait for takes a few milliseconds at worst, but many of them in one frame are a hitch.
`Stats::late` counts them, and `late_time` says how long the guest waited. Compiling all functions ahead is not enough: a
large function has many regions, and only the first begins where the function does.

**So the engine threads go on where a region ends,** until the whole function is there:

- **Where it goes** is known for jumps, calls and what calls return to. A decoder can add more (`Next::cases`). The one for
  Arm finds [the cases of a `switch`](arm64.md#switches), which nothing else leads to.
- **Pcs near each other share a region.** Both sides of a branch at a region's end mostly lead to the same code.
- **The guest comes first.** What follows a region that it had to wait for is next. Then come the pcs from `precompile`, and
  the rest of their functions after that. The region that the guest waits for is a quarter as long.
- **A new hook** drops the code around it. That is compiled again right away.
- **It takes no more than half of the memory for code.** What might be needed must not push out what is.

Half a minute of a fight in [Super Smash Bros. Ultimate](opensmash.md), with 12 engine threads. The list comes from an earlier
run. Four fights of each in turns:

| | Regions the guest waited for | How long, in total | Worst tenth of a second |
| --- | --- | --- | --- |
| First start, functions only | 1,037 to 1,208 | 294 to 418 ms | 25 to 33 ms |
| **First start, whole functions** | 168 to 195 | 39 to 50 ms | **1.8 to 5.1 ms** |
| With a list, functions only | 162 to 255 | 53 to 78 ms | 5.0 to 7.4 ms |
| **With a list, whole functions** | 34 to 60 | 6 to 11 ms | **0.6 to 1.5 ms** |

It is paid for before the fight: 45 to 48 s of processor time in the background and not 32 to 34, and 5 to 10% more machine
code. The longest region took 5 to 10 ms and not 34 to 59.

**One large table is a hitch, too.** A full hash table moves everything to one of twice the size. With 1.8 million pcs that
took 59 and 115 ms in the middle of a fight, and every thread that needed a region waited. So the engine's table and the table
of links are 1,024 small ones (`Parts`), and each grows on its own.

## What has run

Most of a game's code never runs: errors, special cases, other modes. If it lies between the code that does, the processor
fetches it for nothing. So the engine can put it at the end of each region. It needs to know what has run, and a JIT that compiles
ahead cannot know that by itself.

`Engine::seen` (`dragoon_seen` in C) gives a byte for each guest instruction. Three bits say whether a block there has run,
and each side of a branch. **An emulator keeps these bytes in a file and puts them back before the code there is compiled.** A
block that has never run sets its bit when it does, and all others need no such thing.

One fight in [Super Smash Bros. Ultimate](opensmash.md#code-that-never-runs), with two engines in the same process that took turns
every 60 frames:

| Main thread and frame time | Against no marks at all |
| --- | --- |
| **With the bytes of a fight between other fighters on another stage** | **-11.5%** (±0.7) |
| Only whole blocks and not the sides of branches | -7.6% (±0.5) |
| With nothing known yet | +16.6% (±0.7) |

- **So a file should come with the emulator** or the game's port. Whoever plays without one pays for it the first time. The bytes
  are the same on every computer, and one fight's are good for another.
- **The bytes should be near the code** for short instructions. The engine takes memory right below its own if there is room.
  Asking for more than 480 MB of them with 1,536 MB for code leaves none.
- **They matter where code is large.** Melee's frame time stays the same within 2%, because the code it needs fits into the
  processor's caches.
- **Leaving out code that never ran,** until it does, made fights only 2% faster. But the game then waited for code 750 times in
  one fight and not 20 times.

## A whole game at once

`cargo run --release -p dragoon-capi --example whole -- LIBRARY` compiles all functions of a 64-bit Arm library. LLVM 23 has
17.5 million instructions, about as many as a large Switch game. On a multi-core x86-64 computer:

| Threads | Time | Regions | Machine code | Tables | Longest region |
|---|---|---|---|---|---|
| 12 | 3.5-3.6 s | 95,300 | 304 MB | 152 MB | 6-8 ms |
| 1 | 32 s | 94,679 | 303 MB | 151 MB | 5 ms |

Half of what these regions are made from is small functions that are compiled into others, wherever they are called. The version
before did that only if the function had no region yet. It took 2.4 to 2.6 s for 222 MB.

The process had 1.3 GB at the end, 140 MB of it the library. What the engine keeps about regions, entries and jumps takes more
than the code itself. That has not been worked on.

## Looking at the code

With the environment variable `DRAGOON_PERF` set, `perf` knows which guest code it is in: `guest_<pc>`. If the variable
names a directory with a file `<pc>.ir`, however empty, that region's IR goes there, and its machine code to `<pc>.bin`.

## Tests

`crates/dragoon-ppc/tests/engine.rs` runs random programs against the interpreter while hooks come and go, code changes,
formats change, and all regions are flushed. Then four cores count in a shared loop while another thread drops, hooks and
compiles its code, and three cores call a function whose code changes 4,000 times. `crates/dragoon-capi/tests/header.rs`
compares the header with the Rust code and runs programs through it. `tools/mutants.py` has more than 40 deliberate bugs for
all of this.

They found two bugs besides plain mistakes: a region could get an entry at a place whose code it did not have, and then went
there from there forever. And with two hooks in a row, the second one dropped the guest's own code behind the first, which
nobody compiled again until the guest was there.
