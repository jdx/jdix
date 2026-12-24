//! The system calls that Nix's Linux sandbox refuses to a builder.
//!
//! Builders notice them: `chmod 4755` fails, and extended attributes look
//! unsupported. One that ignores the error leaves another mode, so the same
//! derivation gives another output without this. It is about equal results
//! and protects nothing: an output never keeps such a mode either way.
//!
//! The calls and their errors are what builders saw in Nix 2.36.0 with its
//! `filter-syscalls` setting on and off, on x86_64 and aarch64 with Linux 6.12
//! and 7.1. Calls that create something with such a mode work there, as do
//! removing attributes and the newer `setxattrat` and its relatives.

use super::{FREE_FD, dev_file};
use std::io;
use std::sync::OnceLock;

/// The descriptor Bubblewrap reads the program from. A build has no other
/// descriptors from [FREE_FD] on.
pub(super) const FD: i32 = FREE_FD;

/// One instruction, as in the kernel's `struct sock_filter`: operation, how
/// many instructions to skip if a test holds and if not, and the operand.
type Instruction = (u16, u8, u8, u32);

/// Load a word of the kernel's `struct seccomp_data`.
const LOAD: u16 = 0x20;
const AND: u16 = 0x54;
const EQUAL: u16 = 0x15;
const GREATER: u16 = 0x25;
const AT_LEAST: u16 = 0x35;
const ANY_BIT: u16 = 0x45;
const RETURN: u16 = 0x06;

/// Offsets in `struct seccomp_data`.
const NUMBER: u32 = 0;
const ARCHITECTURE: u32 = 4;
const ARGUMENTS: u32 = 16;

const ALLOW: u32 = 0x7fff_0000;
const FAIL: u32 = 0x0005_0000;
const EPERM: u32 = 1;
const EOPNOTSUPP: u32 = 95;

const SETUID_OR_SETGID: u32 = 0o6000;

struct Calls {
    /// The `AUDIT_ARCH` value.
    architecture: u32,
    /// The bits of a call's number that count.
    mask: u32,
    /// Calls that set a mode, and which argument it is.
    modes: &'static [(u32, u32)],
    /// The first and last of setxattr, getxattr and listxattr with their
    /// variants, whose numbers follow each other.
    attributes: (u32, u32),
}

/// A kernel can run programs of several architectures. `fchmodat2` has the
/// same number on all of them.
const CALLS: [Calls; 3] = [
    // x86_64. Bit 30 marks a call of the x32 ABI, which Nix treats alike.
    Calls {
        architecture: 0xc000_003e,
        mask: !(1 << 30),
        modes: &[(90, 1), (91, 1), (268, 2), (452, 2)],
        attributes: (188, 196),
    },
    // i386
    Calls {
        architecture: 0x4000_0003,
        mask: !0,
        modes: &[(15, 1), (94, 1), (306, 2), (452, 2)],
        attributes: (226, 234),
    },
    // aarch64
    Calls {
        architecture: 0xc000_00b7,
        mask: !0,
        modes: &[(52, 1), (53, 2), (452, 2)],
        attributes: (5, 13),
    },
];

/// The program, in the form Bubblewrap passes to the kernel. Any other
/// architecture's calls are allowed.
fn program() -> Vec<u8> {
    let mut program: Vec<Instruction> = vec![(LOAD, 0, 0, ARCHITECTURE)];
    for calls in &CALLS {
        let mut block = vec![(LOAD, 0, 0, NUMBER), (AND, 0, 0, calls.mask)];
        for &(number, argument) in calls.modes {
            block.extend([
                (EQUAL, 0, 4, number),
                // Its low half, as both architectures are little-endian.
                (LOAD, 0, 0, ARGUMENTS + 8 * argument),
                (ANY_BIT, 0, 1, SETUID_OR_SETGID),
                (RETURN, 0, 0, FAIL | EPERM),
                (RETURN, 0, 0, ALLOW),
            ]);
        }
        block.extend([
            (AT_LEAST, 0, 1, calls.attributes.0),
            (GREATER, 0, 1, calls.attributes.1),
            (RETURN, 0, 0, ALLOW),
            (RETURN, 0, 0, FAIL | EOPNOTSUPP),
        ]);
        program.push((EQUAL, 0, block.len() as u8, calls.architecture));
        program.append(&mut block);
    }
    program.push((RETURN, 0, 0, ALLOW));
    program
        .into_iter()
        .flat_map(|(operation, holds, fails, operand)| {
            let [low, high] = operation.to_ne_bytes();
            let [a, b, c, d] = operand.to_ne_bytes();
            [low, high, holds, fails, a, b, c, d]
        })
        .collect()
}

/// The program as descriptor [FD] of a sandbox. Bubblewrap closes it.
pub(super) fn mapping() -> io::Result<command_fds::FdMapping> {
    dev_file(FD, &program(), false)
}

/// Whether builds on this host get the filter. The first probe that can tell
/// decides for the whole process, and no build is ever repeated without it.
/// Where it is chosen, a build still starts without it if it can't be prepared
/// or its arguments are the ones too many for Bubblewrap.
static CHOSEN: OnceLock<bool> = OnceLock::new();

/// Keep the answer of a probe, if it is the first.
pub(super) fn choose(works: Option<bool>) {
    if let Some(works) = works {
        let _ = CHOSEN.set(works);
    }
}

/// Whether a build gets the filter. As long as no probe could tell, each build
/// asks again and starts without one, as it would on a host that has none.
pub(super) fn chosen() -> bool {
    #[cfg(test)]
    if let Some(forced) = tests::FORCED.get() {
        return forced;
    }
    if CHOSEN.get().is_none() {
        let _ = super::probe();
    }
    CHOSEN.get().copied().unwrap_or(false)
}

#[cfg(test)]
pub(super) mod tests;
