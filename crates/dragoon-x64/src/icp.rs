//! Optional offline Indirect Call Promotion (ICP) profiling and lookup.
//!
//! - `DRAGOON_ICP_SAVE=<path>`: records Boyer-Moore majority target PCs at every computed `Leave::Call` / `Leave::Jump`
//!   and dumps them to `<path>` on process exit.
//! - `DRAGOON_ICP_LOAD=<path>`: loads promoted `(site_pc, site_side) -> target_pc` entries for direct guarded calls/jumps.
//!   Optional `DRAGOON_ICP_MIN_PCT` (default `85`) and `DRAGOON_ICP_MIN_TOTAL` (default `200`) filter sites;
//!   `DRAGOON_ICP_CALLS_ONLY=1` restricts promotion to `Leave::Call`.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::sync::{Mutex, OnceLock};

#[repr(C)]
pub(crate) struct IcpSlot {
    pub target: u64,
    pub hits: u32,
    pub total: u32,
}

type IcpKey = (u64, u8, u8);

struct Recorder {
    path: String,
    slots: Mutex<HashMap<IcpKey, Box<IcpSlot>>>,
}

static RECORDER: OnceLock<Option<Recorder>> = OnceLock::new();
static PROMOTED: OnceLock<Option<HashMap<IcpKey, u64>>> = OnceLock::new();

unsafe extern "C" {
    fn atexit(cb: extern "C" fn()) -> i32;
}

pub(crate) fn flush() {
    flush_on_exit();
}

extern "C" fn flush_on_exit() {
    if let Some(Some(rec)) = RECORDER.get() {
        let Ok(guard) = rec.slots.lock() else { return };
        let Ok(f) = File::create(&rec.path) else { return };
        let mut w = BufWriter::new(f);
        let mut rows: Vec<_> = guard
            .iter()
            .filter_map(|(&(pc, side, is_call), slot)| {
                let total = slot.total;
                if total == 0 {
                    return None;
                }
                Some((total, pc, side, is_call, slot.target, slot.hits))
            })
            .collect();
        rows.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
        for (total, pc, side, is_call, target, hits) in rows {
            let _ = writeln!(w, "{pc:#x}\t{side}\t{is_call}\t{target:#x}\t{hits}\t{total}");
        }
        let _ = w.flush();
    }
}

/// Returns the stable heap address of the [`IcpSlot`] for `(site_pc, site_side, is_call)` when recording is enabled.
pub(crate) fn record_slot(site_pc: u64, site_side: u8, is_call: bool) -> Option<u64> {
    let rec = RECORDER
        .get_or_init(|| {
            let path = std::env::var("DRAGOON_ICP_SAVE").ok().filter(|s| !s.is_empty())?;
            unsafe {
                atexit(flush_on_exit);
            }
            Some(Recorder { path, slots: Mutex::new(HashMap::new()) })
        })
        .as_ref()?;
    let mut guard = rec.slots.lock().unwrap();
    let slot = guard
        .entry((site_pc, site_side, u8::from(is_call)))
        .or_insert_with(|| Box::new(IcpSlot { target: 0, hits: 0, total: 0 }));
    Some((&raw const **slot) as u64)
}

/// Parses a TSV ICP profile into `(site_pc, site_side, is_call) -> target_pc`, filtering by `min_total`,
/// Boyer-Moore dominance threshold `min_pct`, and `calls_only`.
pub(crate) fn parse_profile(
    lines: impl Iterator<Item = String>,
    min_total: u64,
    min_pct: u64,
    calls_only: bool,
) -> HashMap<(u64, u8, u8), u64> {
    // Boyer-Moore `hits >= (2p - 1) * total`, so 85% dominance => `hits >= 0.70 * total`.
    let min_bm_num = min_pct.clamp(55, 100) * 2 - 100;
    let mut out = HashMap::new();
    for line in lines {
        let mut cols = line.split_whitespace();
        let (Some(spc), Some(side), Some(ic), Some(tpc), Some(hits), Some(total)) =
            (cols.next(), cols.next(), cols.next(), cols.next(), cols.next(), cols.next())
        else {
            continue;
        };
        let parse_hex = |s: &str| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok();
        let (Some(spc), Ok(side), Ok(ic), Some(tpc), Ok(hits), Ok(total)) = (
            parse_hex(spc),
            side.parse::<u8>(),
            ic.parse::<u8>(),
            parse_hex(tpc),
            hits.parse::<u64>(),
            total.parse::<u64>(),
        ) else {
            continue;
        };
        if calls_only && ic == 0 {
            continue;
        }
        if total >= min_total && hits * 100 >= total * min_bm_num && tpc != 0 {
            out.insert((spc, side, ic), tpc);
        }
    }
    out
}

/// Returns the promoted monomorphic target PC for `(site_pc, site_side, is_call)` when an ICP profile is loaded.
pub(crate) fn promoted_target(site_pc: u64, site_side: u8, is_call: bool) -> Option<u64> {
    let map = PROMOTED
        .get_or_init(|| {
            let path = std::env::var("DRAGOON_ICP_LOAD").ok().filter(|s| !s.is_empty())?;
            let min_total: u64 =
                std::env::var("DRAGOON_ICP_MIN_TOTAL").ok().and_then(|s| s.parse().ok()).unwrap_or(200);
            let min_pct: u64 =
                std::env::var("DRAGOON_ICP_MIN_PCT").ok().and_then(|s| s.parse().ok()).unwrap_or(85).clamp(55, 100);
            let calls_only = std::env::var("DRAGOON_ICP_CALLS_ONLY").ok().is_some_and(|v| v != "0" && !v.is_empty());
            let f = File::open(&path).ok()?;
            Some(parse_profile(BufReader::new(f).lines().map_while(Result::ok), min_total, min_pct, calls_only))
        })
        .as_ref()?;
    map.get(&(site_pc, site_side, u8::from(is_call))).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_monomorphic_and_calls_only() {
        let lines = [
            // Monomorphic call (100%): kept
            "0x3259054\t0\t1\t0x3263358\t1000\t1000",
            // Monomorphic jump (90% -> Boyer-Moore hits=800/1000 >= 70%): kept unless calls_only
            "0xe10030\t0\t0\t0xe093e0\t800\t1000",
            // Polymorphic call (hits=500/1000 < 70% for 85% dominance): dropped
            "0x3251be8\t0\t1\t0x325f824\t500\t1000",
            // Cold call (total=100 < 200): dropped
            "0x3251c00\t0\t1\t0x325f900\t100\t100",
        ]
        .into_iter()
        .map(String::from);
        let all = parse_profile(lines.clone(), 200, 85, false);
        assert_eq!(all.get(&(0x3259054, 0, 1)), Some(&0x3263358));
        assert_eq!(all.get(&(0xe10030, 0, 0)), Some(&0xe093e0));
        assert_eq!(all.get(&(0x3251be8, 0, 1)), None);
        assert_eq!(all.get(&(0x3251c00, 0, 1)), None);

        let calls = parse_profile(lines, 200, 85, true);
        assert_eq!(calls.get(&(0x3259054, 0, 1)), Some(&0x3263358));
        assert_eq!(calls.get(&(0xe10030, 0, 0)), None);
    }
}
