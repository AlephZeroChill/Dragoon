# Does the design fit an emulator like Cemu-Poyo?

Step 6, first half: a second guest that differs from the N64 in the ways that matter. **It fits, after five additions to
the contract.** Small C programs run in 0.85 cycles per guest instruction. Poyo's own JIT needs 0.91 for the same ones when
it counts cycles too, and 0.84 when it does not.

`crates/dragoon-ppc` decodes 32-bit PowerPC code: integers, branches and ordinary floating point. Its test emulator
handles memory the way Poyo does. Nothing in the core or the backends knows about either.

## What was missing

| Poyo | Before | Now |
| --- | --- | --- |
| Every address is somewhere in one window of memory | Some addresses are always devices | [Open spaces](ir.md#open-spaces) need no address check |
| Accesses may start anywhere | They must be aligned | `Space::unaligned` |
| Tables lie next to the memory, and cores share them | Tables are in one core's state | `ByteMap::base` |
| Cores share compiled code, and find it with one load | A small table for each core | `Links::Direct` |
| Another thread can stop a core | Only the deadline can | `Layout::stop` |

The IR also got a fused multiply-add. Everything else stayed: exits, snapshots, polls, merged checks, both backends.

## How it was tested

- **Random programs** against an interpreter written from the manual, in both backends. They store into their own code,
  reach over the end of the window, and get stopped at random. Besides the 600 that every test run has, 20,000 more ran
  once.
- **Four cores on four threads** share memory, compiled code and links. One of them rewrites a function thousands of times
  while the others call it, and a fifth thread keeps taking regions away. The cores stay within 10,000 cycles of each
  other, and every call that starts and ends inside compiled code must return the number that is in memory.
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
| lz | 1.19 | **1.15** |
| sort | **0.84** | 0.97 |
| matrix | **0.69** | 0.77 |
| list | 1.28 | **0.88** |
| display | 0.73 | **0.59** |
| script | **0.47** | 0.65 |
| skin | 1.27 | **0.80** |
| bounce | 1.32 | **1.01** |
| mix | 1.17 | **1.02** |
| **Geometric mean** | 0.907 | **0.853** |
| Compile time | about 5.3 ms | 5.4 ms |

Two standard errors are 0.3% or less. Poyo's compile time is how much longer its first runs took than later ones. Without
counting cycles Poyo reaches 0.841, in about 4.2 ms. Dragoon always counts, for every instruction.

**Read this with care:**

- **These are small programs, not a game.** On the N64, small programs and game code disagreed about
  [what is fast](registers.md).
- **Poyo does more.** It keeps the overflow bit, the floating-point status and rounding modes, which this decoder leaves
  out (`crates/dragoon-ppc/src/lib.rs` has the list). Adding them will cost something.

### What the comparison taught

- **Regions that overlap waste compile time.** With at most 64 instructions in a region, each guest instruction was
  compiled 7.5 times, because regions ran on into code that already had one. Ending them where another one starts made
  compiling 3 times faster. [Large regions](registers.md#how-large-should-regions-be) that hold whole functions
  overlap less to begin with.
- **Poyo still leads in computed jumps and tight loops** (`script`, `copy`, `sort`). Which of its techniques gains how much
  was not measured.
- **Functions compiled into their callers** closed most of the gap in calls that Poyo's host calls and returns had opened.

## What is still missing for Poyo

- **Rounding modes and flushing small numbers to zero.** Wii games turn the latter on. The host does both through its own
  control register, but the contract has no place to say so.
- **Vectors.** Paired singles are two numbers per register. Each half now moves on its own.
- **Overflow and floating-point status.** Both are possible with ordinary registers, at some cost.
- **Host calls and returns,** see [decisions](decisions.md#one-entry-convention).
- **Reserved loads and stores** (`lwarx`, `stwcx.`), and [memory order](memory-ordering.md) on hosts weaker than x86-64.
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
