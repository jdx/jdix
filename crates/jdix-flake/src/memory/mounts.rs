//! The mounts in `/proc/self/mountinfo`, and which of them paths lead to.
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;

pub(super) struct Mount<'a> {
    id: &'a [u8],
    parent: &'a [u8],
    /// The directory of the filesystem that is mounted.
    pub(super) root: PathBuf,
    pub(super) point: PathBuf,
    pub(super) filesystem: &'a [u8],
    /// The options of the filesystem, not those of this mount.
    options: &'a [u8],
}

impl Mount<'_> {
    pub(super) fn has_option(&self, name: &str) -> bool {
        self.options
            .split(|b| *b == b',')
            .any(|option| option == name.as_bytes())
    }
}

pub(super) struct Mounts<'a>(Vec<Mount<'a>>);

impl<'a> Mounts<'a> {
    /// `None` if a line cannot be understood.
    pub(super) fn parse(table: &'a [u8]) -> Option<Self> {
        let lines = table.split(|b| *b == b'\n').filter(|line| !line.is_empty());
        lines.map(parse).collect::<Option<_>>().map(Self)
    }

    /// The mounts that `wanted` accepts and that paths still lead to.
    pub(super) fn visible(
        &self,
        wanted: impl Fn(&Mount<'a>) -> bool,
    ) -> impl Iterator<Item = &Mount<'a>> {
        let found = self.0.iter().filter(move |mount| wanted(mount));
        found.filter(|mount| !self.is_hidden(mount))
    }

    /// Whether another mount covers this one: one over it at the same point,
    /// or one over a directory above it or above a mount it sits in.
    fn is_hidden(&self, mount: &Mount) -> bool {
        // The root of a namespace can name itself as its parent.
        let inside = |id| self.0.iter().filter(move |m| m.parent == id && m.id != id);
        if inside(mount.id).any(|over| over.point == mount.point) {
            return true;
        }
        std::iter::successors(Some(mount), |mount| {
            self.0.iter().find(|m| m.id == mount.parent)
        })
        // The mounts are a tree, but do not loop forever if they are not.
        .take(self.0.len())
        .any(|mount| {
            inside(mount.parent)
                .any(|other| other.point != mount.point && mount.point.starts_with(&other.point))
        })
    }
}

fn parse(line: &[u8]) -> Option<Mount<'_>> {
    let mut fields = line.split(|b| *b == b' ');
    let (id, parent) = (fields.next()?, fields.next()?);
    // The device comes before these.
    let (root, point) = (unescape(fields.nth(1)?), unescape(fields.next()?));
    // A lone `-` ends the optional fields.
    let mut fields = fields.skip_while(|field| *field != b"-").skip(1);
    let filesystem = fields.next()?;
    // The source comes before the options.
    let options = fields.nth(1)?;
    Some(Mount {
        id,
        parent,
        root,
        point,
        filesystem,
        options,
    })
}

/// Some characters are written as a backslash and three octal digits.
fn unescape(field: &[u8]) -> PathBuf {
    let mut path = Vec::with_capacity(field.len());
    let mut rest = field;
    while let Some((&first, tail)) = rest.split_first() {
        rest = tail;
        path.push(first);
        if first == b'\\'
            && let Some(digits) = tail.get(..3)
            && let Ok(digits) = std::str::from_utf8(digits)
            && let Ok(byte) = u8::from_str_radix(digits, 8)
        {
            *path.last_mut().expect("just pushed") = byte;
            rest = &tail[3..];
        }
    }
    PathBuf::from(OsString::from_vec(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn covered_mounts_are_hidden() {
        let table = b"\
            1 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
            2 1 0:2 / /a rw shared:1 master:2 - tmpfs tmpfs rw\n\
            3 2 0:3 / /a/b rw - tmpfs tmpfs rw\n\
            4 3 0:4 / /a/b/c rw - tmpfs tmpfs rw\n\
            5 2 0:5 / /a rw - tmpfs tmpfs rw\n\
            6 5 0:6 / /a/b rw - tmpfs tmpfs rw\n\
            7 1 0:7 / /ab rw - tmpfs tmpfs rw\n\
            8 1 0:8 / /d/e rw - tmpfs tmpfs rw\n\
            9 1 0:9 / /d rw - tmpfs tmpfs rw\n";
        let mounts = Mounts::parse(table).unwrap();
        let visible: Vec<_> = mounts.visible(|_| true).map(|mount| mount.id).collect();
        // 5 covers 2 at the same point, with 3 and 4 in it. 9 covers 8.
        assert_eq!(visible, [b"1", b"5", b"6", b"7", b"9"]);
        // One that is not a tree still ends.
        let loops = b"1 2 0:1 / /a rw - tmpfs tmpfs rw\n2 1 0:2 / /b rw - tmpfs tmpfs rw\n";
        assert_eq!(Mounts::parse(loops).unwrap().visible(|_| true).count(), 2);
        assert!(Mounts::parse(b"1 1 8:1 / / rw\n").is_none());
    }

    #[test]
    fn paths_are_unescaped_once() {
        let path = |field: &[u8]| unescape(field).into_os_string().into_vec();
        assert_eq!(path(br"/a\040b\011c\012d\043e"), b"/a b\tc\nd#e");
        assert_eq!(path(br"/a\134x2db"), br"/a\x2db");
        assert_eq!(path(br"/a\134040b"), br"/a\040b");
        assert_eq!(path(br"/a\04"), br"/a\04");
    }
}
