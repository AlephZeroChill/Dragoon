# The IR and its contract with the runtime

Step 2 of the [plan](proposal.md#plan), version 0. `crates/dragoon-ir` is its executable form: `verify.rs` checks the
rules and `eval.rs` defines what every operation does. If this text and the evaluator disagree, one of them has a bug.

## An example

`do { r4 += r5; r5 = r3[4]; r3 += 1 } while (r3 != r6)` on a guest with 32-bit registers, big-endian memory and one
cycle per instruction. A test checks that this is exactly what the printer produces.

```
region 0x80001000
b0():
    v17:i32 = get r6
    v19:i32 = get r3
    v20:i32 = get r5
    v21:i32 = get r4
    jump b1(v21, v20, v19)
b1(v0:i32, v1:i32, v3:i32):
    v2:i32 = add v0, v1
    v4:i32 = load.32be [v3 + 16]  exit=s0
    v5:i32 = const 4
    v6:i32 = add v3, v5
    v8:i1 = cmp.ne v6, v17
    tick 4
    branch v8, b2(), b3()
b2():
    poll  exit=s1
    jump b1(v2, v4, v6)
b3():
    leave  exit=s2
s0: pc=0x80001004, cycles+1, r3=v3, r4=v2, r5=v1, others=clean
s1: pc=0x80001000, cycles+0, r3=v6, r4=v2, r5=v4, others=clean
s2: pc=0x80001010, cycles+0, r3=v6, r4=v2, r5=v4, others=clean
```

- **`b0` reads the guest registers once.** Inside the loop they are ordinary values, passed as block parameters.
- **`v4` is the whole load.** If it leaves the fast path, `s0` says how to rebuild the guest state: the pc of the load,
  one cycle that has run but not been added yet, and three registers. `r4` is `v2`, because the addition came first.
- **`others=clean` includes `r6`.** The region never writes it, so the guest state still holds it.

## Regions

A region is a graph of blocks with one entry, in SSA form with block parameters. A value has type `i1`, `i32` or `i64`.
Every operation has a defined result for every input: shifts take their amount modulo the width, and division by zero
gives a fixed answer (`ir.rs`). A guest that needs something else tests for it first. A condition (`i1`) can only be
combined with `and`, `or` and `xor`, tested for equality, selected and converted. Helpers do not take or return any.

The emulator describes its guest once, as plain data (`guest.rs`):

- **Registers:** name, type and offset in the emulator's state structure. Anything the guest can observe and a region
  can change is a register, except the pc, the pending branch of a delay slot and the cycle counter.
- **Memory spaces:** how to recognize plain memory, where it is, and its dirty and protection tables.
- **Helpers:** functions compiled code may call, with the registers each may change.

## Floating point

A floating-point value is its IEEE 754 bit pattern: single precision in an `i32`, double precision in an `i64`. So
registers, snapshots and memory need nothing new, and moving a value never changes it.

- **Rounding** is to nearest, ties to even. An operation that rounds otherwise says so in its name.
- **NaN:** the result is the first operand that is NaN, made quiet. If neither is, it is the negative default NaN. That
  is what x86-64 does, so it costs nothing there. AArch64's own rule differs slightly, so step 6 has to look at this
  again.
- **Conversion to an integer** gives the closest one if the number does not fit, and 0 for NaN.

A guest with other rules has to test for the cases that differ and leave them to the emulator, and likewise for other
rounding modes and exceptions. The R4300 decoder does **not** do so yet: it always rounds to nearest and records no
exceptions, which was enough to follow Smash Remix's own path.

## Registers, dirty and clean

The emulator's state structure is the guest state. Inside a region a register is **clean** if the guest state holds its
current value, and **dirty** if it may not.

- All registers are clean at the entry.
- A decoder writes registers through the builder, which makes them dirty. Nothing is stored at that point.
- `get` reads a register from the guest state. It must be clean.
- A register stays dirty until a helper call, a `sync` or an exit brings the state up to date.

So a store to the guest state exists only where an exit needs it, and the backend chooses where to put it.

A decoder can also choose to pass registers between blocks through the guest state. `sync` writes all dirty registers
back, and the builder's `reload` makes a block read its registers with `get`. Every way into such a block must end in a
`sync`. This is the better way so far, by [15% on game code](registers.md).

## Exits

Every operation that can leave the region names an entry in the exit table, a **snapshot**: the guest pc, the cycles
that have run but are not in the counter, and the value of every register that may be dirty. It describes the state
**before** the guest instruction, so the emulator can always run that instruction itself.

In a delay slot the pc is not enough. The snapshot then also has `next`, where the guest goes after the instruction at
the pc.

| Operation | Leaves when |
| --- | --- |
| `load`, `store` | the access leaves the fast path and the slow path asks to |
| `guard` | the condition is 0 |
| `poll` | cycles, including those pending in the snapshot, are past the deadline |
| `leave` | always. It ends a block |

After an exit the guest state is exact.

`leave` also says why: `jump`, `call` with the expected return address, `return`, or `stop` with a reason for the
emulator. The first three are hints for prediction. Treating all of them as `jump` is always correct.

## Memory

An access takes the fast path if it is naturally aligned and `address & check_mask == check_value`. It then touches host
memory at `address & offset_mask`. A store also needs a zero protection entry, and sets its dirty entry to 1. Byte order
belongs to the access, so one guest may use both.

Everything else goes to the emulator's **slow path**, which receives the exact state from the snapshot and either:

- **resumes**, giving the loaded value. It may change memory, add cycles or move the deadline, but not registers or the
  pc. Compiled code must therefore reload the counter and the deadline.
- **leaves**. It may then change anything, for example to raise a guest exception.

Guest accesses happen exactly as written: no pass may reorder, merge, split or drop them. One guest core would not
notice most such changes, but [several cores](memory-ordering.md) would.

Devices see exact cycle counts, because the snapshot's pending cycles are in the counter while they run.

## Cycles and polls

`tick` adds to the cycle counter. The builder adds up cycles within a block and places one `tick` at its end; exits
before that carry the difference.

`poll` is where a region gives control back for events and rollback. Two rules keep every way of running
the guest in step:

1. **The guest's path decides where polls are**, for example every backward branch. The interpreter polls at the same
   points. Region boundaries, compile levels and links never add or remove one.
2. **Events happen at polls.** An interrupt or a transfer by a device waits for the next poll, whichever way the guest
   is running.

Every loop must contain a poll. The verifier rejects a region without one. Loops through several regions are up to the
decoder: every guest loop must poll.

## Helpers

`call` brings the guest state up to date from its snapshot, then calls. The helper may read every register, add cycles,
move the deadline and change memory. It may change only the registers it declares, which are then read again with `get`.
A helper cannot leave the region. If it may need to, it returns a number, which a `cmp` and a `guard` test.

## Assumptions

`assume key == value` is a constant that holds only for now, such as a mode bit. Keys and values belong to the emulator.
The compiled region lists what it assumed. The emulator must not enter the region while any of it is false, and must end
the region at any instruction that could change it.

## What the emulator must do

1. Enter a region only at its entry pc, with an exact guest state and its assumptions true.
2. Discard a region when its guest code changes. A guest store that changes compiled code must **leave** from its slow
   path, never resume. The emulator then runs the store itself and continues in fresh code, exactly as an interpreter
   would. Protection entries send such stores to the slow path. Stores that only share a page with code may resume.
   If regions jump to each other, a region must also be unlinked before it stops being valid.
3. Keep the slow path and helper rules above.
4. Interpret with the same results, cycle counts and polls.

## Rules the verifier checks

- Every block is reachable, and nothing jumps to the entry block.
- Every value is defined once, before its uses, with matching types.
- Snapshots list registers in order. A register listed in one snapshot appears in every later one until a helper call or
  a `sync`.
- `get` never reads a register that may be dirty.
- Every loop polls.

The verifier cannot tell that a snapshot forgot a register that no earlier one listed. The random tests catch that.

## Size

A region grows in step with its guest code: each guest instruction adds a bounded number of instructions and register
maps, and each join adds at most one parameter per guest register. Removing redundant parameters stops after a fixed
number of rounds. What is left over is correct, only slower.

## Not tested yet

Guest code that changes. The harness in step 3 adds that. The toy guest in `tests/toy` covers everything else except
delay slots, which the MIPS programs in `dragoon-mips` cover.

## Not in version 0

- **Merged address checks.** They come next, because checking loads alone costs [15% of run
  time](x64.md#what-is-left-to-gain). The plan is Poyo's: one check covers a group of accesses, and has no exit of its
  own. If it fails, each access takes its normal path, so exits stay exact.
- **Carry and overflow, other rounding modes and floating-point exceptions.** They need real guests to shape them.
- **Entry and link convention.** Each backend has its own. See [decisions.md](decisions.md#one-entry-convention).
- **Several guest cores.** See [memory-ordering.md](memory-ordering.md).
- **Registers carried across links.** An optional experiment.
- **The C API.** `guest.rs` and the tables hold only plain data, ready for it.
