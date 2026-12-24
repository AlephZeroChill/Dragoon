//! Random functions that call each other, also through stubs as between modules, and jump to the cases of a `switch`.

use crate::machine::{Ram, State};
use dragoon_ir::hash::Map;
use dragoon_testing::Rng;

/// Code, and what the decoder may know besides.
#[derive(Default)]
pub struct Modules {
    pub code: Map<u64, u32>,
    /// The tables of the switches.
    pub data: Map<u64, u32>,
    /// Where each `switch` jumps, and its cases.
    pub switches: Vec<(u64, Vec<u64>)>,
}

/// One or more instructions that are only entered at the first.
#[derive(Clone, Copy)]
enum Item {
    Add,
    /// The function, or its stub: see [`Places`].
    Call(usize),
    Go(usize),
    /// To another item of the function.
    IfZero(usize),
    IfLess(usize),
    Switch([usize; 4]),
    Return,
}

impl Item {
    fn size(&self) -> u64 {
        match self {
            Self::IfLess(_) => 2,
            Self::Switch(_) => 9,
            _ => 1,
        }
    }
}

/// Where the items of each function are, and after all functions their stubs.
type Places = Vec<Vec<u64>>;

fn function(rng: &mut Rng, functions: u64) -> Vec<Item> {
    let others = 1 + rng.below(6);
    let other = |rng: &mut Rng| rng.below(2 * functions) as usize;
    let near = |rng: &mut Rng| rng.below(others + 1) as usize;
    let mut items: Vec<_> = (0..others)
        .map(|_| match rng.below(9) {
            0..2 => Item::Add,
            2..5 => Item::Call(other(rng)),
            5 => Item::Go(other(rng)),
            6 => Item::IfZero(near(rng)),
            7 => Item::IfLess(near(rng)),
            _ => Item::Switch(std::array::from_fn(|_| near(rng))),
        })
        .collect();
    items.push(if rng.below(4) == 0 { Item::Go(other(rng)) } else { Item::Return });
    items
}

/// The distance in words, for so many bits of an instruction.
fn words(from: u64, to: u64, bits: u32) -> u32 {
    (to.wrapping_sub(from) >> 2) as u32 & ((1 << bits) - 1)
}

/// `adrp`
fn page(at: u64, to: u64, d: u32) -> u32 {
    let pages = (to >> 12).wrapping_sub(at >> 12) as u32;
    0x9000_0000 | (pages & 3) << 29 | (pages >> 2 & 0x7_ffff) << 5 | d
}

impl Modules {
    /// Puts what the code loads into the memory: the addresses for the stubs, and the tables of the switches. The guest is at
    /// one of the functions then.
    pub fn new(rng: &mut Rng, ram: &mut Ram, start: &mut State) -> Self {
        let count = 2 + rng.below(4) as usize;
        let functions: Vec<_> = (0..count).map(|_| function(rng, count as u64)).collect();
        // First a place for everything, in any order.
        let mut order: Vec<_> = (0..2 * count).collect();
        (1..order.len()).for_each(|i| order.swap(i, rng.below(i as u64 + 1) as usize));
        // The code is on either side of the memory.
        let (mut places, mut at) = (Places::new(), ram.start() + 0x2_0000 - 0x4_0000 * rng.below(2));
        places.resize(2 * count, vec![]);
        for i in order {
            at += rng.below(4) * 4;
            for size in functions.get(i).map_or(vec![4], |f| f.iter().map(Item::size).collect()) {
                places[i].push(at);
                at += 4 * size;
            }
        }

        let mut all = Self::default();
        // Every stub and every switch gets 16 bytes of memory.
        let mut data = (0x100 + rng.below(0x40) as usize * 8..).step_by(16);
        for i in 0..count {
            let (offset, at) = (data.next().unwrap(), places[count + i][0]);
            ram.0[offset..][..8].copy_from_slice(&places[i][0].to_le_bytes());
            let slot = ram.start() + offset as u64;
            let low = (slot & 0xfff) as u32;
            // adrp x16; ldr x17,[x16,low]; add x16,x16,low; br x17
            all.put(at, &[page(at, slot, 16), 0xf940_0211 | low << 7, 0x9100_0210 | low << 10, 0xd61f_0220]);
        }
        for (items, own) in functions.iter().zip(&places) {
            for (item, &at) in items.iter().zip(own) {
                let [d, n] = std::array::from_fn(|_| rng.below32(8));
                match *item {
                    // Of one of the first registers, or what a stub leaves behind.
                    Item::Add => {
                        let n = rng.pick(&[n, n, 16, 17]);
                        all.put(at, &[0x9100_0000 | rng.below32(9) << 10 | n << 5 | d]);
                    }
                    Item::Call(f) => all.put(at, &[0x9400_0000 | words(at, places[f][0], 26)]),
                    Item::Go(f) => all.put(at, &[0x1400_0000 | words(at, places[f][0], 26)]),
                    Item::IfZero(i) => all.put(at, &[0xb400_0000 | words(at, own[i], 19) << 5 | n]),
                    // cmp xn, xd; b.lt
                    Item::IfLess(i) => {
                        all.put(at, &[0xeb00_001f | d << 16 | n << 5, 0x5400_000b | words(at + 4, own[i], 19) << 5]);
                    }
                    Item::Switch([other, cases @ ..]) => {
                        let offset = data.next().unwrap();
                        let table = ram.start() + offset as u64;
                        let to = cases.map(|i| own[i]);
                        for (i, to) in to.iter().enumerate() {
                            let by = to.wrapping_sub(table) as u32;
                            ram.0[offset + 4 * i..][..4].copy_from_slice(&by.to_le_bytes());
                            all.data.insert(table + 4 * i as u64, by);
                        }
                        // and x8,xn,#7; cmp w8,#2; b.hi; adrp x9; add xd,xd,#1; add x9,x9; ldrsw x8,[x9,x8,lsl #2];
                        // add x8,x8,x9; br x8
                        let code = [
                            0x9240_0808 | n << 5,
                            0x7100_091f,
                            0x5400_0008 | words(at + 8, own[other], 19) << 5,
                            page(at + 12, table, 9),
                            0x9100_0400 | d << 5 | d,
                            0x9100_0129 | ((table & 0xfff) as u32) << 10,
                            0xb8a8_7928,
                            0x8b09_0108,
                            0xd61f_0100,
                        ];
                        all.put(at, &code);
                        all.switches.push((at + 32, to.to_vec()));
                    }
                    Item::Return => all.put(at, &[0xd65f_03c0]),
                }
            }
        }
        start.pc = places[rng.below(count as u64) as usize][0];
        start.x[30] = places[rng.below(count as u64) as usize][0];
        start.deadline = rng.below(400);
        // Some registers have few bits, or all branches would go the same way.
        (0..8).filter(|_| rng.below(2) == 0).collect::<Vec<_>>().into_iter().for_each(|i| start.x[i] &= 7);
        all
    }

    fn put(&mut self, at: u64, words: &[u32]) {
        words.iter().zip((at..).step_by(4)).for_each(|(&w, pc)| _ = self.code.insert(pc, w));
    }
}
