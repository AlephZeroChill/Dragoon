//! Tables by pc. Decoding looks them up several times for every instruction, so the hash is a quick one.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

/// A map.
pub type Map<K, V> = HashMap<K, V, BuildHasherDefault<Quick>>;
/// A set.
pub type Set<K> = HashSet<K, BuildHasherDefault<Quick>>;

/// A map by pc that is never slow to grow. When a map is full, it moves everything to a larger one at once, which takes more
/// than 100 ms with some million entries. So this is many small ones.
#[derive(Debug)]
pub struct Parts<K, V>(Box<[Map<K, V>]>);

impl<K, V> Default for Parts<K, V> {
    fn default() -> Self {
        Self((0..PARTS).map(|_| Map::default()).collect())
    }
}

/// How many. A power of two.
const PARTS: usize = 1024;

impl<K, V> Parts<K, V> {
    /// The map with everything about this pc. Instructions that follow each other are in different ones.
    pub fn at(&self, pc: u64) -> &Map<K, V> {
        &self.0[part(pc)]
    }

    /// The same, to change it.
    pub fn at_mut(&mut self, pc: u64) -> &mut Map<K, V> {
        &mut self.0[part(pc)]
    }

    /// Everything, in no order.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.0.iter().flatten()
    }
}

fn part(pc: u64) -> usize {
    // Some guests' instructions have four bytes, and regions often begin at round numbers.
    (pc >> 2 ^ pc >> 12) as usize % PARTS
}

/// Mixes numbers. Bytes do not occur in the keys of these tables.
#[derive(Clone, Copy, Default)]
pub struct Quick(u64);

impl Hasher for Quick {
    fn write(&mut self, bytes: &[u8]) {
        bytes.iter().for_each(|&b| self.write_u64(b.into()));
    }
    fn write_u32(&mut self, x: u32) {
        self.write_u64(x.into());
    }
    fn write_u64(&mut self, x: u64) {
        self.0 = (self.0.rotate_left(5) ^ x).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
    fn finish(&self) -> u64 {
        // The tables use the lowest and the highest bits. The product is good in the upper half only.
        self.0.rotate_left(26)
    }
}

#[test]
fn parts_stay_small() {
    let mut all = Parts::default();
    // Every fourth instruction of a large program, and a function at every 256 bytes.
    let pcs = || (0..1 << 20).map(|i| 0x71_0000_0000 + i * 16).chain((0..1 << 16).map(|i| 0x72_0000_0004 + i * 256));
    pcs().for_each(|pc| _ = all.at_mut(pc).insert(pc, !pc));
    assert!(pcs().all(|pc| all.at(pc).get(&pc) == Some(&!pc)));
    assert_eq!(all.iter().count(), (1 << 20) + (1 << 16));
    assert!(all.0.iter().all(|part| part.len() < 8 * all.iter().count() / PARTS));
}
