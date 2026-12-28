# A 64-bit Arm guest

`crates/dragoon-arm64` decodes AArch64 code as the Cortex-A57 runs it, version 8.0 of the architecture. That is the
processor of the Switch. It is the first guest with 64-bit registers, 64-bit addresses and vectors, and it comes with an
interpreter that shares nothing with the decoder.

## What the IR lacked

| AArch64 | Now |
| --- | --- |
| 32 registers of 128 bits | [Vectors](ir.md#vectors): one type of 128 bits. Every operation says what its lanes are |
| Another rule for which NaN a result is | The guest chooses between [two rules](ir.md#floating-point) |
| 64-bit addresses, which are the host's own | [Flat memory](ir.md#flat-memory) without a base |
| Barriers | [Fences](ir.md#fences) |

Everything else was there: exchanges for the exclusives, regions, returns, polls, assumptions. The other two guests did
not have to change.

## Flags

Almost every AArch64 compare is followed by one branch that uses it. So the decoder writes no flags. It remembers what was
compared, and a branch, selection or addition with carry makes the condition it needs from that.

The flags are only written where somebody may read them later. The decoder looks up to 32 instructions ahead to find out.
How far they have to be right is the emulator's choice, `FlagsAt`:

- **`Functions`: they count as lost at calls and returns.** That is what the calling convention says, and the fastest.
- **`Calls`: they pass through calls and returns.** Compilers may do that inside of one program. One that makes code small
  moves instructions that several places share to a function of their own, and that may be a comparison without the branch
  that uses it. A large plugin for a Switch game had this in about 2,000 places.
- **`Ends`: they are right wherever a region ends.** For comparing with something else, such as an interpreter.

From C, `passes` says for an address whether its code is of the second kind.

## Switches

A `switch` jumps to an address that it reads from a table, so the code does not say where. Compilers write it nearly the
same way: a comparison with the last case, the table's address, and a distance from there. The decoder looks for that in
the 64 instructions before such a jump and reads the table, if the emulator gives it `data`.

The cases become entries of the region, or are compiled after it. **The jump itself still looks in the table of links,** so a
wrong guess costs time and nothing else.

## What is left to the emulator

Everything that the decoder does not know ends the region, and the emulator runs that one instruction, for example with
`dragoon_arm64::step`, or `dragoon_arm64_interpret` from C:

- System calls, breakpoints, instructions for the caches, and the clock.
- Moves of the flags from and to a register, and exclusive pairs.
- Saturating multiplications and absolute values, shifts of vectors by a vector that round or saturate, and
  multiplication of polynomials. The interpreter has these.
- AES, SHA, `fcvtxn`, `frecpx`, `urecpe` and `ursqrte`. The interpreter does not have these either.

Three more things are simpler than the hardware. Rounding is always to nearest, exceptions do not show up in FPSR, and an
exclusive store succeeds if memory still has the value that the load found, even if it changed in between.

## Marks for savestates

`dragoon_marks` gives compiled code and the interpreter a table with one byte for some memory, such as 256 bytes. Every store
sets the byte for where it writes. A savestate then has to look only at what is marked, and nothing has to be protected
from writes. See [flat memory](ir.md#flat-memory) for the rules.

## How it was tested

- **The interpreter against another emulator.** [Unicorn](https://www.unicorn-engine.org) ran 400,000 random instructions
  with random and unusual numbers on its Cortex-A57, and every register, flag and byte of memory was the same.
  `tools/arm64/judge.py` does that. This matters because an interpreter that was only read from the manual, by the author
  of the decoder, can be wrong in the same way.
- **Random programs** run in the evaluator, compiled and in the interpreter: 27,000 in every test run, and 12 million
  once. They call, return, loop, jump to computed addresses, and are stopped at any point. Half of them run with marks:
  whatever the interpreter writes must be marked, and compiled code must mark the same as the evaluator.
- **Numbers from elsewhere** for what the decoder and the interpreter share: checksums, half precision and estimates.
- **Functions that call each other,** also through the stubs that linkers make, and jump to the cases of switches. Every fourth
  random program is of that kind.
- **Four threads that count in the same place** with exclusives of one register and of two.
- **All 46 operations on two or three floating-point numbers,** in both precisions, with every pair of 26 unusual ones.
- **Shifts of lanes by lanes** by all 256 numbers, in every size, with neighbors shifted by others.
- **52 deliberate bugs,** which the tests all find.

What they found, besides plain mistakes:

- **`ret x22` in a function that was compiled into its caller** went back to the caller. Only a return through `x30` does.
  Random programs did not find that until they jumped to addresses on purpose.
- **A multiply-add with two NaN factors** gave the sign of the wrong one.
- **An exclusive pair was loaded in two halves,** because the Rust compiler had split the load. Another thread's store came
  in between.

## Limits

- **One real game so far,** Super Smash Bros. Ultimate, [in the fork of OpenSmash](opensmash.md#the-real-game).
- **Memory order between threads** relies on x86-64 keeping the order of stores and of loads. On an AArch64 host, barriers
  and ordered accesses get full barriers instead, which is more than they ask for. Nobody has tested that on real hardware.
