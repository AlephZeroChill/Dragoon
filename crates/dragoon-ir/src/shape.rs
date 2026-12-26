//! What decoders share: which code becomes a region, and how its blocks pass registers on.

use crate::hash::{Map, Set};
use crate::{Builder, ir::Block};
use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap};

/// How a decoder chooses a region.
#[derive(Clone, Copy, Debug)]
pub struct Shape {
    /// The most guest instructions in it.
    pub size: usize,
    /// Whether to follow branches. If not, a region is one basic block, and leaves even if it goes to itself.
    pub follow: bool,
    /// Where registers stay in host registers from one block to the next.
    pub live: Live,
    /// The most guest instructions in a function that is compiled into its callers. None are if this is 0.
    pub inline: usize,
    /// Whether a region has several entries. The code after a call then belongs to it too, and can be entered when the called
    /// function returns. So can loops, for coming back after an event. Without this, each such place needs a region of its
    /// own, which has most of the same code. Not with [`Live::Everywhere`].
    pub entries: bool,
    /// Whether blocks where several internal paths join also become entries (useful when cycle-deadline events frequently
    /// resume inside loops; off when cycles are uncounted so merged checks dominate across branches).
    pub join_entries: bool,
}

impl Shape {
    /// The fastest one in the benchmarks (`docs/registers.md`).
    pub const BEST: Self =
        Self { size: 1024, follow: true, live: Live::Loops, inline: 32, entries: true, join_entries: true };
}

/// Where registers stay in host registers from one block to the next. Elsewhere every block writes changed ones back to the
/// guest state, and the next one reads what it needs. In any case, a block that only one other goes to is like a part of that
/// one. `docs/registers.md` compares the three.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Live {
    /// Not at all.
    Nowhere,
    /// Within the innermost loops that are not too long.
    Loops,
    /// In the whole region.
    Everywhere,
}

/// The longest loop that [`Live::Loops`] counts, in bytes of guest code. Longer ones have more registers than the host, and
/// games leave them after few rounds.
const LONGEST: u64 = 128;

/// The most calls inside each other that are compiled into one region.
const DEPTH: usize = 4;

/// The most entries of a region.
const ENTRIES: usize = 256;

/// A place in a region.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Place {
    /// Which copy of the code there: 0 is the region's own, each of the others is a function where it is called.
    pub copy: u32,
    /// The pc.
    pub pc: u64,
}

/// What an instruction leads to.
#[derive(Clone, Default, Debug)]
pub struct Next {
    /// The instruction after it, if it is one that only goes there.
    pub plain: Option<u64>,
    /// Where it may jump to otherwise. Each is the start of a block.
    pub jumps: [Option<u64>; 2],
    /// The function it calls, if that is known.
    pub call: Option<u64>,
    /// Where the guest probably goes on after it has left the region here: behind a call, or behind an instruction that the
    /// emulator runs.
    pub back: Option<u64>,
    /// Whether it may return from a function.
    pub returns: bool,
    /// Whether it writes the register that holds the return address. For a call, that is after the call itself has done so,
    /// in its delay slot.
    pub relinks: bool,
    /// The pc of its delay slot, if it has one.
    pub slot: Option<u64>,
    /// Where it probably goes if it jumps to a computed address, such as the cases of a `switch`. The region leaves for them,
    /// but they are entries of it. This may be incomplete or wrong.
    pub cases: Vec<u64>,
}

/// What there is around a region.
pub struct Around<'a> {
    /// Whether another region starts at a pc. This one leaves there, or most code would be compiled several times. That does
    /// not count for functions in their callers: whether a function is called must not depend on what was compiled first.
    pub taken: &'a dyn Fn(u64) -> bool,
    /// More pcs that need a region. As long as there is room, they become entries of this one. Regions of their own would
    /// have most of the same code, if they are in the same function.
    pub wanted: &'a [u64],
}

impl Around<'_> {
    /// Nothing.
    pub const NONE: Around<'static> = Around { taken: &|_| false, wanted: &[] };
}

/// A function where it is called.
#[derive(Debug)]
struct Call {
    entry: u64,
    back: Place,
    /// Where the region's own code calls it, or the function that it is in.
    site: u64,
    depth: usize,
    /// Whether something in it writes the return address, or the call's delay slot does.
    relinked: bool,
}

/// A way from one block to another.
#[derive(Clone, Copy, Debug)]
struct Way {
    to: Place,
    /// The instruction it comes from, and the last that runs before `to`: that one or its delay slot.
    from: Place,
    last: u64,
}

/// The code of a region: its instructions, the blocks they make, and how those pass registers on.
#[derive(Debug)]
pub struct Outline {
    shape: Shape,
    inside: Set<Place>,
    starts: Vec<Place>,
    /// Where it can be entered. The first is the region's own.
    entries: Vec<u64>,
    /// Whether something in the region goes to its entry.
    again: bool,
    calls: Vec<Call>,
    /// The function compiled where this instruction calls it.
    copies: Map<Place, u32>,
    /// The blocks that only one way goes to.
    single: Set<Place>,
    /// The innermost loops: the copy, and the pcs of the first and last instruction.
    loops: Vec<(u32, u64, u64)>,
    /// What [`Next::cases`] gave and has no place in the region.
    rest: Vec<u64>,
}

impl Outline {
    /// The region that starts at `pc`. `next` tells what an instruction leads to, or nothing if it must not be compiled.
    pub fn new(shape: Shape, pc: u64, next: &dyn Fn(u64) -> Option<Next>, around: &Around) -> Self {
        let taken = around.taken;
        let entry = Place { copy: 0, pc };
        let mut o = Self {
            shape,
            inside: Set::default(),
            starts: vec![],
            entries: vec![pc],
            again: false,
            calls: vec![],
            copies: Map::default(),
            single: Set::default(),
            loops: vec![],
            rest: vec![],
        };
        let several = shape.entries && shape.follow && shape.live != Live::Everywhere;
        let (mut heads, mut ways, mut plain) = (BTreeSet::new(), vec![], vec![]);
        let mut small = Map::default();
        // The nearest code behind the entry comes first. So a piece of a large function has both sides of its branches. If it
        // had one side of many, each other side would become a region with mostly the same code.
        let mut todo = BinaryHeap::from([Reverse((0, entry))]);
        let from_entry = |o: &Self, at: Place| Reverse((o.site(at).wrapping_sub(entry.pc), at));
        // There is nothing to enter for code that must not be compiled.
        let free = |pc: u64| several && !taken(pc) && next(pc).is_some();
        for &pc in around.wanted.iter().filter(|&&pc| free(pc)) {
            if o.add_entry(pc) {
                heads.insert(Place { pc, ..entry });
                todo.push(from_entry(&o, Place { pc, ..entry }));
            }
        }
        while let Some(Reverse((_, at))) = todo.pop() {
            if o.inside.len() >= shape.size || o.inside.contains(&at) || at.copy == 0 && at != entry && taken(at.pc) {
                continue;
            }
            o.inside.insert(at);
            let Some(n) = next(at.pc) else { continue };
            let there = |pc| Place { pc, ..at };
            if let Some(to) = n.plain {
                if to <= at.pc {
                    // Blocks are ranges of pcs.
                    heads.insert(there(to));
                }
                plain.push(Way { to: there(to), from: at, last: at.pc });
                todo.push(from_entry(&o, there(to)));
            }
            let mut to: Vec<Place> = n.jumps.into_iter().flatten().map(there).collect();
            if let Some(call) = at.copy.checked_sub(1).map(|i| &mut o.calls[i as usize]) {
                call.relinked |= n.relinks || n.call.is_some();
                if n.returns {
                    to.push(call.back);
                }
            }
            let mut leaves = n.back.is_some();
            if let (Some(entry), Some(back)) = (n.call, n.back) {
                if o.inlines(at, entry) && *small.entry(entry).or_insert_with(|| is_small(shape.inline, entry, next)) {
                    let depth = o.depth(at) + 1;
                    let site = o.site(at);
                    o.calls.push(Call { entry, back: there(back), site, depth, relinked: n.relinks });
                    let copy = o.calls.len() as u32;
                    o.copies.insert(at, copy);
                    to.push(Place { copy, pc: entry });
                    leaves = false;
                } else {
                    // It leaves, unless something else makes the function part of the region.
                    ways.push(Way { to: there(entry), from: at, last: n.slot.unwrap_or(at.pc) });
                }
            }
            if let Some(mut back) = n.back.map(there).filter(|_| several && leaves) {
                // A function in its caller has no entries, as it is only there for this call. But it will return.
                while let Some(call) = back.copy.checked_sub(1) {
                    back = o.calls[call as usize].back;
                }
                if free(back.pc) {
                    o.add_entry(back.pc);
                    heads.insert(back);
                    todo.push(from_entry(&o, back));
                }
            }
            for pc in n.cases.into_iter().filter(|_| at.copy == 0) {
                if free(pc) && o.add_entry(pc) {
                    heads.insert(there(pc));
                    todo.push(from_entry(&o, there(pc)));
                }
                o.rest.push(pc);
            }
            // Without following, one that goes to the region's own entry leaves as well. A hook there wants to see that.
            for to in to.into_iter().filter(|_| shape.follow) {
                heads.insert(to);
                ways.push(Way { to, from: at, last: n.slot.unwrap_or(at.pc) });
                todo.push(from_entry(&o, to));
            }
        }

        // An instruction that is not a branch may go on to a block. If that is the entry, it needs a block too, or the code
        // there would be in two of them.
        if plain.iter().any(|w| w.to == entry) {
            heads.insert(entry);
        }
        heads.retain(|h| o.inside.contains(h));
        o.again = heads.contains(&entry);
        ways.extend(plain.into_iter().filter(|w| heads.contains(&w.to)));
        o.find_loops(&ways);
        if several && shape.join_entries {
            // Blocks that several ways go to, such as loops. They read what they need from the guest state anyway.
            let mut count: Map<Place, usize> = Map::default();
            for w in ways.iter().filter(|w| w.to.copy == 0 && heads.contains(&w.to)) {
                *count.entry(w.to).or_insert(0) += 1;
            }
            let middle = |at| o.around(at).is_some_and(|l| l.1 != at.pc);
            let shared = count.into_iter().filter(|c| c.1 > 1 && !middle(c.0)).map(|c| c.0.pc);
            // The region must not claim a place whose code it does not have. It would go there from there, forever.
            let mut more: Vec<u64> = shared.filter(|&pc| next(pc).is_some()).collect();
            more.sort_unstable();
            more.into_iter().for_each(|pc| _ = o.add_entry(pc));
        }
        o.entries.retain(|&pc| pc == entry.pc || heads.contains(&Place { pc, ..entry }));
        let entries: Set<u64> = o.entries.iter().copied().collect();
        o.rest.retain(|pc| !entries.contains(pc));
        o.order(entry, heads, &ways);
        o.shared(entry, &ways);
        o
    }

    /// Whether the region can be entered at `pc` now.
    fn add_entry(&mut self, pc: u64) -> bool {
        let there = self.entries.contains(&pc);
        if !there && self.entries.len() < ENTRIES {
            self.entries.push(pc);
            return true;
        }
        there
    }

    /// Where in the region's own code this is: for a function in its caller, the call.
    fn site(&self, at: Place) -> u64 {
        at.copy.checked_sub(1).map_or(at.pc, |i| self.calls[i as usize].site)
    }

    fn depth(&self, at: Place) -> usize {
        at.copy.checked_sub(1).map_or(0, |i| self.calls[i as usize].depth)
    }

    /// Whether the function at `entry` could be compiled into the code at `at`: not if that is part of it, or too deep.
    fn inlines(&self, at: Place, entry: u64) -> bool {
        let (depth, mut at, mut fresh) = (self.depth(at), at, true);
        while let Some(i) = at.copy.checked_sub(1) {
            let call = &self.calls[i as usize];
            fresh &= call.entry != entry;
            at = call.back;
        }
        self.shape.follow && fresh && depth < DEPTH
    }

    /// Orders the blocks so that each comes after one that goes to it, if there is any but itself.
    fn order(&mut self, entry: Place, mut heads: BTreeSet<Place>, ways: &[Way]) {
        heads.insert(entry);
        let mut to: Map<Place, Vec<Place>> = Map::default();
        for w in ways.iter().filter(|w| heads.contains(&w.to)) {
            // Code goes straight on from the start of its block.
            let block = heads.range(..=w.from).next_back().unwrap();
            to.entry(*block).or_default().push(w.to);
        }
        // Depth-first postorder, reversed. The region's own entry has to come out first.
        let mut seen = Set::default();
        for root in self.entries.iter().rev().map(|&pc| Place { pc, ..entry }) {
            let mut todo = if seen.insert(root) { vec![(root, 0)] } else { vec![] };
            while let Some((block, i)) = todo.pop() {
                match to.get(&block).and_then(|to| to.get(i)) {
                    Some(&to) => {
                        todo.push((block, i + 1));
                        if seen.insert(to) {
                            todo.push((to, 0));
                        }
                    }
                    None => self.starts.push(block),
                }
            }
        }
        self.starts.reverse();
    }

    /// Finds the loops that keep registers. If a way does not go forward, the code between its ends counts as a loop. But one
    /// that the guest may enter in the middle, such as after a call, would have to read all of them there.
    fn find_loops(&mut self, ways: &[Way]) {
        let back = |w: &&Way| self.shape.live == Live::Loops && w.to.copy == w.from.copy && w.to.pc <= w.last;
        let all = ways.iter().filter(back).map(|w| (w.to.copy, w.to.pc, w.last));
        let mut loops = innermost(all.collect());
        let entered = |l: &(u32, u64, u64)| l.0 == 0 && self.entries.iter().any(|&pc| l.1 < pc && pc <= l.2);
        loops.retain(|l| l.2 - l.1 < LONGEST && !entered(l));
        self.loops = loops;
    }

    /// Finds the blocks that only one way goes to.
    fn shared(&mut self, entry: Place, ways: &[Way]) {
        let mut count: Map<Place, usize> = self.entries.iter().map(|&pc| (Place { pc, ..entry }, 1)).collect();
        ways.iter().for_each(|w| *count.entry(w.to).or_insert(0) += 1);
        self.single = count.into_iter().filter(|e| e.1 == 1).map(|e| e.0).collect();
    }

    /// Where the blocks start. The region's entry is the first.
    pub fn starts(&self) -> &[Place] {
        &self.starts
    }

    /// The addresses where the region may be entered from outside.
    pub fn entries(&self) -> &[u64] {
        &self.entries
    }

    /// Every instruction, in no order.
    pub fn instructions(&self) -> impl Iterator<Item = Place> {
        self.inside.iter().copied()
    }

    /// Whether the instruction there is in the region.
    pub fn contains(&self, at: Place) -> bool {
        self.inside.contains(&at)
    }

    /// Whether the block at `to` can use what the only block before it knows.
    pub fn single(&self, to: Place) -> bool {
        self.single.contains(&to)
    }

    /// Where the call at `at` goes.
    pub fn callee(&self, at: Place, entry: u64) -> Place {
        Place { copy: self.copies.get(&at).copied().unwrap_or(at.copy), pc: entry }
    }

    /// Where the function that `at` is in returns to, if its call is in the region too, and whether that is sure. If not, the
    /// code must compare that pc with the one it has.
    pub fn back(&self, at: Place) -> Option<(Place, bool)> {
        let call = &self.calls[at.copy.checked_sub(1)? as usize];
        Some((call.back, !call.relinked))
    }

    /// Before a branch: its two sides are blocks of their own that belong to this one.
    pub fn split(&self, b: &mut Builder, sides: [Block; 2]) {
        b.sides(sides);
        b.pass(&sides);
    }

    /// The loop that `at` is in, if registers stay in it.
    fn around(&self, at: Place) -> Option<&(u32, u64, u64)> {
        self.loops.iter().find(|l| l.0 == at.copy && (l.1..=l.2).contains(&at.pc))
    }

    /// Makes a block for every start, and the ways into them from outside. If the region has a single entry and nothing in it
    /// goes there, the code there belongs to the region's first block, which then has none here.
    pub fn blocks(&self, b: &mut Builder) -> Map<Place, Block> {
        b.code(self.inside.iter().filter(|at| at.copy == 0).map(|at| at.pc).collect());
        b.onward(self.rest.clone());
        let (first, several) = (self.starts[0], self.entries.len() > 1);
        // The first block of all cannot be a target.
        let own = |at: &&Place| **at != first || self.again || several;
        let blocks: Map<Place, Block> = self.starts.iter().filter(own).map(|&at| (at, b.block())).collect();
        if several {
            // A loop that keeps registers gets them from a block before it.
            let places: Vec<_> = self.entries.iter().map(|&pc| Place { pc, ..first }).collect();
            let ways: Vec<_> = places
                .iter()
                .map(|at| (at.pc, if self.around(*at).is_some() { b.block() } else { blocks[at] }))
                .collect();
            b.enter(&ways);
            for (at, &(pc, way)) in places.iter().zip(&ways).filter(|(at, w)| blocks[at] != w.1) {
                b.switch(way);
                b.at(pc);
                b.jump(blocks[at]);
            }
        } else if let Some(&block) = blocks.get(&first) {
            if self.shape.live != Live::Everywhere && self.around(first).is_none() {
                b.reload(block);
            }
            b.jump(block);
        }
        blocks
    }

    /// Goes to `block`, which starts at `to`. `last` is the last instruction that ran.
    pub fn go(&self, b: &mut Builder, last: Place, to: Place, block: Block) {
        if self.shape.live != Live::Everywhere {
            let inside = self.around(to);
            let stay = inside.is_some() && inside == self.around(last);
            if !stay {
                let single = self.single(to) && inside.is_none();
                // The writes can wait too, but not until after a loop that has other registers. A block may also begin in a
                // loop and end behind it, if something jumps into the loop's last delay slot.
                if !single || self.around(last).is_some() || !b.complete() {
                    b.sync();
                }
                if inside.is_none() {
                    b.reload(block);
                }
                if single {
                    b.pass(&[block]);
                }
            }
        }
        b.jump(block);
    }
}

/// Whether the function at `entry` has no more than `most` instructions, all known, and returns.
fn is_small(most: usize, entry: u64, next: &dyn Fn(u64) -> Option<Next>) -> bool {
    let (mut inside, mut todo, mut returns) = (Set::default(), vec![entry], false);
    while let Some(at) = todo.pop() {
        if !inside.insert(at) {
            continue;
        }
        let Some(n) = next(at).filter(|_| inside.len() <= most) else { return false };
        let before = todo.len();
        todo.extend(n.plain.into_iter().chain(n.jumps.into_iter().flatten()).chain(n.call.and(n.back)));
        if todo.len() == before && !n.returns {
            return false;
        }
        returns |= n.returns;
    }
    returns
}

fn innermost(mut all: Vec<(u32, u64, u64)>) -> Vec<(u32, u64, u64)> {
    // By start, the longest first. A loop is an innermost one if the next with another start is not inside it.
    all.sort_unstable_by_key(|l| (l.0, l.1, Reverse(l.2)));
    all.dedup_by_key(|l| (l.0, l.1));
    let mut loops: Vec<(u32, u64, u64)> = vec![];
    for l in all.into_iter().rev() {
        if loops.last().is_none_or(|inner| inner.0 != l.0 || inner.2 > l.2) {
            loops.push(l);
        }
    }
    loops
}

#[test]
fn only_innermost_loops_count() {
    let back = [(10, 90), (20, 30), (20, 40), (50, 60), (55, 70), (80, 80)];
    let loops = innermost(back.iter().map(|&(from, to)| (0, from, to)).chain([(1, 0, 99)]).collect());
    assert_eq!(loops, [(1, 0, 99), (0, 80, 80), (0, 55, 70), (0, 50, 60), (0, 20, 40)]);
}

/// A game has functions of tens of thousands of instructions, with a branch every few of them. However they are cut into
/// regions, the time to compile all of them must grow in step with their size.
#[test]
fn large_functions_are_not_compiled_again_and_again() {
    const SIZE: u64 = 20_000;
    // Every eight instructions: if the third one jumps, the seventh and eighth run, otherwise the fourth to sixth.
    let code = |pc: u64| match (pc / 4 % 8, pc / 4) {
        (_, SIZE..) => Next { returns: true, ..Next::default() },
        (2, _) => Next { jumps: [Some(pc + 4), Some(pc + 16)], ..Next::default() },
        (5, _) => Next { jumps: [Some(pc + 12), None], ..Next::default() },
        _ => Next { plain: Some(pc + 4), ..Next::default() },
    };
    for jumps_first in [false, true] {
        // Like an engine: a region ends where another one starts, and there is one wherever another one goes. The guest gets
        // to them in order.
        let (mut known, mut todo, mut compiled) = (Set::default(), BTreeSet::from([0]), 0);
        while let Some(pc) = todo.pop_first() {
            if known.contains(&pc) {
                continue;
            }
            let next = |at: u64| {
                let mut n = code(at);
                if jumps_first {
                    n.jumps.reverse();
                }
                (at == pc || !known.contains(&at)).then_some(n)
            };
            let o = Outline::new(Shape::BEST, pc, &next, &Around::NONE);
            compiled += o.inside.len() as u64;
            assert!(o.inside.len() <= Shape::BEST.size);
            for at in o.instructions().filter_map(|at| next(at.pc)) {
                todo.extend(
                    at.plain
                        .into_iter()
                        .chain(at.jumps.into_iter().flatten())
                        .filter(|&pc| !o.contains(Place { copy: 0, pc })),
                );
            }
            known.extend(o.entries);
        }
        assert!((SIZE..SIZE * 5 / 4).contains(&compiled), "{compiled} instructions compiled for {SIZE}");
    }
}

#[test]
fn a_function_in_its_caller_is_whole() {
    // Endless code that may call a small function each 100 instructions. That one is in front of it.
    let code = |pc: u64| match pc {
        0..12 => Next { plain: Some(pc + 4), ..Next::default() },
        12 => Next { returns: true, ..Next::default() },
        _ if pc.is_multiple_of(400) => Next { call: Some(0), back: Some(pc + 4), relinks: true, ..Next::default() },
        _ if pc % 400 == 396 => Next { jumps: [Some(pc + 4), Some(pc + 8)], ..Next::default() },
        _ => Next { plain: Some(pc + 4), ..Next::default() },
    };
    let o = Outline::new(Shape::BEST, 4000, &|pc| Some(code(pc)), &Around::NONE);
    assert_eq!(o.inside.len(), 1024);
    for copy in 1..=9 {
        assert!((0..4).all(|i| o.contains(Place { copy, pc: i * 4 })), "call {copy}");
    }
}

/// The cases of a `switch` are entries of its region, and so is whatever else is wanted. Those that have a region or no room
/// are left for others.
#[test]
fn cases_and_wanted_code_become_entries() {
    // 0: a jump to one of 300 cases, of three instructions each. All of them go on at the same place. Nobody jumps to 8000.
    let case = |i: u64| 400 + i * 12;
    let end = case(300);
    let code = |pc: u64| match pc {
        0 => Next { cases: (0..300).map(case).collect(), ..Next::default() },
        400.. if pc < end && (pc - 400) % 12 == 8 => Next { jumps: [Some(end), None], ..Next::default() },
        _ if pc == end || pc == 8000 => Next { returns: true, ..Next::default() },
        _ => Next { plain: Some(pc + 4), ..Next::default() },
    };
    let none = |_| false;
    let outline = |shape: Shape, taken: &dyn Fn(u64) -> bool, wanted: &[u64]| {
        let there = |pc: u64| (pc == 0 || pc == 8000 || (400..=end).contains(&pc)).then(|| code(pc));
        let o = Outline::new(shape, 0, &there, &Around { taken, wanted });
        assert!(o.inside.len() <= shape.size && o.entries.len() <= ENTRIES);
        assert!(o.entries.iter().all(|&pc| o.contains(Place { copy: 0, pc })));
        o
    };
    let sorted = |mut pcs: Vec<u64>| {
        pcs.sort_unstable();
        pcs
    };

    let o = outline(Shape::BEST, &none, &[]);
    assert_eq!(o.entries.len(), ENTRIES);
    // Each case is either an entry or left over.
    let all: Vec<u64> = o.entries.iter().chain(&o.rest).copied().filter(|&pc| pc != 0).collect();
    assert_eq!(sorted(all), (0..300).map(case).collect::<Vec<_>>());

    // Nearly everything has a region already, and stays out. The engine sees to it that such cases are not compiled again.
    let o = outline(Shape::BEST, &|pc| pc != case(290) && pc != 8000, &[8000, 12_000, case(1)]);
    assert_eq!(sorted(o.entries), [0, case(290), 8000]);
    assert_eq!((o.inside.len(), o.rest.len()), (3, 299));

    // Those without room are nobody's entries.
    let small = Shape { size: 8, ..Shape::BEST };
    let o = outline(small, &none, &[8000]);
    assert_eq!((o.entries.len(), o.rest.len()), (4, 297));
    // Only the region's own entry, if it must not have others.
    let o = outline(Shape { entries: false, ..Shape::BEST }, &none, &[8000]);
    assert_eq!((o.entries, o.inside.len(), o.rest.len()), (vec![0], 1, 300));
}
