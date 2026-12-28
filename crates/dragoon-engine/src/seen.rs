use dragoon_ir::ir::{Note, Spot};
use dragoon_runtime::os::{PAGE, Sparse};
use std::ops::Range;
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};

/// What of the guest's code has run, by [`Spot`]: a byte for each instruction, where compiled code sets a bit for each side.
#[derive(Debug)]
pub(crate) struct Seen {
    bytes: Sparse,
    start: u64,
    count: u64,
    shift: u8,
}

impl Seen {
    /// For `count` instructions, in this range if there is room.
    pub(crate) fn new(start: u64, count: u64, shift: u8, range: Range<usize>) -> Self {
        let size = usize::try_from(count).expect("too many instructions").next_multiple_of(PAGE).max(PAGE);
        let bytes = Sparse::within(range, size).unwrap_or_else(|| Sparse::new(size));
        Self { bytes, start, count, shift }
    }

    pub(crate) fn bytes(&self) -> *mut u8 {
        self.bytes.start()
    }

    /// What is to be set for a block that has not run before, as far as anybody knows.
    pub(crate) fn missing(&self, spot: Spot) -> Option<Note> {
        let i = spot.pc.wrapping_sub(self.start) >> self.shift;
        let byte = self.bytes().wrapping_add(i as usize);
        let new = i < self.count && unsafe { AtomicU8::from_ptr(byte) }.load(Relaxed) >> spot.side & 1 == 0;
        new.then_some(Note { byte: byte as usize, bit: spot.side })
    }
}

/// Optional per-instruction profile weights for intra-region block layout: one byte per instruction.
///
/// - Low 4 bits (`0..=15`): log-scale hotness (`0` = unprofiled; `1..=15` covers `1..=2^30` in 4x steps,
///   decoded as `16 << (hot - 1)`).
/// - High 4 bits (`0..=15`): branch taken-side fraction (`0` = unknown, `1..=15` -> `side 1` gets
///   `bias/16`, `side 2` gets `(16 - bias)/16`).
#[derive(Debug)]
pub(crate) struct Weights {
    bytes: Sparse,
    start: u64,
    count: u64,
    shift: u8,
}

impl Weights {
    pub(crate) fn new(start: u64, count: u64, shift: u8) -> Self {
        let size = usize::try_from(count).expect("too many instructions").next_multiple_of(PAGE).max(PAGE);
        Self { bytes: Sparse::new(size), start, count, shift }
    }

    pub(crate) fn bytes(&self) -> *mut u8 {
        self.bytes.start()
    }

    /// Encodes raw `(side0, side1, side2)` execution counts into one profile weight byte.
    #[cfg(test)]
    pub(crate) fn encode(c0: u32, c1: u32, c2: u32) -> u8 {
        let total = if c1 > 0 || c2 > 0 { c1.saturating_add(c2) } else { c0 };
        if total == 0 {
            return 0;
        }
        let hot = (1 + (31 - total.leading_zeros()) / 2).min(15) as u8;
        let bias = if c1 > 0 || c2 > 0 {
            let t = u64::from(c1) + u64::from(c2);
            ((u64::from(c1) * 16 + t / 2) / t).clamp(1, 15) as u8
        } else {
            0
        };
        (bias << 4) | hot
    }

    /// Decodes the relative execution weight (`0` = unprofiled, `1..=262144`) for `spot`.
    pub(crate) fn weight(&self, spot: Spot) -> u32 {
        let i = spot.pc.wrapping_sub(self.start) >> self.shift;
        if i >= self.count {
            return 0;
        }
        let byte = self.bytes().wrapping_add(i as usize);
        let b = unsafe { AtomicU8::from_ptr(byte) }.load(Relaxed);
        let hot = b & 0x0f;
        if hot == 0 {
            return 0;
        }
        let unit = 1u32 << (hot - 1);
        let bias = b >> 4;
        match spot.side {
            0 => unit * 16,
            1 if bias != 0 => unit * u32::from(bias),
            2 if bias != 0 => unit * u32::from(16 - bias),
            1 | 2 => unit * 16,
            _ => 0,
        }
    }
}

/// Optional per-spot 32-bit execution counters (`3 * count` `u32`s) for recording a dynamic profile.
#[derive(Debug)]
pub(crate) struct ProfileCounts {
    bytes: Sparse,
    start: u64,
    count: u64,
    shift: u8,
}

impl ProfileCounts {
    pub(crate) fn new(start: u64, count: u64, shift: u8) -> Self {
        let total_bytes = usize::try_from(count)
            .ok()
            .and_then(|c| c.checked_mul(3 * size_of::<u32>()))
            .expect("too many instructions for profile counts")
            .next_multiple_of(PAGE)
            .max(PAGE);
        Self { bytes: Sparse::new(total_bytes), start, count, shift }
    }

    pub(crate) fn ptr(&self) -> *mut u32 {
        self.bytes.start().cast()
    }

    pub(crate) fn counter(&self, spot: Spot) -> Option<usize> {
        let i = spot.pc.wrapping_sub(self.start) >> self.shift;
        if i < self.count && spot.side < 3 {
            let idx = (i as usize) * 3 + usize::from(spot.side);
            Some(self.ptr().wrapping_add(idx) as usize)
        } else {
            None
        }
    }
}

#[test]
fn each_side_has_its_own_mark() {
    let (start, count) = (0x8000, 100);
    let seen = Seen::new(start, count, 2, 0..0);
    let missing = |pc| [0, 1, 2].map(|side| seen.missing(Spot { pc, side }));
    unsafe { seen.bytes().add(5).write(0b010) };
    let byte = seen.bytes() as usize + 5;
    assert_eq!(missing(start + 20), [Some(Note { byte, bit: 0 }), None, Some(Note { byte, bit: 2 })]);
    // There are no bytes for code elsewhere.
    assert_eq!([start - 4, start + count * 4].map(missing), [[None; 3]; 2]);
    assert!(missing(start + count * 4 - 4).iter().all(Option::is_some));
}

#[test]
fn weights_decode_hotness_and_branch_bias() {
    let (start, count) = (0x8000, 64);
    let w = Weights::new(start, count, 2);
    // Heavily taken branch: 950 vs 50
    let enc = Weights::encode(0, 950, 50);
    unsafe { w.bytes().add(4).write(enc) };
    let pc = start + 16;
    let w1 = w.weight(Spot { pc, side: 1 });
    let w2 = w.weight(Spot { pc, side: 2 });
    assert!(w1 > w2 * 10, "expected strong side-1 preference, got {w1} vs {w2}");
    // Unprofiled spot returns 0.
    assert_eq!(w.weight(Spot { pc: start + 20, side: 0 }), 0);
    assert_eq!(w.weight(Spot { pc: start + count * 4, side: 0 }), 0);
}
