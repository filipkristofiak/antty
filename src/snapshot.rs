use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::path::{Path, PathBuf};

use crate::context::{ContentState, ContentUnavailable, PathKind, PathPresence};

/// Files larger than this are never snapshotted (avoid pulling huge blobs into memory just to
/// diff them).
pub const MAX_SNAPSHOT_BYTES: u64 = 1 << 20;

/// Read a file's full UTF-8 text content. `None` for a missing file, one over
/// `MAX_SNAPSHOT_BYTES`, or non-UTF-8 (binary) content.
pub fn read_text(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() > MAX_SNAPSHOT_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    String::from_utf8(bytes).ok()
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CapturedPath {
    pub presence: PathPresence,
    pub content: ContentState,
}

fn c_path(path: &std::ffi::OsStr) -> io::Result<CString> {
    CString::new(path.as_bytes()).map_err(|_| io::ErrorKind::InvalidInput.into())
}

fn open_at(parent: libc::c_int, path: &CString, flags: libc::c_int) -> io::Result<File> {
    // O_NONBLOCK is enforced even for a file that was regular at stat time: a
    // racing replacement with a FIFO must never block or be read.
    let fd =
        unsafe { libc::openat(parent, path.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK) };
    if fd < 0 { Err(io::Error::last_os_error()) } else { Ok(unsafe { File::from_raw_fd(fd) }) }
}

fn stat_at(parent: &File, leaf: &CString) -> io::Result<libc::stat> {
    let mut stat = std::mem::MaybeUninit::uninit();
    let result =
        unsafe { libc::fstatat(parent.as_raw_fd(), leaf.as_ptr(), stat.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
    if result != 0 { Err(io::Error::last_os_error()) } else { Ok(unsafe { stat.assume_init() }) }
}

fn parent_and_leaf(root: &Path, rel: &Path) -> io::Result<(File, CString)> {
    use std::path::Component::Normal;
    let mut parent = open_at(libc::AT_FDCWD, &c_path(root.as_os_str())?, libc::O_RDONLY | libc::O_DIRECTORY)?;
    let mut parts = rel.components().peekable();
    while let Some(Normal(part)) = parts.next() {
        let part = c_path(part)?;
        if parts.peek().is_none() {
            return Ok((parent, part));
        }
        parent = open_at(parent.as_raw_fd(), &part, libc::O_RDONLY | libc::O_DIRECTORY)?;
    }
    Err(io::ErrorKind::InvalidInput.into())
}

fn same_entry(a: &libc::stat, b: &libc::stat) -> bool {
    a.st_dev == b.st_dev && a.st_ino == b.st_ino && a.st_mode == b.st_mode
}

fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    a.dev() == b.dev()
        && a.ino() == b.ino()
        && a.mode() == b.mode()
        && a.len() == b.len()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
}

/// One entry read without following symlinks: a regular file's bytes (up to `limit`) or a
/// symlink's target. `Err` explains bytes that were not read.
pub(crate) struct CapturedBytes {
    pub presence: PathPresence,
    pub bytes: Result<Vec<u8>, ContentUnavailable>,
}

impl CapturedBytes {
    fn unavailable(presence: PathPresence, reason: ContentUnavailable) -> Self {
        Self { presence, bytes: Err(reason) }
    }

    fn stat_failure(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::NotFound {
            Self::unavailable(PathPresence::Absent, ContentUnavailable::NotCaptured)
        } else {
            Self::unavailable(PathPresence::Unknown, ContentUnavailable::Unreadable)
        }
    }
}

fn read_link_at(parent: &File, leaf: &CString) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; 1024];
    loop {
        let n = unsafe { libc::readlinkat(parent.as_raw_fd(), leaf.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        if (n as usize) < buf.len() {
            buf.truncate(n as usize);
            return Ok(buf);
        }
        buf.resize(buf.len() * 2, 0);
    }
}

/// The path resolution and leaf open never follow symlinks below the canonical
/// root. Check the opened fd as well as the path after the bounded read.
pub(crate) fn capture_bytes(root: &Path, rel: &Path, gitlink: bool, limit: u64) -> CapturedBytes {
    let root_missing = || !root.is_dir();
    let (parent, leaf) = match parent_and_leaf(root, rel) {
        Ok(parts) => parts,
        Err(_) if root_missing() => {
            return CapturedBytes::unavailable(PathPresence::Unknown, ContentUnavailable::Unstable);
        }
        Err(err) => return CapturedBytes::stat_failure(err),
    };
    let stat = match stat_at(&parent, &leaf) {
        Ok(stat) => stat,
        Err(err) => return CapturedBytes::stat_failure(err),
    };
    // `st_mode` is u16 on macOS and u32 on Linux.
    #[allow(clippy::useless_conversion)]
    let mode = u32::from(stat.st_mode);
    let kind = match stat.st_mode & libc::S_IFMT {
        libc::S_IFDIR if gitlink => PathKind::Gitlink,
        libc::S_IFDIR => PathKind::Directory,
        libc::S_IFLNK => PathKind::Symlink,
        libc::S_IFREG => PathKind::Regular,
        _ => return CapturedBytes::unavailable(PathPresence::Unknown, ContentUnavailable::NotRegular),
    };
    let entry_still_present = || {
        // Re-open the ancestry too: the originally pinned directories might
        // have been moved while we were reading the original inode.
        parent_and_leaf(root, rel)
            .and_then(|(dir, leaf)| stat_at(&dir, &leaf))
            .is_ok_and(|later| same_entry(&stat, &later))
    };
    let unstable = || CapturedBytes::unavailable(PathPresence::Unknown, ContentUnavailable::Unstable);
    let presence = PathPresence::Present { kind, mode };
    if kind == PathKind::Symlink {
        let target = read_link_at(&parent, &leaf).map_err(|_| ContentUnavailable::Unreadable);
        return if entry_still_present() { CapturedBytes { presence, bytes: target } } else { unstable() };
    }
    if kind != PathKind::Regular {
        return if entry_still_present() {
            CapturedBytes::unavailable(presence, ContentUnavailable::NotRegular)
        } else {
            unstable()
        };
    }
    let Ok(file) = open_at(parent.as_raw_fd(), &leaf, libc::O_RDONLY) else {
        return if entry_still_present() {
            CapturedBytes::unavailable(presence, ContentUnavailable::Unreadable)
        } else {
            unstable()
        };
    };
    let Ok(before) = file.metadata() else { return unstable() };
    if !before.is_file() || before.dev() != stat.st_dev as u64 || before.ino() != stat.st_ino as u64 {
        return unstable();
    }
    let bytes = if before.len() > limit {
        Err(ContentUnavailable::TooLarge)
    } else {
        let mut bytes = Vec::with_capacity(before.len() as usize);
        match (&file).take(limit + 1).read_to_end(&mut bytes) {
            Err(_) => Err(ContentUnavailable::Unreadable),
            Ok(_) if bytes.len() as u64 > limit => Err(ContentUnavailable::TooLarge),
            Ok(_) => Ok(bytes),
        }
    };
    if file.metadata().is_ok_and(|after| same_file(&before, &after)) && entry_still_present() {
        CapturedBytes { presence, bytes }
    } else {
        unstable()
    }
}

/// [`capture_bytes`] as snapshot content: UTF-8 text, or why there is none.
pub(crate) fn capture(root: &Path, rel: &Path, gitlink: bool) -> CapturedPath {
    let captured = capture_bytes(root, rel, gitlink, MAX_SNAPSHOT_BYTES);
    let content = match (captured.presence, captured.bytes) {
        (PathPresence::Absent, _) => ContentState::Absent,
        (PathPresence::Present { kind, .. }, _) if kind != PathKind::Regular => {
            ContentState::Unavailable(ContentUnavailable::NotRegular)
        }
        (_, Ok(bytes)) if !bytes.contains(&0) => match String::from_utf8(bytes) {
            Ok(text) => ContentState::Text(text.into()),
            Err(_) => ContentState::Unavailable(ContentUnavailable::Binary),
        },
        (_, Ok(_)) => ContentState::Unavailable(ContentUnavailable::Binary),
        (_, Err(reason)) => ContentState::Unavailable(reason),
    };
    CapturedPath { presence: captured.presence, content }
}

/// A unified diff (3 lines of context) between two full-file contents.
pub fn unified(old: &str, new: &str) -> String {
    similar::TextDiff::from_lines(old, new).unified_diff().context_radius(3).to_string()
}

/// The shared gitignore-respecting project walk. Nested checkout roots are excluded so each
/// file belongs only to its own checkout's disk tree and snapshot map.
pub fn project_walker(root: &Path, nested: Vec<PathBuf>) -> ignore::Walk {
    ignore::WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .filter_entry(move |e| e.file_name() != ".git" && !nested.iter().any(|path| e.path() == path))
        .build()
}
