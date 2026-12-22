use crate::guest::Guest;
use crate::ir::*;
use std::fmt::{Display, Formatter, Result};

impl Function {
    /// The region as text, with the guest's names.
    pub fn display<'a>(&'a self, g: &'a Guest) -> impl Display + 'a {
        Text(self, g)
    }
}

struct Text<'a>(&'a Function, &'a Guest);

fn list(vs: &[Value]) -> String {
    vs.iter().map(|v| format!("v{}", v.0)).collect::<Vec<_>>().join(", ")
}

fn lower(x: impl std::fmt::Debug) -> String {
    format!("{x:?}").to_lowercase()
}

impl Text<'_> {
    fn access(&self, name: &str, a: Access, base: Value, offset: i32) -> String {
        let Text(_, g) = self;
        let sign = if a.signed { "s" } else { "" };
        let order = if a.bytes == 1 {
            ""
        } else if a.big {
            "be"
        } else {
            "le"
        };
        let space = if g.spaces.len() > 1 { format!("{}:", g.spaces[a.space.0 as usize].name) } else { String::new() };
        let offset = match offset {
            0 => String::new(),
            o if o < 0 => format!(" - {}", -i64::from(o)),
            o => format!(" + {o}"),
        };
        format!("{name}.{sign}{}{order} {space}[v{}{offset}]", a.bytes * 8, base.0)
    }

    fn known(&self, known: Known) -> &'static str {
        match known {
            Known::Nothing => "",
            Known::Address => "  known address",
            Known::Marked => "  known marked",
            Known::Fast => "  known fast",
        }
    }

    fn inst(&self, op: Op) -> String {
        let Text(f, g) = self;
        let reg = |r: crate::guest::Reg| &g.regs[r.0 as usize].name;
        match op {
            Op::Param => "param".into(),
            Op::Const(x) if x < 10 => format!("const {x}"),
            Op::Const(x) => format!("const {x:#x}"),
            Op::Assumed(i) => {
                let a = f.assumptions[i as usize];
                format!("assume {:#x} == {:#x}", a.key, a.value)
            }
            Op::Bin(o, a, b) => format!("{} v{}, v{}", lower(o), a.0, b.0),
            Op::Un(o, a) => format!("{} v{}", lower(o), a.0),
            Op::Cast(o, a) => format!("{} v{}", lower(o), a.0),
            Op::Cmp(o, a, b) => format!("cmp.{} v{}, v{}", lower(o), a.0, b.0),
            Op::Fma { sub, a, b, c } => {
                format!("{} v{}, v{}, v{}", if sub { "fms" } else { "fma" }, a.0, b.0, c.0)
            }
            Op::VBin(o, l, a, b) => format!("{}.{} v{}, v{}", lower(o), l.bits(), a.0, b.0),
            Op::VUn(o, l, a) => format!("{}.{} v{}", lower(o), l.bits(), a.0),
            Op::VShift(o, l, a, n) => format!("{}.{} v{}, {n}", lower(o), l.bits(), a.0),
            Op::VFma { lane, sub, a, b, c } => {
                format!("{}.{} v{}, v{}, v{}", if sub { "fms" } else { "fma" }, lane.bits(), a.0, b.0, c.0)
            }
            Op::Vector(i) => format!("vector {:#x}", f.vectors[i as usize]),
            Op::Splat(l, a) => format!("splat.{} v{}", l.bits(), a.0),
            Op::Extract(l, i, a) => format!("extract.{} v{}[{i}]", l.bits(), a.0),
            Op::Insert(l, i, a, b) => format!("insert.{} v{}[{i}], v{}", l.bits(), a.0, b.0),
            Op::Shuffle(from, a, b) => format!("shuffle v{}, v{}, {:#x}", a.0, b.0, f.vectors[from as usize]),
            Op::Lookup(a, b) => format!("lookup v{}, v{}", a.0, b.0),
            Op::Fence => "fence".into(),
            Op::Select(c, a, b) => format!("select v{}, v{}, v{}", c.0, a.0, b.0),
            Op::Get(r) => format!("get {}", reg(r)),
            Op::Load { acc, base, offset, known, .. } => self.access("load", acc, base, offset) + self.known(known),
            Op::Store { acc, base, offset, value, known, .. } => {
                format!("{}, v{}{}", self.access("store", acc, base, offset), value.0, self.known(known))
            }
            Op::Cas { acc, base, old, new, .. } => {
                format!("{}, v{} -> v{}", self.access("cas", acc, base, 0), old.0, new.0)
            }
            Op::Check { base, lo, hi, align, ask, .. } => {
                format!("check.{} [v{} + {lo}..{hi}] align {align}", lower(ask), base.0)
            }
            Op::CheckCycles { cycles, .. } => format!("check.cycles {cycles}"),
            Op::Guard { cond, .. } => format!("guard v{}", cond.0),
            Op::Tick(n) => format!("tick {n}"),
            Op::Poll { .. } => "poll".into(),
            Op::Sync { .. } => "sync".into(),
            Op::Call { helper, args, n, .. } | Op::Compute { helper, args, n } => {
                let args = &f.args[args as usize..][..n as usize];
                let how = if op.exit().is_some() { "call" } else { "compute" };
                format!("{how} {}({})", g.helpers[helper.0 as usize].name, list(args))
            }
        }
    }
}

impl Display for Text<'_> {
    fn fmt(&self, o: &mut Formatter<'_>) -> Result {
        let Text(f, g) = self;
        writeln!(o, "region {:#x}", f.entry)?;
        let mut used = vec![];
        let typed = |v: Value| format!("v{}:{}", v.0, lower(f.inst(v).ty.unwrap()));
        let edge = |e: &Edge| format!("b{}({})", e.to.0, list(&e.args));
        for (i, b) in f.blocks.iter().enumerate() {
            writeln!(o, "b{i}({}):", b.params.iter().map(|&p| typed(p)).collect::<Vec<_>>().join(", "))?;
            for &v in &b.insts {
                let inst = f.inst(v);
                write!(o, "    ")?;
                if inst.ty.is_some() {
                    write!(o, "{} = ", typed(v))?;
                }
                write!(o, "{}", self.inst(inst.op))?;
                if let Some(s) = inst.op.exit() {
                    write!(o, "  exit=s{}", s.0)?;
                    used.push(s);
                }
                writeln!(o)?;
            }
            match &b.term {
                Term::Jump(e) => writeln!(o, "    jump {}", edge(e))?,
                Term::Enter(all) => {
                    let all: Vec<_> = all.iter().map(|(pc, e)| format!("{pc:#x}: {}", edge(e))).collect();
                    writeln!(o, "    enter {}", all.join(", "))?;
                }
                Term::Branch(c, t, e) => writeln!(o, "    branch v{}, {}, {}", c.0, edge(t), edge(e))?,
                Term::Leave(how, s) => {
                    let how = match how {
                        Leave::Jump => String::new(),
                        Leave::Call(ret) => format!(" call ret={ret:#x}"),
                        Leave::Return => " return".into(),
                        Leave::Stop(why) => format!(" stop {why}"),
                    };
                    writeln!(o, "    leave{how}  exit=s{}", s.0)?;
                    used.push(*s);
                }
            }
        }
        for s in used {
            let (snap, map) = f.snap(s);
            let pc = |pc| match pc {
                Pc::Const(pc) => format!("{pc:#x}"),
                Pc::Value(v) => format!("v{}", v.0),
            };
            write!(o, "s{}: pc={}", s.0, pc(snap.pc))?;
            if let Some(next) = snap.next {
                write!(o, ", next={}", pc(next))?;
            }
            write!(o, ", cycles+{}", snap.cycles)?;
            for (r, v) in map {
                write!(o, ", {}=v{}", g.regs[r.0 as usize].name, v.0)?;
            }
            writeln!(o, ", others=clean")?;
        }
        Ok(())
    }
}
