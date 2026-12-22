//! What decoders share: which code becomes a region, and how its blocks pass registers on.

use crate::{Builder, ir::Block};

/// How a decoder chooses a region.
#[derive(Clone, Copy, Debug)]
pub struct Shape {
    /// The most guest instructions in it.
    pub size: usize,
    /// Whether to follow branches. If not, a region is one basic block.
    pub follow: bool,
    /// Where registers stay in host registers from one block to the next.
    pub live: Live,
}

/// Where registers stay in host registers from one block to the next. Elsewhere every block writes changed ones back to the
/// guest state, and the next one reads what it needs. `docs/registers.md` compares the three.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Live {
    /// Not at all.
    Nowhere,
    /// Within the innermost loops.
    Loops,
    /// In the whole region.
    Everywhere,
}

/// Ends blocks as a [`Live`] says.
#[derive(Debug)]
pub struct Jumps {
    live: Live,
    /// The innermost loops, each by the pcs of its first and last instruction.
    loops: Vec<(u64, u64)>,
}

impl Jumps {
    /// For a region with these branches that do not go forward, each given by the pcs of its target and of the last
    /// instruction before that runs. Code between the two counts as the loop.
    pub fn new(live: Live, back: impl IntoIterator<Item = (u64, u64)>) -> Self {
        let mut all: Vec<(u64, u64)> = if live == Live::Loops { back.into_iter().collect() } else { vec![] };
        // By start, the longest first. A loop is an innermost one if the next with another start is not inside it.
        all.sort_unstable_by_key(|l| (l.0, std::cmp::Reverse(l.1)));
        all.dedup_by_key(|l| l.0);
        let mut loops: Vec<(u64, u64)> = vec![];
        for l in all.into_iter().rev() {
            if loops.last().is_none_or(|inner| inner.1 > l.1) {
                loops.push(l);
            }
        }
        Self { live, loops }
    }

    /// Goes from the instruction at `from` to `block`, which starts at `to`.
    pub fn go(&self, b: &mut Builder, from: u64, to: u64, block: Block) {
        if self.live != Live::Everywhere {
            let around = |pc: u64| self.loops.iter().find(|l| (l.0..=l.1).contains(&pc));
            let inside = around(to);
            if inside.is_none() || inside != around(from) {
                b.sync();
            }
            if inside.is_none() {
                b.reload(block);
            }
        }
        b.jump(block);
    }
}

#[test]
fn only_innermost_loops_count() {
    let back = [(10, 90), (20, 30), (20, 40), (50, 60), (55, 70), (80, 80)];
    let loops = Jumps::new(Live::Loops, back).loops;
    assert_eq!(loops, [(80, 80), (55, 70), (50, 60), (20, 40)]);
}
