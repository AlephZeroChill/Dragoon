# Dragoon

A JIT library for emulators, in early development. It aims to give any emulator an optimizing JIT that understands guest
registers, memory and exits, while the emulator keeps control of its own runtime.

**It is a prototype.** What exists is the IR and its specification, a reference evaluator that defines what every
operation means, decoders for R4300 and PowerPC code, and an x86-64 backend. A second backend on Cranelift is there to
test against. No emulator uses it yet.

| Step | State |
| --- | --- |
| 1. Profile Greedent64 | Done: [worth continuing](docs/profile-greedent64.md) |
| 2. Specify the IR | [Version 0](docs/ir.md) |
| 3. Test harness | Started: random programs against independent interpreters. No hardware test ROMs yet |
| 4. MIPS prototype | Done: [whole functions pay, live registers do not](docs/registers.md), [merged checks do](docs/x64.md#memory-checks) |
| 5. Own x86-64 backend | Works: [a quarter of the cycles](docs/x64.md) of Greedent64's JIT, 6x to 10x faster to compile |
| 6. AArch64 and PowerPC slices | PowerPC works: [the design fits Cemu-Poyo](docs/ppc.md), and small programs run as fast. AArch64 not started |

Start with the [proposal](docs/proposal.md), then the [IR](docs/ir.md) and the [decisions](docs/decisions.md).

```
cargo test                  # a few seconds once built
python3 tools/mutants.py    # checks that the tests catch deliberate bugs
```

Licensed under [MIT](LICENSE).
