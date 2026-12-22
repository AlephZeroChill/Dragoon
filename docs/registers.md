# What should a region be, and which registers stay live in it?

Greedent64 writes changed registers back at every guest block boundary and reads them again in the next block. Dragoon
was designed to keep them in host registers across a whole region. Poyo's results speak for that and Emissary's against
it.

**Answer: compile whole functions, but do not keep all registers live.** A region is a function with the small functions
it calls. Registers go back to the guest state wherever paths join. They stay in host registers in two cases:

- **From a block to the next if nothing else goes there,** which makes the two like one block.
- **In innermost loops of at most 32 instructions,** unless the guest may enter them in the middle.

`Shape::BEST` is this combination.

## Results

With the [own backend](x64.md), in CPU cycles per guest instruction. "Warm" is the best of 20 runs, "half-cold" the best
of 3, when the processor has not learned all of the code yet. A game is somewhere between the two and worse.

| Way of compiling | Smash Remix, warm | Half-cold | Compile time | Small programs |
| --- | --- | --- | --- | --- |
| **best** | **0.80** | **0.87** | 270 ms | **0.853** |
| **sync**: the same without loops | 0.81 | 0.88 | 260 ms | 0.889 |
| **live**: all registers, in the whole region | 1.02 | 1.08 | 643 ms | 0.924 |
| **inline0**: without functions in their callers | 0.85 | 0.90 | 214 ms | |
| **64/inline0**: also at most 64 instructions | 0.86 | 0.93 | 220 ms | |
| **block**: one region per basic block | 0.90 | 0.97 | 82 ms | |

Geometric means on a modern x86-64 CPU over 12 to 24 layouts. For the game, differences below 2% can be noise.
[x64.md](x64.md#measuring-it-again) says what the code is and how to repeat this.

- **Live costs 25% on game code.** There a region is mostly blocks that run once, with calls and exits between them. Live
  reads every register the region might need at its entry, and keeps more values than the host has registers. Among the
  small programs it wins some (`script`, 14%) and loses others (`bounce`, 90%).
- **Loops matter for small programs only.** Without the limit of 32 instructions they made game code 13% slower.
- **Single basic blocks are a good first compile level.** They compile 3 times as fast and take only 12% more cycles,
  because links between regions cost almost nothing now.

## How large should regions be?

Smash Remix, warm, by the most guest instructions a region may have:

| Limit | Cycles | Regions | Compile time |
| --- | --- | --- | --- |
| 32 | 0.885 | 2,945 | 192 ms |
| 64 | 0.830 | 2,190 | 260 ms |
| 128 | 0.823 | 1,723 | 296 ms |
| 256 | 0.807 | 1,439 | 293 ms |
| **1,024** | 0.80 to 0.82 | 1,304 | 270 ms |
| 2,048 | 0.802 | 1,284 | 261 ms |

A low limit cuts functions into pieces that overlap, so it compiles more code than no limit at all. 1,024 instructions fit
nearly every function, and keep one region from taking many milliseconds to compile.

**A piece of a larger function is the code right behind its start,** with both sides of every branch. Regions used to follow
one side of each branch until they were full. Every other side then became a region too, with mostly the same thousand
instructions. Small games have few functions that large. Super Smash Bros. Ultimate has some with tens of thousands of
instructions and a branch every nine. From the start of the game to the end of one fight:

| | One side first | In order |
| --- | --- | --- |
| Instructions compiled | 53.7 million | 21.3 million |
| Machine code | 976 MB | 294 MB |
| Time spent compiling, all threads | 72 s | 38 s |

That is one run of each. For functions below the limit nothing changes: the programs of the benchmark take the same time.
LLVM's library, compiled whole, has few functions that large, and gets 3.5% more instructions and 5% more compile time.

## Calls

A function of at most 32 instructions is compiled into its callers, up to four deep. That makes game code 3 to 6% faster
and compiling 26% slower. A limit of 16 gained half as much. 64 gained no more, and took 60% longer to compile.

- **A return compares its address with the one place it should go to,** instead of searching the table. If the function
  cannot have changed the address, it does not even compare. If the address differs, the region leaves as usual.
- **About 30% of the calls in the game** go to such a function that calls nothing else, and another 14% to small ones
  that do.
- **The registers are known on both sides,** so most of what the caller writes back and the function reads again is gone.
  Between regions, 8 to 11% of all instructions were such repeated loads and stores. Inside them it was 2 to 3%.

## Several entries

A game comes back to the middle of functions all the time: after a call, after an instruction the emulator runs, after an
interrupt. When a region could only be entered at its beginning, each such place got a region of its own with mostly the
same code. **In Greedent64, Smash Remix compiled every instruction about ten times.** The benchmark here did not show
that, because it runs short pieces.

Regions now have an entry wherever the guest comes back to, and wherever paths join. Over the first 4,300 frames of Smash
Remix:

| | One entry | Several |
| --- | --- | --- |
| Times each instruction was compiled | 10 | 2 |
| Time spent compiling | 1,080 ms | 450 ms |

**It costs 5% of the speed of compiled code.** In the benchmark, "warm" goes from 0.81 to 0.86 cycles per guest
instruction and "half-cold" from 0.88 to 0.92. The tables above are from before. The code runs 8% more instructions,
mostly address checks: one check only covers what cannot be reached without it. Half of that comes from the entries where
paths join.

That is still the better deal where events are frequent. Without entries at joins, the emulator interpreted 1.6% of all
instructions on the way to the next entry, and 1.1% with them. An interpreted instruction costs dozens of cycles.

**Two ways to get the 5% back,** neither of them tried:

- **Going on in place after an event.** 99% of the events in Smash Remix do not interrupt the guest, and the region could
  simply continue. Entries at joins would then hardly be needed.
- **A check of its own at each entry,** for what the code behind it takes as checked.

## What the first measurements were good for

Step 4 measured the small programs with Cranelift. Two findings from then still hold:

- **Links between regions are not optional.** Without them game code runs 4.7 times slower, which includes the test
  emulator's own search for the next region.
- **The cycle counter belongs in a register.** In memory it made code 9 to 16% slower.

## Limits

- **One CPU, and one that favors sync.** Recent x86-64 CPUs pass a stored value to a following load almost for free. Older
  x86-64 and small AArch64 cores may not, so step 6 measures this again. The IR does both, chosen per region.
- **One game, and short pieces of it.** See [x64.md](x64.md#limits). [Greedent64](greedent64.md) shows more.
