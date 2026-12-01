/*
 * Copyright (c) 2026 Daphne Pfister
 * SPDX-License-Identifier: BSD-2-Clause
 * See LICENSE file for full license text
 */

//! File mode bits as `u32`, the type of [`Attr::perm`], `FileKind::from_mode`,
//! and std's `PermissionsExt`/`OpenOptionsExt`.
//!
//! The values come from `libc`, whose `mode_t` is `u32` on Linux but
//! `u16` on Darwin; POSIX fixes the bits themselves, so a guest's mode
//! means the same on the host. Code that works on a `libc::stat` uses
//! `libc::S_*` directly, in `mode_t`.
//!
//! [`Attr::perm`]: crate::proto::Attr::perm

#![allow(
    clippy::unnecessary_cast,
    reason = "`as u32` widens Darwin's u16 mode_t and is the identity on Linux; `From` isn't const"
)]

/// File type mask and types.
pub const S_IFMT: u32 = libc::S_IFMT as u32;
pub const S_IFREG: u32 = libc::S_IFREG as u32;
pub const S_IFDIR: u32 = libc::S_IFDIR as u32;
pub const S_IFLNK: u32 = libc::S_IFLNK as u32;
pub const S_IFCHR: u32 = libc::S_IFCHR as u32;
pub const S_IFBLK: u32 = libc::S_IFBLK as u32;
pub const S_IFIFO: u32 = libc::S_IFIFO as u32;
pub const S_IFSOCK: u32 = libc::S_IFSOCK as u32;

/// setuid, setgid, and sticky.
pub const S_ISUID: u32 = libc::S_ISUID as u32;
pub const S_ISGID: u32 = libc::S_ISGID as u32;
pub const S_ISVTX: u32 = libc::S_ISVTX as u32;

/// Owner, group, and other access.
pub const S_IRWXU: u32 = libc::S_IRWXU as u32;
pub const S_IRUSR: u32 = libc::S_IRUSR as u32;
pub const S_IWUSR: u32 = libc::S_IWUSR as u32;
pub const S_IXUSR: u32 = libc::S_IXUSR as u32;
pub const S_IRWXG: u32 = libc::S_IRWXG as u32;
pub const S_IRGRP: u32 = libc::S_IRGRP as u32;
pub const S_IXGRP: u32 = libc::S_IXGRP as u32;
pub const S_IRWXO: u32 = libc::S_IRWXO as u32;
pub const S_IROTH: u32 = libc::S_IROTH as u32;
pub const S_IXOTH: u32 = libc::S_IXOTH as u32;

// Combinations under their standard names: `ACCESSPERMS` and `ALLPERMS`
// from BSD and glibc `<sys/stat.h>` (libc doesn't export them), and the
// Linux kernel's `S_IRUGO`/`S_IXUGO` ("user, group, other").

/// Read for everyone (`0o444`).
pub const S_IRUGO: u32 = S_IRUSR | S_IRGRP | S_IROTH;

/// Execute for everyone (`0o111`).
pub const S_IXUGO: u32 = S_IXUSR | S_IXGRP | S_IXOTH;

/// Read, write, and execute for everyone (`0o777`): what a host-side
/// copy keeps.
pub const ACCESSPERMS: u32 = S_IRWXU | S_IRWXG | S_IRWXO;

/// Every permission bit (`0o7777`): what [`Attr::perm`] and the
/// mutating ops carry.
///
/// [`Attr::perm`]: crate::proto::Attr::perm
pub const ALLPERMS: u32 = S_ISUID | S_ISGID | S_ISVTX | ACCESSPERMS;

// The modes we create things with have no standard names.

/// `rwx------`: directories only their owner may enter.
pub const PRIVATE_DIRECTORY_MODE: u32 = S_IRWXU;

/// `r-xr-xr-x`: a directory nobody may change.
pub const READ_ONLY_DIRECTORY_MODE: u32 = S_IRUGO | S_IXUGO;

/// `rwxr-xr-x`: executables and the directories we create to share.
pub const EXECUTABLE_MODE: u32 = S_IRWXU | S_IRUGO | S_IXUGO;

/// `rw-r--r--`: regular files we create when the caller gave no mode.
pub const NEW_FILE_MODE: u32 = S_IWUSR | S_IRUGO;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_named_modes_are_the_familiar_octal() {
        assert_eq!(
            (ALLPERMS, ACCESSPERMS, S_IRUGO, S_IXUGO),
            (0o7777, 0o777, 0o444, 0o111)
        );
        assert_eq!(
            (
                PRIVATE_DIRECTORY_MODE,
                READ_ONLY_DIRECTORY_MODE,
                EXECUTABLE_MODE,
                NEW_FILE_MODE
            ),
            (0o700, 0o555, 0o755, 0o644)
        );
        assert_eq!(S_IFMT, 0o170000);
    }
}
