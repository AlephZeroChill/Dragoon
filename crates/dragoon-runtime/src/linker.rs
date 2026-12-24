use crate::Region;
use dragoon_ir::hash::Parts;

/// A jump at the end of a region, for a pc that is always the same. It goes to an exit until it is changed to go straight
/// to the region for that pc.
#[derive(Clone, Copy, Debug)]
pub struct Jump {
    /// The guest pc.
    pub pc: u64,
    /// Where the jump is, as [`Self::set`] wants it.
    pub at: usize,
    /// The address of the exit.
    pub exit: usize,
    /// Makes the jump at an address go to another one, while other threads may be running it.
    pub set: unsafe fn(at: usize, to: usize),
}

/// Links regions by changing their [`Jump`]s.
///
/// Only one thread at a time may do so, but others may run the regions meanwhile. They may still go to the old target a
/// moment later, so its memory must stay until all of them have left.
#[derive(Default, Debug)]
pub struct Linker(Parts<u64, Place>);

/// Everything about one pc.
#[derive(Default, Debug)]
struct Place {
    /// The code for it, if there is a region.
    code: Option<usize>,
    /// The jumps that go there.
    jumps: Vec<Jump>,
}

impl Linker {
    /// Links the jumps at the end of `region`, now and whenever there is a region for them.
    ///
    /// # Safety
    /// The [`Memory`](crate::Memory) with the region must exist as long as this is used, or until [`Self::forget`].
    pub unsafe fn add(&mut self, region: &Region) {
        for &jump in &region.jumps {
            let place = self.0.at_mut(jump.pc).entry(jump.pc).or_default();
            place.jumps.push(jump);
            if let Some(to) = place.code {
                unsafe { (jump.set)(jump.at, to) };
            }
        }
    }

    /// Makes all jumps to `pc` go to `code`, which is one of [`Region::entries`], or to their exits if there is none.
    /// Whatever is linked may run at any time, so this must happen before a region stops being valid: when its code changes,
    /// or an assumption no longer holds.
    ///
    /// # Safety
    /// The region must be valid at `pc`, and be in the same memory as all others.
    pub unsafe fn link(&mut self, pc: u64, code: Option<usize>) {
        let place = self.0.at_mut(pc).entry(pc).or_default();
        place.code = code;
        for jump in &place.jumps {
            unsafe { (jump.set)(jump.at, place.code.unwrap_or(jump.exit)) };
        }
    }

    /// Leaves the jumps of `region` alone from now on, so that its memory can be used for something else.
    pub fn forget(&mut self, region: &Region) {
        for jump in &region.jumps {
            if let Some(place) = self.0.at_mut(jump.pc).get_mut(&jump.pc) {
                place.jumps.retain(|j| j.at != jump.at);
            }
        }
    }
}
