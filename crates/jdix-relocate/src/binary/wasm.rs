//! WebAssembly objects in static libraries, as Emscripten has them for the
//! programs it links. The format is that of the WebAssembly specification and
//! the "Linking" document of its tool conventions.
//! Only the folders and files in the line tables of debug information count.
//! Those are strings that end in NUL and that only their number refers to, and
//! no size, checksum or index depends on their text.

use super::archive::{is_text, leb128, line_tables};
use crate::paths::next_reference;
use std::ops::Range;

/// The format and its version.
pub(super) const MAGIC: &[u8] = b"\0asm\x01\0\0\0";
/// The type of a relocation that writes the place of a function as four bytes,
/// the only one in a line table.
const FUNCTION_OFFSET: u8 = 8;
/// What sets an address of four bytes in a line table's program.
const SET_ADDRESS: &[u8] = &[0, 5, 2];

/// Where a relocatable object names files with a store reference, sorted by
/// start. `None` if it is no valid one or a relocation could write to a name.
pub(super) fn names(object: &[u8]) -> Option<Vec<Range<usize>>> {
    let mut at = MAGIC.len();
    let mut lines: Option<Lines> = None;
    let mut linking = false;
    let mut index = 0;
    while at < object.len() {
        let custom = object[at] == 0;
        at += 1;
        let len = leb128(object, &mut at)?;
        let end = at.checked_add(len)?;
        let section = object.get(..end)?;
        if custom {
            let len = leb128(section, &mut at)?;
            let name = section.get(at..at.checked_add(len)?)?;
            at += len;
            if name == b"linking" {
                // The version.
                (!linking && section.get(at) == Some(&2)).then_some(())?;
                linking = true;
            } else if name == b".debug_line" {
                lines.is_none().then_some(())?;
                lines = Some(Lines::read(section, at, index)?);
            } else if name.starts_with(b"reloc.") {
                // It has to follow the section it is for.
                let target = leb128(section, &mut at)?;
                (target < index).then_some(())?;
                if let Some(lines) = lines.as_ref().filter(|lines| lines.index == target) {
                    lines.check_relocations(section, at)?;
                }
            }
        }
        at = end;
        index += 1;
    }
    linking.then_some(())?;
    Some(lines.map(|lines| lines.names).unwrap_or_default())
}

/// The section with the line tables.
struct Lines {
    /// Its number in the object.
    index: usize,
    start: usize,
    names: Vec<Range<usize>>,
    /// The programs of the tables, in order. Empty if no name has a reference.
    programs: Vec<Range<usize>>,
}

impl Lines {
    /// Read the section from `start` to the end of `object`.
    fn read(object: &[u8], start: usize, index: usize) -> Option<Self> {
        let section = &object[start..];
        let mut names = Vec::new();
        let mut programs = Vec::new();
        // Other versions of the tables are only refused if they matter.
        if next_reference(section, 0).is_some() {
            programs = line_tables(section, |name, _| {
                let text = &section[name.clone()];
                if next_reference(text, 0).is_some() {
                    is_text(text).then_some(())?;
                    names.push(start + name.start..start + name.end);
                }
                Some(())
            })?;
        }
        Some(Self {
            index,
            start,
            names,
            programs,
        })
    }

    /// Check that the relocations from `at` to the end of `object` only write
    /// addresses in the programs. LLVM counts from after a section's name and
    /// not from before it, as the document says, so look at what is there.
    fn check_relocations(&self, object: &[u8], mut at: usize) -> Option<()> {
        if self.names.is_empty() {
            return Some(());
        }
        let count = leb128(object, &mut at)?;
        for _ in 0..count {
            (*object.get(at)? == FUNCTION_OFFSET).then_some(())?;
            at += 1;
            let offset = leb128(object, &mut at)?;
            // The function, and what to add to its place.
            leb128(object, &mut at)?;
            leb128(object, &mut at)?;
            let program = (self.programs).get(
                self.programs
                    .partition_point(|program| program.end <= offset),
            )?;
            (program.start + SET_ADDRESS.len() <= offset
                && offset.checked_add(4)? <= program.end
                && object[..self.start + offset].ends_with(SET_ADDRESS))
            .then_some(())?;
        }
        (at == object.len()).then_some(())
    }
}
