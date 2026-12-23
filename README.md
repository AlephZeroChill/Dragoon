# Dragoon

A JIT library for emulators, in early development. It aims to give any emulator an optimizing JIT that understands guest
registers, memory and exits, while the emulator keeps control of its own runtime.

**It is a prototype.** What exists is the IR and its specification, a reference evaluator that defines what every
operation means, decoders for R4300, PowerPC and 64-bit Arm code, an x86-64 backend, and an [engine](docs/engine.md)
that does everything around the compiler, also for C and C++. A second backend on Cranelift is there to test against. An
[experimental branch of Greedent64](docs/greedent64.md) runs games with it, in half the CPU time per frame of its own
JIT, and [a fork of Cemu-Poyo](docs/cemu.md) runs Smash 4, at 92% of Poyo's speed. [A fork of OpenSmash-Ultimate](docs/opensmash.md)
has it in place of a static recompiler, and runs Smash Ultimate at 60 frames a second.

| Step | State |
| --- | --- |
| 1. Profile Greedent64 | Done: [worth continuing](docs/profile-greedent64.md) |
| 2. Specify the IR | [Version 0](docs/ir.md) |
| 3. Test harness | Random programs against independent interpreters, and whole games in lockstep. Hardware test ROMs through Greedent64 |
| 4. MIPS prototype | Done, and [in an emulator](docs/greedent64.md): [whole functions pay, live registers do not](docs/registers.md), [merged checks do](docs/x64.md#memory-checks) |
| 5. Own x86-64 backend | Works: [a quarter of the cycles](docs/x64.md) of Greedent64's JIT, 6x to 10x faster to compile |
| 6. AArch64 and PowerPC slices | PowerPC works, in [small programs](docs/ppc.md) and [in an emulator](docs/cemu.md). [AArch64 code](docs/arm64.md) works as a guest, also [in place of a static recompiler](docs/opensmash.md). AArch64 as a host is not started |

Start with the [proposal](docs/proposal.md), then the [IR](docs/ir.md) and the [decisions](docs/decisions.md). It runs on x86-64 [Linux and Windows](docs/platforms.md).

```
cargo test                  # a few seconds once built, on Linux and Windows
python3 tools/mutants.py    # checks that the tests catch deliberate bugs
```

Licensed under [MIT](LICENSE).
