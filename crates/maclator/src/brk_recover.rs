//! Recovery for WebKit/JSC's `brk #1` assertions (AI-assisted).
//!
//! arm64e WebKit (JavaScriptCore) compiles `RELEASE_ASSERT`-style checks into
//! `cbnz/cbz/tbz/tbnz/b.cond -> brk #1`, where the `brk` lives in a filler
//! region between two functions. On a native arm64 Mac the assertion holds and
//! the branch is never taken. Under Maclator's relaxed arm64e emulation some
//! of these checks fire spuriously (e.g. JSC+0x222204 when driving WebKit's
//! GUI event loop), aborting the whole guest via SIGABRT.
//!
//! This module optionally neutralises exactly those assertion branches: when
//! the guest traps on a `brk #1` that sits in a run of `brk #1` filler, it
//! scans backwards for the conditional branch whose target is that filler and
//! rewrites it to `NOP`, then resumes execution at the branch. Only the
//! assertion is removed - the surrounding function still runs in full.
//!
//! Opt-in via `MACLATOR_WTF_ASSERT_SKIP=1` so the default behaviour stays
//! faithful (a genuine `brk` still aborts).

use crate::guestmem;

const NOP: u32 = 0xd503_201f; // NOP
const BRK1: u32 = 0xd420_0020; // brk #1
const SCAN_BACK: u64 = 0x1000; // search up to 4 KiB of instructions

fn enabled() -> bool {
    std::env::var("MACLATOR_WTF_ASSERT_SKIP").as_deref() == Ok("1")
}

/// Sign-extend an N-bit immediate.
fn sext(v: u64, bits: u32) -> i64 {
    let shift = 64 - bits;
    ((v << shift) as i64) >> shift
}

/// True when `addr` is inside a run of at least two consecutive `brk #1`
/// instructions (the compiler's unreachable filler), not a lone trap.
fn in_brk_filler(addr: u64) -> bool {
    let here = guestmem::read_u64(addr).map(|w| w as u32);
    if here != Some(BRK1) {
        return false;
    }
    // Look at the nearest 4 instructions on either side; filler is dense.
    let before = (1..=4).filter(|&i| read_insn(addr.wrapping_sub(i * 4)) == Some(BRK1)).count();
    let after = (1..=4).filter(|&i| read_insn(addr.wrapping_add(i * 4)) == Some(BRK1)).count();
    before + after >= 2
}

fn read_insn(a: u64) -> Option<u32> {
    let w = guestmem::read_u64(a & !7)?;
    Some(if a & 4 != 0 { (w >> 32) as u32 } else { w as u32 })
}

/// Return `Some(())` when `insn` is a conditional branch whose target is
/// exactly `lo` (the first `brk` of the filler), i.e. the firing assertion.
fn branch_targets(insn: u32, pc: u64, lo: u64) -> bool {
    let off;
    // B.cond / BC.cond: 0x54000000, imm19 at bits 23:5
    if insn & 0xff00_0010 == 0x5400_0000 {
        off = sext(((insn >> 5) & 0x7_ffff) as u64, 19) << 2;
    }
    // CBZ / CBNZ: 0x34000000 (32/64-bit)
    else if insn & 0x7e00_0000 == 0x3400_0000 {
        off = sext(((insn >> 5) & 0x7_ffff) as u64, 19) << 2;
    }
    // TBZ / TBNZ: 0x36000000
    else if insn & 0x7e00_0000 == 0x3600_0000 {
        off = sext(((insn >> 5) & 0x3fff) as u64, 14) << 2;
    } else {
        return false;
    }
    let target = pc.wrapping_add_signed(off);
    // Only accept branches landing on the FIRST brk of the filler. Branches
    // into the middle of the filler belong to unrelated nearby functions and
    // would be wrongly neutralised.
    target == lo
}

/// Try to neutralise the JSC assertion that led to `brk_pc`.
/// Returns the address to resume at on success (the patched branch), or None.
pub fn try_recover(brk_pc: u64) -> Option<u64> {
    if !enabled() || !in_brk_filler(brk_pc) {
        return None;
    }
    // The filler window starts at the first brk and ends at the last one.
    let lo = {
        let mut a = brk_pc;
        while read_insn(a.wrapping_sub(4)) == Some(BRK1) {
            a = a.wrapping_sub(4);
        }
        a
    };
    // Walk back looking for a conditional branch onto the first brk of the
    // filler: that is the assertion which fired.
    let mut a = brk_pc.wrapping_sub(4);
    let end = brk_pc.wrapping_sub(SCAN_BACK);
    while a >= end {
        if let Some(insn) = read_insn(a) {
            if branch_targets(insn, a, lo) {
                // The dyld shared cache is mapped read-only on the host. Make
                // the containing page writable just for this patch, then
                // restore it. (Never remap: that would zero the page.)
                let page = a & !0x3fff;
                let raw = a & !7;
                let mut ok = false;
                unsafe {
                    if libc::mprotect(page as *mut libc::c_void, 0x4000,
                        libc::PROT_READ | libc::PROT_WRITE) == 0 {
                        if let Some(word) = guestmem::read_u64(raw) {
                            let patched = if a & 4 != 0 {
                                (word & 0xffff_ffff) | ((NOP as u64) << 32)
                            } else {
                                (word & 0xffff_ffff_0000_0000) | NOP as u64
                            };
                            ok = guestmem::write_u64(raw, patched);
                        }
                        libc::mprotect(page as *mut libc::c_void, 0x4000, libc::PROT_READ);
                    }
                }
                if ok {
                    // Drop any translated code for the patched instruction.
                    crate::jit::invalidate_range(a, 4);
                    eprintln!(
                        "[maclator] WTF_ASSERT_SKIP: neutered JSC assertion at {:#x} (-> brk filler {:#x}); resuming",
                        a, brk_pc
                    );
                    return Some(a);
                }
                return None;
            }
        }
        a = a.wrapping_sub(4);
    }
    None
}
