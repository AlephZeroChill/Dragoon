//! Dragoon's IR: one region of guest code, in SSA form, with the guest's registers, memory and exits built in.
//!
//! `docs/ir.md` is the specification. This crate holds its executable form:
//!
//! - [`guest`]: what an emulator tells Dragoon about its guest (registers, memory, helpers);
//! - [`ir`]: the data structures;
//! - [`builder`]: how a decoder makes a region, writing guest registers as if they were variables;
//! - [`shape`]: what decoders share when they choose a region;
//! - [`analysis`]: shared linear-time traversal and liveness helpers for backends;
//! - [`checks`]: a pass that merges the checks of memory accesses;
//! - [`forward`]: a pass that forwards fast stores to later fast loads in the same block;
//! - [`polls`]: a pass that merges polls;
//! - [`verify`]: the rules every region obeys, before and after each pass;
//! - [`sem`] and [`eval`]: what every operation means. Every other engine is tested against these.
//!
//! Nothing here may name a particular guest CPU (`tests/neutral.rs`).

pub mod analysis;
pub mod builder;
mod cfg;
pub mod checks;
pub mod eval;
pub mod forward;
pub mod guest;
pub mod hash;
pub mod ir;
pub mod polls;
mod print;
pub mod sem;
pub mod shape;
mod signed;
pub mod verify;

pub use builder::Builder;
pub use guest::Guest;
pub use ir::{Function, Type, Value};
pub use shape::{Around, Live, Next, Outline, Place, Shape};
