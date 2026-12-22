//! Real game code: states captured in Greedent64 in the middle of a frame, and its log of what followed.
//!
//! `tools/profile/greedent64` says how to capture them.

use crate::r4300::*;
use dragoon_runtime::NO_NEXT;

/// One line of the log: where Greedent64 entered compiled code, and what the registers were.
#[derive(Clone, Copy)]
struct Dispatch {
    pc: u64,
    cycles: u64,
    hash: u64,
}

fn words(bytes: &[u8]) -> Vec<u64> {
    bytes.as_chunks().0.iter().map(|&b| u64::from_le_bytes(b)).collect()
}

/// A captured state: the emulator, the cycle of the next event, and the place in the log.
pub fn load(path: &str) -> Option<(Emu, u64, usize)> {
    let file = std::fs::read(path).ok()?;
    let head = words(&file[..103 * 8]);
    let mut e = Emu::new();
    e.fill(&words(&file[103 * 8..]));
    let s = &mut e.s;
    s.regs.copy_from_slice(&head[..34]);
    s.fpr.copy_from_slice(&head[34..66]);
    s.fcr31 = head[66];
    s.flush = State::flushes(s.fcr31);
    s.cop0.copy_from_slice(&head[67..99]);
    (s.pc, s.cycles, s.next) = (head[99], head[100], NO_NEXT);
    Some((e, head[101], head[102] as usize))
}

/// The same hash the capture makes.
pub fn hash(s: &State) -> u64 {
    let mix = |h: u64, x: &u64| (h ^ x).wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(29);
    s.regs.iter().chain(&s.fpr).fold(0, mix)
}

pub fn check(prefix: &str) {
    let log: Vec<Dispatch> = words(&std::fs::read(format!("{prefix}.dispatch")).unwrap())
        .as_chunks()
        .0
        .iter()
        .map(|&[pc, cycles, hash]| Dispatch { pc, cycles, hash })
        .collect();
    for i in 0.. {
        let Some((mut e, event, at)) = load(&format!("{prefix}.{i:03}.state")) else { break };
        let (s, from) = (&mut e.s, log[at]);
        assert_eq!((hash(s), s.pc), (from.hash, from.pc), "the capture disagrees with itself");
        let (mut same, mut late, mut why) = (0, 0, "the log ends".to_owned());
        for d in &log[at + 1..] {
            // Greedent64 counts more cycles in the few places it interprets, so only the pc and the registers must agree.
            // A state cannot come back with every register equal, or the game would hang.
            let before = s.cycles;
            while s.odd == 0 && s.cycles < d.cycles && (s.cycles == before || s.pc != d.pc || hash(s) != d.hash) {
                s.step();
            }
            if s.odd != 0 || s.pc != d.pc || hash(s) != d.hash {
                let odd = if s.odd != 0 { "a device or an unknown instruction" } else { "different" };
                why = format!("{odd} at {:x}, log has {:x}", s.pc as u32, d.pc as u32);
                break;
            }
            late += usize::from(s.cycles != d.cycles);
            s.cycles = d.cycles;
            same += 1;
        }
        let (ran, event) = (s.cycles - from.cycles, event as i64 - from.cycles as i64);
        println!("{i:3}: {same:6} dispatches the same, {late:3} late; ran {ran:7} cycles, event at {event:7}; {why}");
    }
}

/// Prints what the interpreter runs from one cycle to another.
pub fn trace(prefix: &str, state: &str, from: u64, to: u64) {
    let (mut e, _, _) = load(&format!("{prefix}.{state}.state")).unwrap();
    let start = e.s.cycles;
    while e.s.cycles < start + to {
        let (pc, at) = (e.s.pc, e.s.cycles - start);
        e.s.step();
        if at >= from {
            println!("+{at} {:x}", pc as u32);
        }
    }
}

/// What the benchmark runs: from each state to shortly before something the emulator would have to help with.
pub fn programs(prefix: &str, only: &[String]) -> Vec<(String, Emu)> {
    let mut programs = vec![];
    let mut covered = 0;
    for i in 0.. {
        let Some((mut e, event, _)) = load(&format!("{prefix}.{i:03}.state")) else { break };
        let start = e.s.cycles;
        // Long enough to say something, not inside the last one, and not the idle loop.
        while e.s.odd == 0 && e.s.cycles < start + 100_000 && e.s.pc as u32 & !7 != IDLE {
            e.s.step();
        }
        let _ = event;
        let end = e.s.cycles;
        if end < start + 10_000 || start < covered {
            continue;
        }
        covered = end;
        let (mut e, _, _) = load(&format!("{prefix}.{i:03}.state")).unwrap();
        e.s.deadline = end - 200;
        if only.is_empty() || only.contains(&i.to_string()) {
            programs.push((format!("state {i}"), e));
        }
    }
    programs
}

/// Smash's idle loop.
const IDLE: u32 = 0x8000_0840;
