//! The changes a program in a microVM made to its private copy of a
//! workspace.
//!
//! A microVM never writes to a workspace. It writes to a layer of its own
//! on top of a read-only view. When its command ends, the guest packs that
//! layer into an archive and the host reads it here.
//!
//! The archive comes from the guest, so nothing in it is trusted. This
//! module only turns it into a list of [`Change`]s and hands out file
//! contents. It never touches the file system. A workspace handler decides
//! what to do with each change, see [`super::Workspace::export`].
//!
//! The archive is a tar file of the upper directory of an overlayfs mount.
//! In it a character device with number 0,0 stands for a removed entry, and
//! a directory marked `trusted.overlay.opaque` stands for a directory whose
//! earlier content is gone.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek};
use std::path::Component;

use tar::{Archive, EntryType};

/// One change to a workspace. Every path is relative to the workspace and
/// made of plain names only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// A file replaces whatever is at `path`.
    File {
        path: String,
        executable: bool,
        size: u64,
    },
    /// A symbolic link replaces whatever is at `path`.
    Link { path: String, target: String },
    /// A directory is at `path`. With `replaces`, what was in a directory
    /// there before is gone.
    Dir { path: String, replaces: bool },
    /// Whatever is at `path` is gone.
    Remove { path: String },
}

impl Change {
    pub fn path(&self) -> &str {
        match self {
            Change::File { path, .. }
            | Change::Link { path, .. }
            | Change::Dir { path, .. }
            | Change::Remove { path } => path,
        }
    }

    /// True for a directory that is only there. The archive has one for
    /// each directory above a changed file. It changes nothing by itself.
    pub fn is_only_a_directory(&self) -> bool {
        matches!(
            self,
            Change::Dir {
                replaces: false,
                ..
            }
        )
    }
}

/// A change that was not made, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub path: String,
    pub why: String,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.why)
    }
}

/// A character that does not show as itself: one that moves the cursor of a
/// terminal or hides text, or one that changes the direction of text.
pub(crate) fn hides(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// What one entry of the archive is.
enum Entry {
    Change(Change),
    /// Something a workspace cannot hold, such as a device.
    Unusable(Refusal),
    /// The top directory itself, which says nothing.
    Nothing,
}

/// The changes to one workspace, as an archive that can be read again.
pub struct Changes {
    archive: File,
    complete: bool,
    list: Vec<Change>,
    /// For each change in `list`, its number among the changes in the
    /// archive. They differ when some changes were taken out.
    origin: Vec<usize>,
    unusable: Vec<Refusal>,
}

impl Changes {
    /// Native review requires the two terminating tar blocks, including
    /// the first one consumed by tar::Archive. EOF alone is ambiguous.
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    pub fn read_complete(archive: File) -> io::Result<Self> {
        let len = archive.metadata()?.len();
        if len > 256 * 1024 * 1024 || !len.is_multiple_of(512) {
            return Err(invalid("oversized or misaligned export"));
        }
        let mut changes = Self::parse(archive, 10_000)?;
        let end = changes.archive.stream_position()?;
        if end < 512 || end + 512 > len {
            return Err(invalid("missing end of archive"));
        }
        changes.archive.seek(io::SeekFrom::Start(end - 512))?;
        let mut block = [0; 512];
        for _ in 0..(len - end + 512) / 512 {
            changes.archive.read_exact(&mut block)?;
            if block != [0; 512] {
                return Err(invalid("invalid end of archive"));
            }
        }
        let mut paths = BTreeSet::new();
        for change in &changes.list {
            if !paths.insert(change.path()) {
                return Err(invalid("duplicate export path"));
            }
        }
        if !changes.unusable.is_empty() {
            return Err(invalid("export contains unsupported entries"));
        }
        changes.complete = true;
        Ok(changes)
    }

    // A filtered decision must never expose excluded entries to storage.
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    pub(crate) fn complete_archive(&self) -> io::Result<impl Read + '_> {
        if !self.complete {
            return Err(invalid("only complete exports can be saved"));
        }
        let mut file = &self.archive;
        file.rewind()?;
        Ok(file)
    }

    /// Reads the list of changes from an archive.
    pub fn read(archive: File) -> io::Result<Self> {
        Self::parse(archive, usize::MAX)
    }

    fn parse(mut archive: File, limit: usize) -> io::Result<Self> {
        let mut list = Vec::new();
        let mut unusable = Vec::new();
        for_each_entry(&mut archive, limit, |entry, _| {
            match entry {
                Entry::Change(change) => list.push(change),
                Entry::Unusable(refusal) => unusable.push(refusal),
                Entry::Nothing => {}
            }
            Ok(())
        })?;
        Ok(Self {
            archive,
            complete: false,
            origin: (0..list.len()).collect(),
            list,
            unusable,
        })
    }

    /// The same changes without those that `taken_out` names.
    pub fn without(&self, taken_out: impl Fn(&Change) -> bool) -> io::Result<Self> {
        // Clearing an ancestor would also delete an excluded file. Skip
        // that operation while still replaying approved siblings.
        let mut protected = BTreeSet::new();
        let mut kept = Vec::new();
        for (change, origin) in self.list.iter().zip(&self.origin) {
            if taken_out(change) {
                protected.extend(std::path::Path::new(change.path()).ancestors().skip(1));
            } else {
                kept.push((change, *origin));
            }
        }
        let mut rest = Self {
            complete: false,
            archive: self.archive.try_clone()?,
            list: Vec::new(),
            origin: Vec::new(),
            unusable: self.unusable.clone(),
        };
        for (change, origin) in kept {
            if protected.contains(std::path::Path::new(change.path()))
                && !change.is_only_a_directory()
            {
                rest.unusable.push(Refusal {
                    path: change.path().into(),
                    why: "replacing this directory would remove an excluded path".into(),
                });
                continue;
            }
            rest.list.push(change.clone());
            rest.origin.push(origin);
        }
        Ok(rest)
    }

    pub fn list(&self) -> &[Change] {
        &self.list
    }

    /// Entries of the archive that are not changes a workspace can take.
    pub fn unusable(&self) -> &[Refusal] {
        &self.unusable
    }

    /// True when the program changed nothing. A directory on its own, with
    /// nothing new in it, is not a change: the archive lists the parent
    /// directories of every changed file.
    pub fn is_empty(&self) -> bool {
        self.unusable.is_empty()
            && self.list.iter().all(|change| {
                matches!(
                    change,
                    Change::Dir {
                        replaces: false,
                        ..
                    }
                )
            })
    }

    /// The changes in a few words, for a person who has to decide on them.
    pub fn summary(&self) -> String {
        let count = |wanted: fn(&Change) -> bool| self.list.iter().filter(|c| wanted(c)).count();
        let files = count(|c| matches!(c, Change::File { .. }));
        let links = count(|c| matches!(c, Change::Link { .. }));
        let removed = count(|c| {
            matches!(
                c,
                Change::Remove { .. } | Change::Dir { replaces: true, .. }
            )
        });
        let mut parts = vec![format!("{files} written")];
        if links > 0 {
            parts.push(format!("{links} links"));
        }
        if removed > 0 {
            parts.push(format!("{removed} removed"));
        }
        let named: Vec<&str> = self
            .list
            .iter()
            .filter(|change| {
                !matches!(
                    change,
                    Change::Dir {
                        replaces: false,
                        ..
                    }
                )
            })
            .map(Change::path)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let more = if named.len() > SHOWN { ", ..." } else { "" };
        let shown = &named[..named.len().min(SHOWN)];
        format!("{}: {}{more}", parts.join(", "), shown.join(", "))
    }

    /// Goes through the changes in order. For a file, `content` gives its
    /// bytes.
    pub fn replay(
        &self,
        mut each: impl FnMut(&Change, &mut dyn Read) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut archive = &self.archive;
        archive.rewind()?;
        let mut number = 0;
        let mut wanted = self.origin.iter().peekable();
        for_each_entry(&mut archive, usize::MAX, |entry, content| {
            let Entry::Change(change) = entry else {
                return Ok(());
            };
            number += 1;
            match wanted.next_if_eq(&&(number - 1)) {
                Some(_) => each(&change, content),
                None => Ok(()),
            }
        })
    }
}

/// Most paths named in a summary.
const SHOWN: usize = 12;

/// Largest extended header that is read. An honest one holds a long path
/// and a few short marks.
const MAX_EXTENDED: u64 = 64 * 1024;

fn invalid(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.to_string())
}

/// What the extended header in front of an entry says about that entry.
#[derive(Default)]
struct Extended {
    path: Option<Vec<u8>>,
    link: Option<Vec<u8>>,
    /// The directory replaces what was there before.
    opaque: bool,
    /// Why the entry cannot be taken, if the header has a mark for that.
    unusable: Option<&'static str>,
}

impl Extended {
    /// Reads the records of an extended header. Each record is
    /// `<length> <key>=<value>\n`, and the length counts the whole record.
    /// The records are cut by that length and by nothing else: a value can
    /// hold any byte, a line end too.
    fn parse(mut records: &[u8]) -> io::Result<Self> {
        let malformed = || invalid("an extended header in the archive is malformed");
        let mut extended = Self::default();
        while !records.is_empty() {
            let space = records.iter().position(|byte| *byte == b' ');
            let space = space
                .filter(|at| (1..=9).contains(at))
                .ok_or_else(malformed)?;
            let digits = &records[..space];
            if !digits.iter().all(u8::is_ascii_digit) {
                return Err(malformed());
            }
            let length: usize = std::str::from_utf8(digits)
                .ok()
                .and_then(|digits| digits.parse().ok())
                .ok_or_else(malformed)?;
            if length < space + 3 || length > records.len() || records[length - 1] != b'\n' {
                return Err(malformed());
            }
            let body = &records[space + 1..length - 1];
            records = &records[length..];
            let equals = body.iter().position(|byte| *byte == b'=');
            let equals = equals.ok_or_else(malformed)?;
            let (key, value) = (&body[..equals], &body[equals + 1..]);

            match key {
                b"path" => extended.path = Some(value.to_vec()),
                b"linkpath" => extended.link = Some(value.to_vec()),
                // Only a file too large for the plain header has one.
                b"size" => extended.unusable = Some("it is too large to export"),
                b"SCHILY.xattr.trusted.overlay.opaque" => extended.opaque = value == b"y",
                // Marks that say the content or the name of the entry is
                // somewhere else. The guest mounts its layer with the
                // features that make them turned off.
                b"SCHILY.xattr.trusted.overlay.redirect"
                | b"SCHILY.xattr.trusted.overlay.metacopy" => {
                    extended.unusable = Some("it uses an overlayfs feature that is not exported");
                }
                _ if key.starts_with(b"GNU.sparse.") => {
                    extended.unusable = Some("it is stored with holes, which is not exported");
                }
                // Times, owners and other attributes are not exported.
                _ => {}
            }
        }
        Ok(extended)
    }
}

/// Goes through the entries of an archive.
///
/// The archive is read entry by entry as it is on the disk, and the
/// extended headers are read here, not by the `tar` library: its reader
/// cuts their records at each line end, so a value with a line end in it
/// hides the records after it.
fn for_each_entry(
    archive: &mut impl Read,
    limit: usize,
    mut each: impl FnMut(Entry, &mut dyn Read) -> io::Result<()>,
) -> io::Result<()> {
    let mut archive = Archive::new(archive);
    let mut extended = Extended::default();
    for (index, entry) in archive.entries()?.raw(true).enumerate() {
        if index >= limit {
            return Err(invalid("too many export entries"));
        }
        let mut entry = entry?;
        match entry.header().entry_type() {
            EntryType::XHeader => {
                if entry.size() > MAX_EXTENDED {
                    return Err(invalid("an extended header in the archive is too large"));
                }
                let mut records = Vec::new();
                entry.read_to_end(&mut records)?;
                extended = Extended::parse(&records)?;
            }
            // Headers that change how later entries are read. The guest's
            // tar does not write them.
            EntryType::XGlobalHeader | EntryType::GNULongName | EntryType::GNULongLink => {
                return Err(invalid("the archive has a kind of header that is not read"));
            }
            _ => {
                let described = describe(&entry, std::mem::take(&mut extended));
                each(described, &mut entry)?;
            }
        }
    }
    Ok(())
}

fn describe<R: Read>(entry: &tar::Entry<'_, R>, extended: Extended) -> Entry {
    let raw = match &extended.path {
        Some(path) => path.clone(),
        None => entry.path_bytes().into_owned(),
    };
    // The name goes into what a person reads, so it is made safe to show
    // here, before anything else looks at it.
    let shown: String = String::from_utf8_lossy(&raw)
        .chars()
        .map(|c| if hides(c) { '\u{fffd}' } else { c })
        .collect();
    let unusable = |why: &str| {
        Entry::Unusable(Refusal {
            path: shown.clone(),
            why: why.into(),
        })
    };
    let Ok(text) = std::str::from_utf8(&raw) else {
        return unusable("its name is not valid UTF-8");
    };
    // Such a name could change what a person sees when asked to decide.
    let unshowable = "has a character that does not show as itself";
    if text.chars().any(hides) {
        return unusable(&format!("its name {unshowable}"));
    }
    // Only plain names, one below the other. Anything else, `..` or a path
    // from the root, could name a place outside the workspace.
    let mut names = Vec::new();
    for component in std::path::Path::new(text).components() {
        match component {
            Component::CurDir => {}
            Component::Normal(name) => names.push(name.to_string_lossy().into_owned()),
            _ => return unusable("its path is not inside the workspace"),
        }
    }
    let path = names.join("/");
    if let Some(why) = extended.unusable {
        return unusable(why);
    }

    let header = entry.header();
    let kind = header.entry_type();
    if path.is_empty() {
        return match kind {
            EntryType::Directory if !extended.opaque => Entry::Nothing,
            _ => unusable("the top of the workspace cannot be replaced"),
        };
    }
    let broken = "its header cannot be read";
    let change = match kind {
        EntryType::Regular | EntryType::Continuous => {
            let (Ok(mode), Ok(size)) = (header.mode(), header.size()) else {
                return unusable(broken);
            };
            Change::File {
                path,
                executable: mode & 0o111 != 0,
                size,
            }
        }
        EntryType::Directory => Change::Dir {
            path,
            replaces: extended.opaque,
        },
        EntryType::Symlink => {
            let target = match extended.link {
                Some(target) => target,
                None => match entry.link_name_bytes() {
                    Some(target) => target.into_owned(),
                    None => return unusable("it is a link to nothing"),
                },
            };
            let Ok(target) = String::from_utf8(target) else {
                return unusable("its target is not valid UTF-8");
            };
            if target.chars().any(hides) {
                return unusable(&format!("its target {unshowable}"));
            }
            Change::Link { path, target }
        }
        EntryType::Char => match (header.device_major(), header.device_minor()) {
            (Ok(Some(0)), Ok(Some(0))) => Change::Remove { path },
            _ => return unusable("it is a device"),
        },
        _ => return unusable("it is not a file, a directory or a symbolic link"),
    };
    Entry::Change(change)
}

#[cfg(test)]
pub(crate) mod testing {
    //! Builds archives like the ones a guest hands over.

    use std::io::{Seek, Write};

    use super::*;

    pub struct Packed(tar::Builder<File>);

    impl Packed {
        pub fn new() -> Self {
            Self(tar::Builder::new(tempfile::tempfile().unwrap()))
        }

        fn header(kind: EntryType, mode: u32, size: u64) -> tar::Header {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(kind);
            header.set_mode(mode);
            header.set_size(size);
            header
        }

        /// Appends an entry whose path is taken as it is, even when it is
        /// one that no honest guest would write.
        fn append(mut self, mut header: tar::Header, path: &str, data: &[u8]) -> Self {
            let name = &mut header.as_old_mut().name;
            name[..path.len()].copy_from_slice(path.as_bytes());
            header.set_cksum();
            self.0.append(&header, data).unwrap();
            self
        }

        pub fn file(self, path: &str, data: &str) -> Self {
            let header = Self::header(EntryType::Regular, 0o644, data.len() as u64);
            self.append(header, path, data.as_bytes())
        }

        pub fn program(self, path: &str, data: &str) -> Self {
            let header = Self::header(EntryType::Regular, 0o755, data.len() as u64);
            self.append(header, path, data.as_bytes())
        }

        pub fn dir(self, path: &str) -> Self {
            self.append(Self::header(EntryType::Directory, 0o755, 0), path, b"")
        }

        /// An extended header, which is about the entry after it.
        pub fn extended(mut self, records: &[(&str, &[u8])]) -> Self {
            self.0
                .append_pax_extensions(records.iter().copied())
                .unwrap();
            self
        }

        /// A directory that replaces what was there before.
        pub fn fresh_dir(self, path: &str) -> Self {
            self.extended(&[("SCHILY.xattr.trusted.overlay.opaque", b"y")])
                .dir(path)
        }

        pub fn link(self, path: &str, target: &str) -> Self {
            let mut header = Self::header(EntryType::Symlink, 0o777, 0);
            header.set_link_name_literal(target).unwrap();
            self.append(header, path, b"")
        }

        pub fn removed(self, path: &str) -> Self {
            let mut header = Self::header(EntryType::Char, 0, 0);
            header.set_device_major(0).unwrap();
            header.set_device_minor(0).unwrap();
            self.append(header, path, b"")
        }

        pub fn device(self, path: &str) -> Self {
            let mut header = Self::header(EntryType::Char, 0o600, 0);
            header.set_device_major(1).unwrap();
            header.set_device_minor(3).unwrap();
            self.append(header, path, b"")
        }

        pub fn changes(self) -> Changes {
            Changes::read(self.archive()).unwrap()
        }

        pub fn archive(self) -> File {
            let mut archive = self.0.into_inner().unwrap();
            archive.flush().unwrap();
            archive.rewind().unwrap();
            archive
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::Packed;
    use super::*;

    #[test]
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    fn review_requires_a_complete_unambiguous_archive() {
        let mut file = Packed::new().file("a", "abc").changes().archive;
        file.rewind().unwrap();
        file.set_len(1536).unwrap();
        assert!(Changes::read_complete(file).is_err());
        let mut file = Packed::new()
            .file("a", "first")
            .file("a", "second")
            .changes()
            .archive;
        file.rewind().unwrap();
        assert!(Changes::read_complete(file).is_err());
    }

    #[test]
    fn an_archive_becomes_a_list_of_changes() {
        let changes = Packed::new()
            .dir("./")
            .dir("./src/")
            .file("./src/main.rs", "fn main() {}")
            .program("./run.sh", "#!/bin/sh")
            .link("./latest", "src/main.rs")
            .removed("./old.txt")
            .fresh_dir("./build/")
            .changes();
        let file = |path: &str, executable, size| Change::File {
            path: path.into(),
            executable,
            size,
        };
        assert_eq!(
            changes.list(),
            [
                Change::Dir {
                    path: "src".into(),
                    replaces: false
                },
                file("src/main.rs", false, 12),
                file("run.sh", true, 9),
                Change::Link {
                    path: "latest".into(),
                    target: "src/main.rs".into()
                },
                Change::Remove {
                    path: "old.txt".into()
                },
                Change::Dir {
                    path: "build".into(),
                    replaces: true
                },
            ]
        );
        assert!(changes.unusable().is_empty());
        assert_eq!(
            changes.summary(),
            "2 written, 1 links, 2 removed: build, latest, old.txt, run.sh, src/main.rs"
        );
    }

    #[test]
    fn an_archive_cannot_name_a_place_outside_the_workspace() {
        let changes = Packed::new()
            .file("../outside.txt", "x")
            .file("/etc/passwd", "x")
            .file("a/../../b", "x")
            .device("./null")
            .file("fine.txt", "x")
            .changes();
        let paths: Vec<&str> = changes.list().iter().map(Change::path).collect();
        assert_eq!(paths, ["fine.txt"]);
        let refused: Vec<&str> = changes.unusable().iter().map(|r| r.path.as_str()).collect();
        assert_eq!(
            refused,
            ["../outside.txt", "/etc/passwd", "a/../../b", "./null"]
        );
    }

    #[test]
    fn an_extended_header_is_read_by_its_lengths() {
        // What overlayfs really leaves on a directory: values that are not
        // text and can hold a line end, here with something after it that
        // looks like one more record.
        let origin: &[u8] = b"\x00\xfb\x1d\n\n41 SCHILY.xattr.trusted.overlay.opaque=y\n\x00";
        let long = format!("{}/file.txt", "d".repeat(300));
        let changes = Packed::new()
            .extended(&[("SCHILY.xattr.trusted.overlay.origin", origin)])
            .dir("kept/")
            .extended(&[
                ("SCHILY.xattr.trusted.overlay.origin", origin),
                ("SCHILY.xattr.trusted.overlay.opaque", b"y"),
            ])
            .dir("replaced/")
            // A mark is about one entry only.
            .dir("after/")
            .extended(&[("path", long.as_bytes())])
            .file("short", "x")
            .extended(&[("linkpath", b"some/where")])
            .link("link", "short")
            .extended(&[("SCHILY.xattr.trusted.overlay.redirect", b"/elsewhere")])
            .dir("moved/")
            .extended(&[("SCHILY.xattr.trusted.overlay.metacopy", b"")])
            .file("hollow", "")
            .extended(&[("size", b"99999999999")])
            .file("huge", "")
            .changes();
        let dir = |path: &str, replaces| Change::Dir {
            path: path.into(),
            replaces,
        };
        assert_eq!(
            changes.list(),
            [
                dir("kept", false),
                dir("replaced", true),
                dir("after", false),
                Change::File {
                    path: long,
                    executable: false,
                    size: 1
                },
                Change::Link {
                    path: "link".into(),
                    target: "some/where".into()
                },
            ]
        );
        let refused: Vec<&str> = changes.unusable().iter().map(|r| r.path.as_str()).collect();
        assert_eq!(refused, ["moved/", "hollow", "huge"]);
    }

    #[test]
    fn a_malformed_archive_is_not_read_at_all() {
        let read = |records: &[u8]| Extended::parse(records).map(|_| ());
        assert!(read(b"11 path=ab\n").is_ok());
        assert!(read(b"11 path=ab\n12 path=abc\n").is_ok());
        for records in [
            &b"12 path=ab\n"[..],
            b"10 path=ab\n",
            b"11 path=abc",
            b"11 path ab\n",
            b"path=ab\n",
            b"+9 path=\n",
            b"0 \n",
            b"99999999999999999999 path=ab\n",
        ] {
            assert!(read(records).is_err(), "{records:?}");
        }
    }

    #[test]
    fn a_name_cannot_change_what_a_person_sees() {
        let changes = Packed::new()
            .file("a\u{1b}[2Jb.txt", "x")
            .file("line\nend", "x")
            .file("turned\u{202e}txt.exe", "x")
            .link("link", "to\u{1b}[31m")
            .file("fine \u{4e2d}\u{6587}.txt", "x")
            .changes();
        let paths: Vec<&str> = changes.list().iter().map(Change::path).collect();
        assert_eq!(paths, ["fine \u{4e2d}\u{6587}.txt"]);
        let refused: Vec<&str> = changes.unusable().iter().map(|r| r.path.as_str()).collect();
        assert_eq!(
            refused,
            [
                "a\u{fffd}[2Jb.txt",
                "line\u{fffd}end",
                "turned\u{fffd}txt.exe",
                "link"
            ]
        );
        assert!(!changes.summary().chars().any(hides));
    }

    #[test]
    fn directories_alone_are_no_change() {
        assert!(Packed::new().dir("./").dir("./src/").changes().is_empty());
        assert!(!Packed::new().fresh_dir("./src/").changes().is_empty());
        assert!(!Packed::new().removed("./a").changes().is_empty());
    }

    #[test]
    fn changes_can_be_taken_out() {
        let changes = Packed::new()
            .file("a.txt", "first")
            .file(".envrc", "second")
            .device("null")
            .file("b.txt", "third")
            .changes();
        let rest = changes.without(|change| change.path() == ".envrc").unwrap();
        let rest = rest.without(|change| change.path() == "a.txt").unwrap();
        let paths: Vec<&str> = rest.list().iter().map(Change::path).collect();
        assert_eq!(paths, ["b.txt"]);
        assert_eq!(rest.unusable().len(), 1);
        assert_eq!(rest.summary(), "1 written: b.txt");
        let mut seen = Vec::new();
        rest.replay(|change, content| {
            let mut text = String::new();
            content.read_to_string(&mut text)?;
            seen.push((change.path().to_string(), text));
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, [("b.txt".to_string(), "third".to_string())]);
        // The first set is as it was.
        assert_eq!(changes.list().len(), 3);
    }

    #[test]
    fn replay_gives_each_file_its_content() {
        let changes = Packed::new()
            .file("a.txt", "first")
            .dir("d/")
            .file("d/b.txt", "second")
            .changes();
        // Twice, to show the archive can be read again.
        for _ in 0..2 {
            let mut seen = Vec::new();
            changes
                .replay(|change, content| {
                    let mut text = String::new();
                    content.read_to_string(&mut text)?;
                    seen.push((change.path().to_string(), text));
                    Ok(())
                })
                .unwrap();
            assert_eq!(
                seen,
                [
                    ("a.txt".to_string(), "first".to_string()),
                    ("d".to_string(), String::new()),
                    ("d/b.txt".to_string(), "second".to_string()),
                ]
            );
        }
    }
}
