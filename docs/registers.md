# Does keeping guest registers live pay off?

Greedent64 writes changed registers back at every guest block boundary and reads them again in the next block. Dragoon
was designed to keep them in host registers across a whole region. Poyo's results speak for that and Emissary's against
it.

**Answer: not across blocks.** On real game code it makes Dragoon's code 15% slower and takes 2.4 times as long to
compile. On small programs it makes no difference. So registers are written back at block boundaries (**sync**), and
stay in host registers only within a block.

**Regions still pay off:** compiling several blocks together is 16% faster than one at a time, even though each block
reads its registers again.

## Results

With the [own backend](x64.md), in CPU cycles per guest instruction:

| Way of compiling | Smash Remix | Compile time | Small programs | Compile time |
| --- | --- | --- | --- | --- |
| **live**: registers stay in host registers | 1.707 | 450 ms | 0.845 (±0.1%) | 9.8 ms |
| **sync**: written back and read again at every block boundary | **1.484** | 190 ms | 0.844 (±0.3%) | 6.3 ms |
| **block**: one region per basic block | 1.776 | 87 ms | 0.898 (±0.3%) | 3.6 ms |

Geometric means on a modern x86-64 CPU, over 24 code and data layouts for the game and 32 for the programs. ± is
two standard errors. [x64.md](x64.md#results) says what the game code is and how to repeat this.

- **Live won on none of the eight pieces of game code.** It lost five by 9 to 32%. The other three were within 4%, and
  repeated runs put them on either side.
- **On small programs it can go either way:** live was 14% faster in a copy loop and 19% slower in LZ decompression.
- **Why:** in game code a region is mostly blocks that run once, with calls and exits between them. Live reads every
  register the region might need at its entry, and keeps more values than the host has registers.
- **Not Cranelift's fault.** The first measurements used Cranelift, whose exit code punished live registers. Exits are
  now tables, which cost nothing until they are taken, and the answer got clearer.

One thing could still change it: every exit counts as a use of each register it lists, so the allocator tries hard to
keep those in registers. Telling it that these uses are free would help live more than sync. That is worth trying only
together with something else that needs it.

## Only inside loops?

Keeping registers live just within innermost loops looked like the best of both. **It is not, for games:**

| | sync | live in innermost loops | |
| --- | --- | --- | --- |
| Smash Remix, with merged checks | 1.21 to 1.24 | 1.29 to 1.32 | +6% |
| Compile time | 180 ms | 257 ms | +43% |
| The same, loops of at most 32 instructions | 1.20 | 1.22 | +2% |
| [PowerPC programs](ppc.md#speed) | 0.972 | 0.939 | -3% |

A copy loop gained 29%, but few loops in game code are that tight. So `Live::Loops` is there for emulators whose games
differ, and is not the default.

## How large should regions be?

Smash Remix, by the most guest instructions a region may have:

| Limit | sync | Compile time | live | Compile time |
| --- | --- | --- | --- | --- |
| 16 | 1.668 | 119 ms | 1.690 | 159 ms |
| 32 | 1.492 | 149 ms | 1.667 | 281 ms |
| **64** | **1.469** | 191 ms | 1.669 | 439 ms |
| 128 | 1.448 | 236 ms | 1.798 | 733 ms |

64 is the best trade so far. 32 is almost as fast, and a better choice where compiling must be quick. This table and the
first one come from different runs, which explains the small differences between them. It used 12 layouts.

## What the first measurements were good for

Step 4 measured the small programs with Cranelift: live was 2 to 4% faster for a third more compile time. Two findings
from then still hold:

- **Links between regions are not optional.** Without them game code runs 4.7 times slower, which includes the test
  emulator's own search for the next region.
- **The cycle counter belongs in a register.** In memory it made code 9 to 16% slower.

## Limits

- **One CPU, and one that favors sync.** Recent x86-64 CPUs pass a stored value to a following load almost for free. Older
  x86-64 and small AArch64 cores may not, so step 6 measures this again. The IR does both, chosen per region.
- **One game.** See [x64.md](x64.md#limits).
