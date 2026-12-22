//! Which instructions choose bytes from two vectors. Most choices that guests make have an instruction of their own.

use crate::asm::{V, VShiftOp, v};

/// How to choose, from the first vector `a` and the second one `b`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum How {
    /// Only zeros.
    Zero,
    /// `a` itself.
    Same,
    /// `op a`
    One(V),
    /// `op a`, with another byte
    OneImm(V, u8),
    /// `a` moved by this many bytes, with zeros behind it.
    Move(VShiftOp, u8),
    /// The lowest 32 bits of `a`, with zeros above.
    Low32,
    /// Any bytes of `a`.
    Bytes,
    /// `a op b`
    Two(V),
    /// `a op b`, with another byte
    TwoImm(V, u8),
    /// `b op a`, with another byte
    Back(V, u8),
    /// Any bytes of both.
    Any,
}

const ZERO: u8 = 255;

/// Finds the best way. `from` is as in [`Op::Shuffle`](dragoon_ir::ir::Op::Shuffle). Also gives whether the two vectors have to
/// change places.
pub(crate) fn plan(from: [u8; 16]) -> (bool, How) {
    let swapped = from.map(|x| if x == ZERO { x } else { x ^ 16 });
    let inside = |from: &[u8; 16]| from.iter().all(|&x| x < 16 || x == ZERO);
    if inside(&from) {
        return (false, one(&from));
    }
    if inside(&swapped) {
        return (true, one(&swapped));
    }
    match (two(&from), two(&swapped)) {
        (Some(how), _) => (false, how),
        (None, Some(how)) => (true, how),
        (None, None) => (false, How::Any),
    }
}

/// A pattern of 16 bytes.
fn is(from: &[u8; 16], pattern: impl Fn(u8) -> u8) -> bool {
    (0..16).all(|i| from[i as usize] == pattern(i))
}

/// The same choice for lanes of 32 bits, if it is one. 8 is a zero.
fn words(from: &[u8; 16]) -> Option<[u8; 4]> {
    let mut out = [8; 4];
    for (to, bytes) in out.iter_mut().zip(from.chunks(4)) {
        let first = bytes[0];
        if first != ZERO {
            *to = first / 4;
        }
        let whole = |i: usize| if first == ZERO { ZERO } else { first / 4 * 4 + i as u8 };
        if !(0..4).all(|i| bytes[i] == whole(i)) {
            return None;
        }
    }
    Some(out)
}

/// Two bits for each lane.
fn pick(w: [u8; 4]) -> u8 {
    w.into_iter().rev().fold(0, |x, w| x << 2 | w & 3)
}

fn one(from: &[u8; 16]) -> How {
    let shown = |yes: bool, x: u8| if yes { x } else { ZERO };
    if is(from, |_| ZERO) {
        return How::Zero;
    }
    if is(from, |i| i) {
        return How::Same;
    }
    if is(from, |i| shown(i < 8, i)) {
        return How::One(v::LOW_HALF);
    }
    if is(from, |i| shown(i < 4, i)) {
        return How::Low32;
    }
    if let Some(w) = words(from).filter(|w| w.iter().all(|&w| w < 4)) {
        return How::OneImm(v::PICK_WORDS, pick(w));
    }
    for (i, op) in v::WIDEN_U.into_iter().enumerate() {
        let n = 1 << i;
        if is(from, |i| shown(i / n % 2 == 0, i / n / 2 * n + i % n)) {
            return How::One(op);
        }
    }
    for (n, op) in [(1, v::SPLAT[0]), (2, v::SPLAT[1])] {
        if is(from, |i| i % n) {
            return How::One(op);
        }
    }
    for n in 1..16 {
        if is(from, |i| shown(i + n < 16, i.wrapping_add(n))) {
            return How::Move(VShiftOp::BytesDown, n);
        }
        if is(from, |i| shown(i >= n, i.wrapping_sub(n))) {
            return How::Move(VShiftOp::BytesUp, n);
        }
    }
    How::Bytes
}

fn two(from: &[u8; 16]) -> Option<How> {
    for l in 0..4 {
        let n = 1 << l;
        // Lanes from both in turns, starting with this byte.
        let zip = |start: u8| is(from, |i| start + i / n / 2 * n + i % n + i / n % 2 * 16);
        if zip(0) {
            return Some(How::Two(v::ZIP_LOW[l]));
        }
        if zip(8) {
            return Some(How::Two(v::ZIP_HIGH[l]));
        }
    }
    if let Some(w) = words(from) {
        if w.iter().enumerate().all(|(i, &w)| w < 8 && w as usize % 4 == i) {
            let second = w.iter().rev().fold(0, |x, w| x << 1 | w >> 2);
            return Some(How::TwoImm(v::BLEND32, second));
        }
        if w[0] < 4 && w[1] < 4 && (4..8).contains(&w[2]) && (4..8).contains(&w[3]) {
            return Some(How::TwoImm(v::PICK_BOTH, pick(w)));
        }
        // One lane of the second vector anywhere, and zeros.
        let mut others = (0..4).filter(|&i| w[i] != 8 && w[i] as usize != i);
        if let (Some(i), None) = (others.next(), others.next())
            && w[i] >= 4
        {
            let zeros = (0..4).filter(|&i| w[i] == 8).fold(0, |x, i| x | 1 << i);
            return Some(How::TwoImm(v::INSERT_FLOAT, (w[i] - 4) << 6 | (i as u8) << 4 | zeros));
        }
    }
    if is(from, |i| i + from[i as usize] / 16 * 16) {
        let second = (0..8).filter(|&i| from[2 * i] >= 16 && from[2 * i + 1] >= 16).fold(0, |x, i| x | 1 << i);
        if (0..8).all(|i| from[2 * i] / 16 == from[2 * i + 1] / 16) {
            return Some(How::TwoImm(v::BLEND16, second));
        }
    }
    (1..16).find(|&n| is(from, |i| i + n)).map(|n| How::Back(v::BYTES_FROM, n))
}
