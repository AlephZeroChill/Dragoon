# Dragoon in Greedent64

Can Dragoon run a real emulator's CPU? **Yes: exactly, and with much shorter slow frames** than Greedent64's own JIT.
On its branch `dragoon` it runs the CPU by default, on x86-64 Linux and Windows. The code there is GPL-3.0, like all of
Greedent64.

## Speed

CPU time of the emulator's main thread in ms per frame, without a speed limit. That is everything the thread does, not
only the guest's CPU. Two players fight from frame 1,500 to 5,000, and before that are the start and the menus.

| | Own JIT | Dragoon |
| --- | --- | --- |
| **Smash Remix, fight:** mean | 2.21 (2.21 to 2.21) | **1.57** (1.54 to 1.64) |
| 99% of the frames are below | 7.8 | 3.0 |
| Slowest frame | 16.3 | 5.2 |
| **Super Smash Bros., fight:** mean | 2.10 (2.04 to 2.18) | **1.95** (1.92 to 2.00) |
| 99% of the frames are below | 7.4 | 4.8 |
| Slowest frame | 12.7 | 6.5 |
| **Smash Remix, start and menus:** mean | 3.56 (3.51 to 3.58) | **1.43** (1.41 to 1.46) |
| **Super Smash Bros., start and menus:** mean | 3.61 (3.48 to 3.71) | **1.43** (1.40 to 1.47) |
| **Smash Remix:** a frame repeated by rollback | 0.61 | 0.28 |
| **Super Smash Bros.:** a frame repeated by rollback | 0.74 | 0.36 |

Three runs each, taking turns, on a modern x86-64 CPU. Ranges are over the runs, and the numbers without one are means of
the three. The last two rows are one run each, with four emulators at once.

- **In a fight the slow frames gain more than the mean.** Those are the ones that can stutter, and rollback has to repeat
  several frames within one.
- **The slowest frame of all is about the same with both,** about 105 ms at the start. Earlier we found that Greedent64
  compiles code for its RSP there, which Dragoon does not touch.
- **Compiling is limited to 1 ms per frame.** What does not fit is interpreted until the next frame. Without the limit one
  frame compiled for 18 ms.
- **Little is left to gain from the guest's CPU code.** It takes a small part of a frame now. About 2,000 events per frame
  take more, mostly the RSP running its next slice. 99% of them do not interrupt the guest, but the region ends anyway.

## Is it exact?

The emulator has a function that runs one instruction. It defines the results and the timing of all others: compiled
code, slow paths and what is not compiled yet. So the moment when something is compiled cannot change a result, which
rollback and netplay need. Three things check that:

- **Lockstep** undoes every run of compiled code, memory included, runs it again one instruction at a time, and compares
  registers, memory, cycles and whether an event comes now. A mode for tests also leaves regions early, throws them
  away and lets some fail to compile, at random. No difference in 2.9 billion instructions of the two games.
- **Hashes of the whole state** every few frames, with different settings for when to compile. They must equal those of a
  run that compiles nothing. This also covers what lockstep cannot run twice, such as devices. They do, for whole matches
  of both games: 9,500 frames each, from power-on through the menus into a fight of two players.
- **ROMs that test hardware.** 97 of 98 small ones show the same picture with Greedent64's interpreter, its own JIT and
  Dragoon. The last one differs between the interpreter and both JITs. In `n64-systemtest`, Dragoon fails nothing that
  Greedent64's own JIT passes. That ROM needs a change to Greedent64, which otherwise stops at a write to the PIF ROM, and
  does not get to its end on any engine.

## Online

**The two JITs must not play together.** Each is exact, but they ask for events in different places. From frame 58 of the
start they are a few cycles apart. So every player needs the same one:

- **Every online game begins with Greedent64's own JIT,** which all versions have on all systems. The first packet each
  player sends says which timing their Dragoon has. If all have the same, all change to it at the same frame.
- **Old versions send 0 there,** so with one of them everybody stays with the old JIT.
- **A change to the timing needs a new number,** `TIMING` in Greedent64's `src/jit/dragoon/mod.rs`.

Two and four players on one computer, with 40 ms of delay and lost packets, had no desync in either mix. Forced to play with
different JITs, they had one in almost every frame, so the check works.

## What the games found

The random tests had missed all of these:

- **A register was not written back** when a block began in a loop and ended behind it.
- **`mult` uses more than the lower halves** of its operands, on real hardware too.
- **An interrupt came a few instructions early** after some stores to pages with code. That was in the emulator's part.
  Lockstep missed it as well, until it also compared when events come. The hashes showed it.
- **Every instruction was compiled about ten times.** Regions have
  [several entries](registers.md#several-entries) since.
- **The graphics card drew over the game's data.** It writes its pictures to the guest's memory some time after the
  emulated chip is done, and compiled code does not ask before it uses that memory. In Smash Remix a late black screen
  landed on new data in 5 of 6 runs. Greedent64's own JIT has the same gap, but was slow enough to never hit it. Now the
  emulator waits for the card before it tells the game that the picture is done: 0.13 ms per frame, or 0.57 ms with four
  times the resolution.

## Limits

- **Two games, and one is a mod of the other.** Other games are still to do.
- **x86-64-v3 only, on Linux and Windows.** The Cranelift JIT stays for everything else. The Windows program was only
  tested in Wine. There it gives the same hashes as on Linux, and plays online with Linux without a desync.
- **The RSP still uses Greedent64's own JIT.**
- **What cannot be compiled is interpreted.** That has not happened in a game yet, only in the test mode.
