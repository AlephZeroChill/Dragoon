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
