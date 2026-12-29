//! Boot disks with a FAT file system, like the one that iPXE's build makes
//! with SYSLINUX.

use super::{input, jq, private, relocate, support};
use crate::{Report, binary, paths::Paths, verify_relocated};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

const SECTOR: usize = 512;
const TABLE: usize = 9;
const ROOT_ENTRIES: usize = 224;
/// Two sectors in each cluster.
const CLUSTER: usize = 2 * SECTOR;

/// An image as it is made, with the end of what is used so far.
struct Disk {
    bytes: Vec<u8>,
    table: usize,
    wide: bool,
    root: usize,
    next: usize,
}

impl Disk {
    /// One with FAT12 has the size of a floppy disk.
    fn new(wide: bool) -> Self {
        let (sectors, table) = if wide { (10_000, 20) } else { (2880, TABLE) };
        let mut bytes = vec![0; sectors * SECTOR];
        bytes[..11].copy_from_slice(b"\xeb\x58\x90SYSLINUX");
        bytes[11..13].copy_from_slice(&(SECTOR as u16).to_le_bytes());
        bytes[13] = 2;
        bytes[14] = 1;
        bytes[16] = 2;
        bytes[17..19].copy_from_slice(&(ROOT_ENTRIES as u16).to_le_bytes());
        bytes[19..21].copy_from_slice(&(sectors as u16).to_le_bytes());
        bytes[21] = 0xf0;
        bytes[22..24].copy_from_slice(&(table as u16).to_le_bytes());
        bytes[510..512].copy_from_slice(b"\x55\xaa");
        let root = (1 + 2 * table) * SECTOR;
        let mut disk = Self {
            bytes,
            table,
            wide,
            root,
            next: 2,
        };
        // The volume's name.
        disk.entry(root, b"IPXE       ", 0x08, 0, 0);
        disk
    }

    fn place(&self, cluster: usize) -> usize {
        self.root + ROOT_ENTRIES * 32 + (cluster - 2) * CLUSTER
    }

    /// Set an entry in both copies of the table.
    fn link(&mut self, cluster: usize, next: usize) {
        for copy in 0..2 {
            let table = (1 + copy * self.table) * SECTOR;
            if self.wide {
                let at = table + 2 * cluster;
                self.bytes[at..at + 2].copy_from_slice(&(next as u16).to_le_bytes());
                continue;
            }
            let at = table + cluster * 3 / 2;
            let old = u16::from_le_bytes([self.bytes[at], self.bytes[at + 1]]);
            let new = match cluster % 2 {
                0 => old & 0xf000 | (next & 0xfff) as u16,
                _ => old & 0xf | (next << 4) as u16,
            };
            self.bytes[at..at + 2].copy_from_slice(&new.to_le_bytes());
        }
    }

    /// Write to these clusters, in this order. Returns the first.
    fn write(&mut self, clusters: &[usize], contents: &[u8]) -> usize {
        assert_eq!(clusters.len(), contents.len().div_ceil(CLUSTER));
        for (n, part) in contents.chunks(CLUSTER).enumerate() {
            let at = self.place(clusters[n]);
            self.bytes[at..at + part.len()].copy_from_slice(part);
            let end = if self.wide { 0xffff } else { 0xfff };
            self.link(clusters[n], clusters.get(n + 1).copied().unwrap_or(end));
        }
        self.next = self.next.max(clusters.iter().max().unwrap() + 1);
        clusters[0]
    }

    fn append(&mut self, contents: &[u8]) -> usize {
        let count = contents.len().div_ceil(CLUSTER);
        let clusters: Vec<_> = (self.next..self.next + count).collect();
        self.write(&clusters, contents)
    }

    /// Add an entry to the directory at `at`, in its first free place.
    fn entry(&mut self, at: usize, name: &[u8; 11], attributes: u8, first: usize, size: usize) {
        let mut at = at;
        while self.bytes[at] != 0 {
            at += 32;
        }
        self.bytes[at..at + 11].copy_from_slice(name);
        self.bytes[at + 11] = attributes;
        self.bytes[at + 26..at + 28].copy_from_slice(&(first as u16).to_le_bytes());
        self.bytes[at + 28..at + 32].copy_from_slice(&(size as u32).to_le_bytes());
    }

    fn file(&mut self, name: &[u8; 11], contents: &[u8]) -> usize {
        let first = self.append(contents);
        self.entry(self.root, name, 0x20, first, contents.len());
        self.place(first)
    }

    /// Add a directory to the one at `parent`. Returns where it is.
    fn directory(&mut self, parent: usize, name: &[u8; 11]) -> usize {
        let first = self.append(&[0; CLUSTER]);
        self.entry(parent, name, 0x10, first, 0);
        let at = self.place(first);
        self.entry(at, b".          ", 0x10, first, 0);
        self.entry(at, b"..         ", 0x10, 0, 0);
        at
    }
}

/// A 32-bit library, longer than one cluster and with room in its last one.
fn library() -> Vec<u8> {
    let path = &jq()[0].store_path;
    let mut file = support::elf32(&format!("{path}/lib/ld.so"), &format!("{path}/lib"));
    file.resize(5 * CLUSTER / 2, 0);
    file
}

/// The boot disk: a program for EFI in a folder of a folder, SYSLINUX's
/// loader and its library. Also where the library is.
fn boot_disk(wide: bool) -> (Disk, usize) {
    let mut disk = Disk::new(wide);
    let efi = disk.directory(disk.root, b"EFI        ");
    // The disk's name, a part of a long name, and a deleted entry.
    disk.entry(disk.root, b"BOOT DISK  ", 0x08, 0, 0);
    disk.entry(efi, b"Along name ", 0x0f, 0, 0);
    disk.entry(efi, b"\xe5LD        ", 0x20, 9, 77);
    let boot = disk.directory(efi, b"BOOT       ");
    let first = disk.append(b"MZ\0\0 a program");
    disk.entry(boot, b"BOOTX64 EFI", 0x20, first, 14);
    disk.entry(boot, b"EMPTY      ", 0x20, 0, 0);
    disk.file(b"LDLINUX SYS", &[b'\r'; 3000]);
    let at = disk.file(b"LDLINUX C32", &library());
    (disk, at)
}

fn paths() -> Paths {
    Paths::new(Path::new("/home/user/.p"), &jq()).unwrap()
}

fn refused(what: &str, disk: &[u8]) {
    let error = binary::rewrite(&mut disk.to_vec(), &paths(), &mut Report::default());
    let error = error.expect_err(what);
    assert_eq!(error.kind(), ErrorKind::Unsupported, "{what}: {error}");
}

#[test]
fn a_library_on_a_boot_disk_is_rewritten() {
    for wide in [false, true] {
        let (disk, at) = boot_disk(wide);
        let mut library = library();
        assert!(!binary::rewrite(&mut library, &paths(), &mut Report::default()).unwrap());
        assert_ne!(library, self::library());
        let mut expected = disk.bytes.clone();
        expected[at..at + library.len()].copy_from_slice(&library);
        let mut data = disk.bytes.clone();
        let mut report = Report::default();
        assert!(!binary::rewrite(&mut data, &paths(), &mut report).unwrap());
        assert!(data == expected, "{wide}");
        assert_eq!(report.elf_files_changed, 1);
    }
}

#[test]
fn a_boot_disk_is_relocated_and_verified() {
    let objects = jq();
    let (source, output) = (private(), private());
    for object in &objects {
        fs::create_dir(input(source.path(), object)).unwrap();
    }
    let (disk, at) = boot_disk(false);
    let file = input(source.path(), &objects[5]).join("ipxe-efi.usb");
    fs::write(&file, &disk.bytes).unwrap();
    let report = relocate(source.path(), output.path(), output.path(), &objects).unwrap();
    let verified = verify_relocated(source.path(), output.path(), &objects).unwrap();
    assert_eq!(verified, report);
    let data = fs::read(report.objects[5].path.join("ipxe-efi.usb")).unwrap();
    assert_eq!(data.len(), disk.bytes.len());
    let local = report.objects[0].path.to_str().unwrap().as_bytes();
    let library = &data[at..at + library().len()];
    assert!(memchr::memmem::find(library, local).is_some());
}

/// A store path anywhere but in an ELF file.
#[test]
fn a_boot_disk_with_another_reference_is_refused() {
    let path = jq()[0].store_path.clone().into_bytes();
    let wide: Vec<u8> = path.iter().flat_map(|&byte| [byte, 0]).collect();
    let zip = [b"PK\x03\x04", &path[..]].concat();
    let with = |what: &str, contents: &[u8]| {
        let (mut disk, _) = boot_disk(false);
        disk.file(b"OTHER      ", contents);
        refused(what, &disk.bytes);
    };
    with("text", &path);
    with("UTF-16", &wide);
    with("ZIP", &zip);
    with("a ZIP without a path", b"PK\x03\x04");
    with("gzip", b"\x1f\x8b\x08\0");

    let (disk, at) = boot_disk(false);
    let write = |what: &str, at: usize| {
        for text in [&path, &wide] {
            let at = at.min(disk.bytes.len() - text.len());
            let mut bytes = disk.bytes.clone();
            bytes[at..at + text.len()].copy_from_slice(text);
            refused(what, &bytes);
        }
    };
    write("boot sector", 100);
    write("root directory", disk.root + 100 * 32);
    write("behind the library", at + library().len());
    write("across its end", at + library().len() - 20);
    write("a free cluster", disk.place(disk.next + 3));
    write("the end", disk.bytes.len() - path.len());
}

#[test]
fn a_library_in_pieces_is_refused() {
    let library = library();
    let mut disk = Disk::new(false);
    let first = disk.write(&[2, 3, 4], &library);
    disk.entry(disk.root, b"LDLINUX C32", 0x20, first, library.len());
    binary::rewrite(&mut disk.bytes.clone(), &paths(), &mut Report::default()).unwrap();
    for clusters in [[2, 3, 5], [4, 3, 2], [2, 4, 3]] {
        let mut disk = Disk::new(false);
        let first = disk.write(&clusters, &library);
        disk.entry(disk.root, b"LDLINUX C32", 0x20, first, library.len());
        refused("pieces", &disk.bytes);
    }
    // A path that no search of the image finds, as it is cut.
    let mut text = vec![b'x'; CLUSTER - 20];
    text.extend(jq()[0].store_path.as_bytes());
    let (mut disk, _) = boot_disk(false);
    let next = disk.next;
    let first = disk.write(&[next, next + 5], &text);
    disk.entry(disk.root, b"TEXT       ", 0x20, first, text.len());
    refused("cut path", &disk.bytes);
}

#[test]
fn a_damaged_boot_disk_is_refused() {
    let (disk, at) = boot_disk(false);
    let first = (at - disk.place(2)) / CLUSTER + 2;
    let case = |what: &str, change: &dyn Fn(&mut Disk)| {
        let (mut disk, _) = boot_disk(false);
        change(&mut disk);
        refused(what, &disk.bytes);
    };
    case("other bytes behind it", &|disk| {
        disk.bytes.extend([0; SECTOR])
    });
    case("cut off", &|disk| disk.bytes.truncate(2879 * SECTOR));
    case("tables that differ", &|disk| disk.bytes[SECTOR + 3000] ^= 1);
    case("no signature", &|disk| disk.bytes[510] = 0);
    case("sector size", &|disk| disk.bytes[12] = 3);
    case("no clusters", &|disk| disk.bytes[13] = 0);
    case("no table", &|disk| disk.bytes[22] = 0);
    case("a table that is too small", &|disk| {
        disk.bytes[13] = 1;
        disk.bytes[22] = 3;
    });
    case("a loop", &|disk| disk.link(first + 2, first));
    case("a shared cluster", &|disk| disk.link(first + 2, 2));
    case("a free cluster", &|disk| disk.link(first, 0));
    case("a bad cluster", &|disk| disk.link(first + 2, 0xff7));
    case("a cluster out of range", &|disk| disk.link(first, 0xfe0));
    case("too few clusters", &|disk| disk.link(first, 0xfff));
    case("a file in the same place", &|disk| {
        disk.entry(disk.root, b"SAME       ", 0x20, first, library().len());
    });
    case("a directory in itself", &|disk| {
        let efi = disk.place(2);
        disk.entry(efi, b"SELF       ", 0x10, 2, 0);
    });
    case("a label with a cluster", &|disk| {
        let first = disk.append(b"\x1f\x8b\x08 gzip");
        disk.entry(disk.root, b"INITRD     ", 0x28, first, 8);
    });
    case("an empty file with a cluster", &|disk| {
        disk.entry(disk.root, b"NONE       ", 0x20, disk.next, 0);
    });
    // The library is found, but its program headers are outside it.
    let mut damaged = disk.bytes;
    damaged[at + 28..at + 32].fill(0xff);
    refused("damaged library", &damaged);
}

/// Whatever a byte of the tables is, no reference stays.
#[test]
fn no_reference_stays_in_a_changed_boot_disk() {
    let (disk, _) = boot_disk(false);
    let store = jq()[0].store_path.clone().into_bytes();
    let head = (0..64).chain(SECTOR..SECTOR + 40);
    let directories = [disk.root, disk.place(2), disk.place(3)];
    let places = head.chain(directories.iter().flat_map(|&at| at..at + 160));
    for at in places {
        for flip in [1, 0x10, 0x80, 0xff] {
            let mut bytes = disk.bytes.clone();
            bytes[at] ^= flip;
            if binary::rewrite(&mut bytes, &paths(), &mut Report::default()).is_ok() {
                assert!(memchr::memmem::find(&bytes, &store).is_none(), "{at}");
            }
        }
    }
}
