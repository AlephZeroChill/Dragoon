# Does the design fit an emulator like Cemu-Poyo?

Step 6, first half: a second guest that differs from the N64 in the ways that matter. **It fits, after five additions to
the contract.** Small C programs run in 0.86 cycles per guest instruction. Poyo's own JIT needs 0.91 for the same ones when
it counts cycles too, and 0.84 when it does not.

`crates/dragoon-ppc` decodes 32-bit PowerPC code: integers, branches, floating point and paired singles. Its test emulator
handles memory the way Poyo does. Nothing in the core or the backends knows about either.

**It knows almost everything a real game has.** Of the 11.4 million instruction words in the code of Super Smash Bros. for
Wii U, 3,900 are left to the emulator. Most of those are `tw`, which stops the game if something is badly wrong, or no
code at all. 823 read the time.

## What was missing

| Poyo | Before | Now |
| --- | --- | --- |
| Every address is somewhere in one window of memory | Some addresses are always devices | [Open spaces](ir.md#open-spaces) need no address check |
| Accesses may start anywhere | They must be aligned | `Space::unaligned` |
| Tables lie next to the memory, and cores share them | Tables are in one core's state | `ByteMap::base` |
| Cores share compiled code, and find it with one load | A small table for each core | `Links::Direct` |
| Another thread can stop a core | Only the deadline can | `Layout::stop` |

Everything else stayed: exits, snapshots, polls, merged checks, both backends.

## Instructions that needed something from the IR

| Instructions | What the IR has for them |
| --- | --- |
| `lfs`, `stfs`, `psq_l`, `psq_st` | `fwiden` and `fcut`, which keep every bit. Games copy data that is no number this way |
| `fmadds` and the paired ones | A multiply-add from doubles that rounds once to single |
| `lwarx`, `stwcx.` | [Exchanges](ir.md#exchanges) in guest memory |
| `fres`, `frsqrte` | Helpers that only compute. The emulator has the hardware's tables |
| `psq_l`, `psq_st` | Nothing new. The format is in a register, which a guard compares with what it was before |

**A paired single is two separate numbers** in the IR, each in its own register of the state. The decoder remembers which
ones are single-precision numbers, and works with those in single precision. That gives the same result, and saves the way
to double precision and back.

## How it was tested

- **Random programs** against an interpreter written from the manual, in both backends. They store into their own code,
  reach over the end of the window, and get stopped at random. The formats of quantized accesses change under them.
  Besides the 600 that every test run has, 34,000 more ran once.
- **Four cores on four threads** share memory, compiled code and links. One of them rewrites a function thousands of times
  while the others call it, and a fifth thread keeps taking regions away. The cores stay within 10,000 cycles of each
  other, and every call that starts and ends inside compiled code must return the number that is in memory.
- **Four cores count in the same place** with `lwarx` and `stwcx.`, and no count may get lost.
- **Eleven C programs** compiled for PowerPC give the same results as when compiled for the host.

**The four cores found a mistake in the contract.** It said to protect a page and then read its code. But another core may
have looked at the page's entry before that and store afterwards, so the compiler could read old code without anyone
noticing. The emulator now also has to [wait until every core has been out](ir.md#what-the-emulator-must-do). An earlier
version of the test missed this because its cores hardly ran at the same time.

There was no hardware and no other PowerPC emulator to compare with, so a mistake in reading the manual would go unnoticed
unless those programs depend on it.

## Speed

CPU cycles per guest instruction on a modern x86-64 CPU, means over 24 code layouts:

| | Poyo, counting cycles | Dragoon |
| --- | --- | --- |
| crc | 1.39 | 1.40 |
| copy | **0.42** | 0.53 |
| lz | 1.19 | **1.13** |
| sort | **0.84** | 0.98 |
| matrix | **0.69** | 0.78 |
| list | 1.28 | **0.96** |
| display | 0.73 | **0.58** |
| script | **0.47** | 0.64 |
| skin | 1.27 | **0.78** |
| bounce | 1.32 | **1.03** |
| mix | 1.17 | **1.02** |
| **Geometric mean** | 0.907 | **0.859** |
| Compile time | about 5.3 ms | 5.9 ms |

Two standard errors are 0.3% or less. Poyo's compile time is how much longer its first runs took than later ones. Without
counting cycles Poyo reaches 0.841, in about 4.2 ms. Dragoon always counts, for every instruction.

**Read this with care:**

- **These are small programs, not a game.** On the N64, small programs and game code disagreed about
  [what is fast](registers.md).
- **Poyo does more.** It keeps the overflow bit, the floating-point status and rounding modes, which this decoder leaves
  out (`crates/dragoon-ppc/src/lib.rs` has the list). Adding them will cost something.
- **The table of links may be anywhere,** and its address is in the state. When it was next to the memory instead, `list`
  took 0.93.

### What the comparison taught

- **Regions that overlap waste compile time.** With at most 64 instructions in a region, each guest instruction was
  compiled 7.5 times, because regions ran on into code that already had one. Ending them where another one starts made
  compiling 3 times faster. [Large regions](registers.md#how-large-should-regions-be) that hold whole functions
  overlap less to begin with.
- **Poyo still leads in computed jumps and tight loops** (`script`, `copy`, `sort`). Which of its techniques gains how much
  was not measured.
- **Functions compiled into their callers** closed most of the gap in calls that Poyo's host calls and returns had opened.

## What is still missing for Poyo

[Cemu runs a game with Dragoon](cemu.md) without any of this.

- **Rounding modes that change while a game runs.** The emulator tells the processor how to round before it enters compiled
  code. Conversions to an integer always round to nearest.
- **Vectors.** Paired singles are two numbers per register. Each half is computed on its own.
- **Overflow and floating-point status.** Both are possible with ordinary registers, at some cost.
- **Host calls and returns,** see [decisions](decisions.md#one-entry-convention).
- **[Memory order](memory-ordering.md).** `sync`, `eieio` and `isync` do nothing on x86-64, which is only wrong between a store
  and a load. On an AArch64 host, each is a full barrier.
- **Compiled code that can be saved or moved**, and code memory that is never writable and executable at once.

**Other emulators:** Eden's memory is different again. Its JIT finds pages through a table of pointers, or relies on the
host's page faults. Dragoon has neither yet.

## Repeating it

```
cargo run --release --example kernels run    # needs Clang and LLD; a few seconds
```

`MODES` and `LAYOUTS` work as for the [other benchmark](x64.md#measuring-it-again). The table is
`MODES=best LAYOUTS=24`.

For Poyo, copy its sources to `build/poyo/src-copy` and build them there:

```
cmake -S build/poyo/src-copy -B build/poyo/out -G Ninja -DCMAKE_CXX_COMPILER=clang++ -DPOYO_BUILD_TESTS=OFF \
    -DCMAKE_BUILD_TYPE=RelWithDebInfo && ninja -C build/poyo/out
clang++ -std=c++20 -O2 -Ibuild/poyo/src-copy/include -Ibuild/poyo/src-copy/src tools/poyo/bench.cpp -Wl,--start-group \
    $(find build/poyo/out -name '*.a' ! -path '*a64*') -Wl,--end-group -o build/poyo/bench
cargo run --release --example kernels list > build/kernels/ppc.txt
build/poyo/bench build/kernels/ppc.bin 24 quantum < build/kernels/ppc.txt    # without `quantum`: no cycle counting
```

The numbers are from Poyo at commit `54fb05e1`.
