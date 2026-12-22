# Dragoon

A JIT library for emulators, in early development. It aims to give any emulator an optimizing JIT that understands guest
registers, memory and exits, while the emulator keeps control of its own runtime.

**There is no compiler yet.** What exists is the IR, its specification, and a reference evaluator that defines what every
operation means.

| Step | State |
| --- | --- |
| 1. Profile Greedent64 | Done: [worth continuing](docs/profile-greedent64.md) |
| 2. Specify the IR | [Version 0](docs/ir.md), integers only |
| 3. Test harness | Started: random programs against an independent interpreter |
| 4. MIPS prototype on Cranelift | |
| 5. Own x86-64 backend | |
| 6. AArch64 and PowerPC slices | |

Start with the [proposal](docs/proposal.md), then the [IR](docs/ir.md) and the [decisions](docs/decisions.md).

```
cargo test                  # under a second once built
python3 tools/mutants.py    # checks that the tests catch deliberate bugs
```

Licensed under [MIT](LICENSE).
