# Does keeping guest registers live pay off?

Step 4's first question. Greedent64 writes changed registers back at every guest block boundary and reads them again in
the next block. Dragoon was designed to keep them in host registers across a whole region. Poyo's results speak for that
and Emissary's against it.

**Answer so far: a little. 2 to 4% faster code for a third more compile time**, on one CPU and eight small programs.
Two other things matter more:

- **Links between regions:** 24% faster.
- **The code for leaving the fast path:** two thirds of the compile time.

## What was compared

`crates/dragoon-mips/kernels` holds integer C code of the kinds games contain, compiled by Clang for the R4300: a
checksum, copies, LZ decompression, sorting, fixed-point matrices, an object list, a command list and a script
interpreter. Everything except the row's difference is the same: decoder, checks, polls and backend.

| Way of compiling | Cycles per guest instruction | Compile time |
| --- | --- | --- |
| **live**: registers stay in host registers | 1.251 (±1.5%) | 43.2 ms |
| **sync**: written back and read again at every block boundary | 1.304 (±1.7%) | 32.7 ms |
| **block**: one region per basic block | 1.485 (±1.6%) | 34.9 ms |
| live, without links | 1.646 (±1.6%) | 43.3 ms |
| sync, without links | 1.722 (±1.7%) | 33.4 ms |
| live, Cranelift's optimizer on | 1.214 (±1.7%) | 65.0 ms |
| sync, Cranelift's optimizer on | 1.244 (±1.7%) | 49.2 ms |
| live, fast register allocator | 2.393 (±1.6%) | 19.1 ms |
| sync, fast register allocator | 2.610 (±1.9%) | 16.7 ms |

Geometric means over the kernels, on a modern x86-64 CPU. ± is two standard errors over 48 code and data
layouts. Two more runs put live 1.8% and 2.9% ahead of sync. Compile time is for all eight kernels together.

- **Live helps in tight loops**, such as copies and LZ. It does nothing, or loses, where regions are short: every
  register a region might need is read at its entry, and every exit has more registers to store.
- **The optimizer** makes code 3 to 5% faster for 50% more compile time. The [profile](profile-greedent64.md) found the
  same in Greedent64.

## Where the rest of the cost is

The same measurement with parts left out, which would be wrong in an emulator:

| Left out (from sync) | Cycles | Compile time |
| --- | --- | --- |
| nothing | 1.226 | 29.4 ms |
| address checks | 1.100 (-10%) | 20.7 ms (-30%) |
| dirty and protection tables | 1.123 (-8%) | 27.9 ms (-5%) |
| polls | 1.175 (-4%) | 25.7 ms (-12%) |
| all three | 0.909 (-26%) | 10.2 ms (-65%) |

So the exits are what makes compiling slow. Every access has its own cold path that stores registers, calls the emulator,
and may leave.

They also cause most of what live registers cost. With all three left out, live takes 12.5 ms to compile and sync 10.2 ms:
2.3 ms apart instead of 9.6 ms. Speed barely changes: live leads by 2.2%, against 2.9% in the same run with everything in.

The cycle counter belongs in a register. Keeping it in memory made exits smaller and saved 4 to 7% of compile time, but
the code ran 9 to 16% slower.

## What follows

1. **Describe exits in tables instead of code.** This helps smoothness most. It needs to know where the register allocator
   put each value, which Cranelift does not tell, so it is the first job of the own backend (step 5). Improving exits
   inside Cranelift would be thrown away.
2. **Links are not optional.** They come before any other optimization.
3. **Merged address checks** can gain at most 10%, and only shorten compiling if they also remove cold paths.
4. **Keep both ways of passing registers** until step 5. Most of what live registers cost is Cranelift's exit code, so
   judging them now would judge the wrong backend. The IR does both, chosen per region.

## Limits

- **One CPU, and one that favors sync.** Recent x86-64 CPUs pass a stored value to a following load almost for free. Older
  x86-64 and small AArch64 cores may not, so live registers could be worth more there.
- **Not game code.** The kernels are small and have no floating point. Smash Remix's own code comes next.
- **Not compared with Greedent64 itself.** *sync* copies its strategy, not its code.

## Measuring it again

```
cargo run --release --example bench    # needs Clang and LLD; about 40 seconds
```

The benchmark counts CPU cycles, because the clock speed changed by up to 80% between runs. It also compiles
everything again in 48 places: the same code ran up to twice as fast depending on where it and its data landed. Before
that, single runs showed differences of 10% and more that were not there.
