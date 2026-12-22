//! Which 64-bit values are certainly sign-extended 32-bit numbers.
//!
//! Guests with 64-bit registers compute most addresses with 32-bit instructions, whose results have this form. Such an
//! address, plus a small offset, cannot be far from any other, which is all that a guarded memory space needs to know.

use crate::cfg::Cfg;
use crate::guest::{Guest, Reg};
use crate::ir::*;

/// How often to go over the blocks before giving up on values that go round loops. Two or three times is usual.
const ROUNDS: usize = 8;

/// A set of guest registers. Those from 128 on are never in it.
type Regs = u128;

fn put(set: &mut Regs, r: Reg, x: bool) {
    if r.0 < 128 {
        *set = *set & !(1 << r.0) | Regs::from(x) << r.0;
    }
}

/// Says it for each value. Values of other types count as well, without meaning anything.
pub(crate) fn signed(g: &Guest, f: &Function, cfg: &Cfg) -> Vec<bool> {
    // Starts with everything and takes away what turns out to be wrong, so that a loop does not doubt itself.
    let mut all = vec![true; f.insts.len()];
    let mut out: Vec<Regs> = vec![Regs::MAX; f.blocks.len()];
    for round in 0.. {
        // The last round believes nothing that another block says.
        let last = round == ROUNDS;
        let mut changed = false;
        for &b in &cfg.order {
            let block = &f.blocks[b];
            if last {
                block.params.iter().for_each(|p| all[p.0 as usize] = false);
            }
            for e in cfg.preds[b].iter().flat_map(|&p| f.blocks[p].term.edges()).filter(|e| e.to.0 as usize == b) {
                for (p, a) in block.params.iter().zip(&e.args) {
                    let both = all[p.0 as usize] && all[a.0 as usize];
                    changed |= std::mem::replace(&mut all[p.0 as usize], both) != both;
                }
            }
            // Which registers of the guest state are. Nobody knows about them at the entry.
            let entry = if b == 0 || last { 0 } else { Regs::MAX };
            let mut state = cfg.preds[b].iter().fold(entry, |s, &p| s & out[p]);
            for &v in &block.insts {
                let i = f.inst(v);
                if let Op::Sync { exit } | Op::Call { exit, .. } = i.op {
                    f.snap(exit).1.iter().for_each(|&(r, x)| put(&mut state, r, all[x.0 as usize]));
                }
                if let Op::Call { helper, .. } = i.op {
                    g.helpers[helper.0 as usize].writes.iter().for_each(|&r| put(&mut state, r, false));
                }
                let now = one(f, i, &all, state);
                changed |= std::mem::replace(&mut all[v.0 as usize], now) != now;
            }
            changed |= std::mem::replace(&mut out[b], state) != state;
        }
        if !changed || last {
            break;
        }
    }
    all
}

/// The same for one instruction, from what is known about its operands and the guest state.
fn one(f: &Function, i: &Inst, all: &[bool], state: Regs) -> bool {
    let of = |v: Value| all[v.0 as usize];
    let small = |v: Value| matches!(f.inst(v).op, Op::Const(x) if x < 1 << 31);
    match i.op {
        Op::Const(x) => i32::try_from(x as i64).is_ok(),
        Op::Get(r) => r.0 < 128 && state >> r.0 & 1 != 0,
        Op::Load { acc, .. } => acc.bytes < 4 || acc.bytes == 4 && acc.signed,
        Op::Cast(Cast::SExt, _) => true,
        Op::Cast(Cast::ZExt, x) => f.inst(x).ty == Some(Type::I1),
        Op::Bin(Bin::And, x, y) => small(x) || small(y) || of(x) && of(y),
        Op::Bin(Bin::Or | Bin::Xor, x, y) => of(x) && of(y),
        Op::Bin(Bin::ShrS, x, _) => of(x),
        Op::Select(_, x, y) => of(x) && of(y),
        _ => false,
    }
}
