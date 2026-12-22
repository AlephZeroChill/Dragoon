//! What would repeatable parallel guest cores cost? A model for docs/memory-ordering.md, not part of the library.
//!
//! Three guest cores run in rounds. During a round each works on its own copy of memory and keeps the old contents of
//! every 64-byte line it first writes. At the end each core undoes its own writes, then applies everyone's changed bytes
//! in core order, so all copies are equal again whatever the host's timing was.
//!
//! usage: rustc --edition 2024 -O -C target-cpu=native tools/rounds/main.rs -o build/rounds && build/rounds

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicUsize, Ordering::*};
use std::time::Instant;

const MEM: usize = 32 << 20;
const LINE: usize = 64;
const LINES: usize = MEM / LINE;
/// Work per frame of each guest core in ms, from a recorded Wii U battle.
const SHARE: [f64; 3] = [1.05, 2.61, 1.13];
const FRAMES: usize = 40;

struct Core {
    mem: Vec<u8>,
    seen: Vec<u8>,
    log: Vec<(u32, [u8; LINE], [u8; LINE])>,
    acc: u64,
    rng: u64,
}
struct Shared([UnsafeCell<Core>; 3]);
unsafe impl Sync for Shared {}

#[derive(Default)]
struct Barrier(AtomicUsize, AtomicUsize);
impl Barrier {
    fn wait(&self) {
        let turn = self.1.load(Relaxed);
        if self.0.fetch_add(1, AcqRel) == 2 {
            self.0.store(0, Relaxed);
            self.1.store(turn + 1, Release);
        } else {
            while self.1.load(Acquire) == turn {
                std::hint::spin_loop();
            }
        }
    }
}

fn next(r: &mut u64) -> u64 {
    *r ^= *r << 13;
    *r ^= *r >> 7;
    *r ^= *r << 17;
    *r
}

/// One core's work in one round: mostly loads from a small hot area, some from everywhere, and stores to `lines` lines, a
/// tenth of which all cores write. `log` is off when the cores take turns on one copy of memory.
#[inline(always)]
fn work(c: &mut Core, mem: *mut u8, id: usize, round: usize, ops: usize, lines: usize, log: bool) {
    let (mut acc, mut rng) = (c.acc, c.rng);
    for i in 0..ops {
        let r = next(&mut rng);
        let at =
            if r & 15 == 0 { (r >> 8) as usize % (MEM / 8) } else { (r >> 8) as usize % (32 << 10) + (id * 64 << 10) };
        acc = acc.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ unsafe { *(mem as *const u64).add(at) };
        if i & 3 == 0 && lines > 0 {
            let pick = (r >> 40) as usize % lines;
            let area = if pick * 10 < lines { 0 } else { 1 + id };
            let line = (area * 97_003 + round * 131 + pick) % LINES;
            let p = unsafe { mem.add(line * LINE) };
            if log && c.seen[line] == 0 {
                c.seen[line] = 1;
                c.log.push((line as u32, unsafe { *(p as *const [u8; LINE]) }, [0; LINE]));
            }
            unsafe { *(p as *mut u32).add((r >> 60) as usize) = acc as u32 };
        }
    }
    (c.acc, c.rng) = (acc, rng);
}

/// Records the new contents of the lines this core wrote.
fn publish(c: &mut Core) {
    for (line, _, new) in &mut c.log {
        c.seen[*line as usize] = 0;
        new.copy_from_slice(&c.mem[*line as usize * LINE..][..LINE]);
    }
}

/// Brings copy `mem` up to date, given that core `id` wrote it.
fn commit(mem: *mut u8, id: usize, logs: [&[(u32, [u8; LINE], [u8; LINE])]; 3]) {
    let at = |line: u32| unsafe { &mut *(mem.add(line as usize * LINE) as *mut [u8; LINE]) };
    logs[id].iter().for_each(|(line, old, _)| *at(*line) = *old);
    for (line, old, new) in logs.into_iter().flatten() {
        let to = at(*line);
        for i in 0..LINE {
            to[i] = if new[i] != old[i] { new[i] } else { to[i] };
        }
    }
}

fn fresh() -> Shared {
    let core = |id: u64| Core {
        mem: (0..MEM).map(|i| (i as u64).wrapping_mul(0x9e37_79b9) as u8).collect(),
        seen: vec![0; LINES],
        log: Vec::with_capacity(1 << 14),
        acc: id,
        rng: 0x1234_5678 + id,
    };
    Shared([0, 1, 2].map(|i| UnsafeCell::new(core(i))))
}

fn hash(s: &Shared) -> [u64; 3] {
    [0, 1, 2].map(|i| {
        let c = unsafe { &*s.0[i].get() };
        c.mem
            .chunks(8)
            .fold(0, |h: u64, b| (h ^ u64::from_le_bytes(b.try_into().unwrap())).wrapping_mul(0x100_0000_01b3))
    })
}

#[derive(Clone, Copy, PartialEq)]
enum How {
    /// All cores on one host thread and one copy of memory, as rollback works today.
    Turns,
    /// Rounds, on three host threads.
    Parallel,
    /// The same rounds on one host thread.
    OneThread,
}

/// Mean ms per frame, and the state at the end.
fn run(how: How, rounds: usize, ops: [usize; 3], lines: [usize; 3]) -> (f64, [u64; 3], [u64; 3]) {
    let s = fresh();
    let all = |id: usize| unsafe { &mut *s.0[id].get() };
    let n = FRAMES * rounds;
    let start = Instant::now();
    match how {
        How::Turns => {
            let mem = all(0).mem.as_mut_ptr();
            for r in 0..n {
                (0..3).for_each(|i| work(all(i), mem, i, r, ops[i] / rounds, lines[i], false));
            }
        }
        How::OneThread => {
            for r in 0..n {
                for i in 0..3 {
                    let mem = all(i).mem.as_mut_ptr();
                    work(all(i), mem, i, r, ops[i] / rounds, lines[i], true);
                    publish(all(i));
                }
                (0..3).for_each(|i| {
                    commit(all(i).mem.as_mut_ptr(), i, [0, 1, 2].map(|j| &*unsafe { &*s.0[j].get() }.log))
                });
                (0..3).for_each(|i| all(i).log.clear());
            }
        }
        How::Parallel => {
            let b = Barrier::default();
            std::thread::scope(|t| {
                for i in 0..3 {
                    let (s, b) = (&s, &b);
                    t.spawn(move || {
                        let core = |j: usize| s.0[j].get();
                        for r in 0..n {
                            // Only this thread touches core i here.
                            unsafe {
                                let mem = (*core(i)).mem.as_mut_ptr();
                                work(&mut *core(i), mem, i, r, ops[i] / rounds, lines[i], true);
                                publish(&mut *core(i));
                            }
                            b.wait();
                            // The logs are read-only here, and each thread writes only its own copy of memory.
                            unsafe {
                                let mem = (&raw mut (*core(i)).mem).as_mut().unwrap().as_mut_ptr();
                                commit(mem, i, [0, 1, 2].map(|j| (*(&raw const (*core(j)).log)).as_slice()));
                            }
                            b.wait();
                            unsafe { (*core(i)).log.clear() };
                        }
                    });
                }
            });
        }
    }
    let ms = start.elapsed().as_secs_f64() * 1e3 / FRAMES as f64;
    (ms, hash(&s), [0, 1, 2].map(|i| all(i).acc))
}

fn main() {
    let total: f64 = SHARE.iter().sum();
    let ideal = total / SHARE[1];
    // Find how many operations take as long as the recorded frame.
    let probe = SHARE.map(|s| (s * 200_000.0) as usize);
    let (ms, ..) = run(How::Turns, 100, probe, [8; 3]);
    let ops = probe.map(|p| (p as f64 * total / ms) as usize);
    println!("speedup over taking turns (perfect: {ideal:.2}); columns: MiB written per frame, all cores together");
    println!("{:>16} {:>9} {:>9} {:>9} {:>9}", "rounds per frame", "0.25", "1", "4", "16");
    for rounds in [25, 50, 100, 200, 400, 800, 1600] {
        print!("{rounds:>16}");
        for mib in [0.25, 1.0, 4.0, 16.0] {
            let lines = SHARE.map(|s| ((mib * 1048576.0 / 64.0 * s / total / rounds as f64) as usize).max(1));
            let mut best = [f64::MAX; 2];
            let mut ends = vec![];
            for _ in 0..3 {
                best[0] = best[0].min(run(How::Turns, rounds, ops, lines).0);
                let (ms, h, a) = run(How::Parallel, rounds, ops, lines);
                best[1] = best[1].min(ms);
                ends.push((h, a));
            }
            let (_, h, a) = run(How::OneThread, rounds, ops, lines);
            ends.push((h, a));
            assert!(ends.iter().all(|e| *e == ends[0]) && h[0] == h[1] && h[1] == h[2], "not repeatable");
            print!(" {:>9.2}", best[0] / best[1]);
        }
        println!();
    }
    println!("every parallel run ended in the same state as the same rounds on one thread");
}
