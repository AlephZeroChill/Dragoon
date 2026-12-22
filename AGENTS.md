# Working on Dragoon

Read `docs/ir.md` before changing `crates/dragoon-ir`, and change both together.

- **Smoothness beats speed.** Compile time must grow in step with code size. Any loop that repeats until nothing changes
  needs a limit or a reason it ends quickly.
- **Timing never changes results.** Every way of running a guest gives the same state, stores, cycles and polls.
- **The core names no guest.** `tests/neutral.rs` checks this. Decoders and guest knowledge live outside it.
- **Do not make tests agree with the code.** The toy guest's interpreter must not use `dragoon_ir::sem`. If a comparison
  fails, find out which side is wrong from the specification. Never adjust the expected result to match.
- **Show that a new test can fail.** Add a deliberate bug to `tools/mutants.py` with each new behavior.
- **Measure before claiming.** Performance claims need several alternating runs, and the range next to the mean. Count
  cycles, and sample many code and data layouts: they alone change speed by up to 2x (`docs/x64.md`).
- **Copy no code** from Greedent64, Poyo, Emissary or OpenSmash. Dragoon is MIT and they are not.
- **Leave guest memory accesses alone.** No pass may reorder, merge, split or drop them (`docs/memory-ordering.md`).
- ROMs, savestates and results stay under `build/`, which git ignores. No personal details or home paths in the repository.

Before finishing: `cargo fmt`, `cargo clippy --all-targets`, `cargo test`, `python3 tools/mutants.py`.
