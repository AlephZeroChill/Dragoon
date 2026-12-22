# Dragoon in Greedent64

Can Dragoon run a real emulator's CPU? **Yes: exactly, and in about half the CPU time per frame** of Greedent64's own JIT.
It is an option on an experimental branch and off by default. The code there is GPL-3.0, like all of Greedent64.

## Speed

CPU time of the emulator's main thread in ms per frame, without a speed limit, over the first 3,000 frames. That is
everything the thread does, not only the guest's CPU.

| | Own JIT | Dragoon |
| --- | --- | --- |
| **Smash Remix:** mean | 1.92 (1.88 to 1.93) | **0.92** (0.90 to 0.93) |
| 99% of the frames are below | 9.8 | 2.9 |
| Frames over 4 ms | 365 | 6 |
| **Super Smash Bros.:** mean | 2.68 (2.67 to 2.78) | **1.58** (1.58 to 1.61) |
| 99% of the frames are below | 10.9 | 4.0 |
| Frames over 4 ms | 485 | 27 |
| **Smash Remix with rollback:** a repeated frame | 0.145 | 0.110 |

Three runs each, taking turns, on a modern x86-64 CPU. Ranges are over the runs. For single frames, the median of
the three counts. The last row is from an earlier version.

- **The worst frame is about the same with both,** about 57 ms in Smash Remix. There Greedent64 compiles code for its RSP,
  which Dragoon does not touch.
- **Compiling is limited to 1 ms per frame.** What does not fit is interpreted until the next frame. Without the limit one
  frame compiled for 18 ms.
- **Little is left to gain from the guest's CPU code.** It takes a small part of a frame now. About 2,000 events per frame
  take more, mostly the RSP running its next slice. 99% of them do not interrupt the guest, but the region ends anyway.

## Is it exact?

The emulator has a function that runs one instruction. It defines the results and the timing of all others: compiled
code, slow paths and what is not compiled yet. So the moment when something is compiled cannot change a result, which
rollback and netplay need. Three things check that:

- **Lockstep** undoes every run of compiled code, memory included, runs it again one instruction at a time, and compares
  registers, memory, cycles and whether an event comes now. A mode for tests also leaves regions early and throws them
  away at random. No difference in 2.9 billion instructions of the two games.
- **Hashes of the whole state** every few frames, with different settings for when to compile. They must equal those of a
  run that compiles nothing. This also covers what lockstep cannot run twice, such as devices.
- **ROMs that test hardware.** 97 of 98 small ones show the same picture with Greedent64's interpreter, its own JIT and
  Dragoon. The last one differs between the interpreter and both JITs. In `n64-systemtest`, Dragoon fails nothing that
  Greedent64's own JIT passes. That ROM needs a change to Greedent64, which otherwise stops at a write to the PIF ROM, and
  does not get to its end on any engine.

## What the games found

The random tests had missed all of these:

- **A register was not written back** when a block began in a loop and ended behind it.
- **`mult` uses more than the lower halves** of its operands, on real hardware too.
- **An interrupt came a few instructions early** after some stores to pages with code. That was in the emulator's part.
  Lockstep missed it as well, until it also compared when events come. The hashes showed it.
- **Every instruction was compiled about ten times.** Regions have
  [several entries](registers.md#several-entries) since.

## Limits

- **Two games, and one is a mod of the other.** Both ran from power-on for 6,000 frames without a player: title screens and
  the built-in "how to play" fight. Whole matches and other games are still to do.
- **Linux and x86-64-v3 only.** The Cranelift JIT stays for everything else.
- **The RSP still uses Greedent64's own JIT.**
- **If compiling fails, the emulator ends.** It could interpret that code instead.
