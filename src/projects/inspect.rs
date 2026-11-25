//! No-follow filesystem reads whose failures are reported as candidate
//! reasons, so callers can propagate them with `?`.

use super::CandidateReason;
use crate::removal::FileStamp;
use std::ffi::OsStr;
use std::fs::{self, DirEntry, Metadata};
use std::io;
use std::path::Path;

pub(super) const VCS_ADMIN_DIRS: &[&str] = &[".git", ".hg", ".svn", ".jj", ".bzr", "_darcs"];

pub(super) fn is_vcs_admin_dir(name: &OsStr) -> bool {
    VCS_ADMIN_DIRS
        .iter()
        .any(|directory| name == OsStr::new(directory))
}

/// `symlink_metadata`, where a vanished path is `Ok(None)` and any other
/// failure is `Unreadable`.
pub(super) fn lstat(path: &Path) -> Result<Option<Metadata>, CandidateReason> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(CandidateReason::Unreadable),
    }
}

/// Directory entries sorted by name. `Ok(None)` when the directory vanished;
/// entries that vanish while reading are skipped.
pub(super) fn read_entries(directory: &Path) -> Result<Option<Vec<DirEntry>>, CandidateReason> {
    let read_dir = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(CandidateReason::Unreadable),
    };
    let mut entries = Vec::new();
    for entry in read_dir {
        match entry {
            Ok(entry) => entries.push(entry),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(CandidateReason::Unreadable),
        }
    }
    entries.sort_by_key(DirEntry::file_name);
    Ok(Some(entries))
}

/// Confirm `path` still matches `before` after it was walked. `Ok(false)`
/// means it vanished; a replaced or modified path is `ChangedDuringScan`.
pub(super) fn recheck(path: &Path, before: &Metadata) -> Result<bool, CandidateReason> {
    match lstat(path)? {
        None => Ok(false),
        Some(after) if FileStamp::from(before) != FileStamp::from(&after) => {
            Err(CandidateReason::ChangedDuringScan)
        }
        Some(_) => Ok(true),
    }
}
