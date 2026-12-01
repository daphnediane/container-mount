/*
 * Copyright (c) 2026 Daphne Pfister
 * SPDX-License-Identifier: BSD-2-Clause
 * See LICENSE file for full license text
 */

//! How guest attributes are presented on the host mount: file ids,
//! owners, and xattr names (docs/design/fskit.md).

use super::options::{Owners, Xattrs};

/// FSKit's id for the root directory (`FSItemIDRootDirectory`); 0 and
/// 1 are reserved.
pub const ROOT_FILE_ID: u64 = 2;

const HASHED: u64 = 1 << 63;

/// Unique file ids for one volume. The served tree spans several guest
/// filesystems whose inode numbers overlap, and host tools (`cp -a`,
/// `rsync -H`, `tar`) take equal ids on one device for hard links. Files on
/// the root's filesystem keep their guest inode number; everything else
/// gets a 63-bit hash of `(dev, ino)` with the top bit set, which can't
/// collide with a real inode number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileIds {
    root_dev: u64,
    root_ino: u64,
}

impl FileIds {
    #[must_use]
    pub fn new(root_dev: u64, root_ino: u64) -> FileIds {
        FileIds { root_dev, root_ino }
    }

    #[must_use]
    pub fn id(&self, dev: u64, ino: u64) -> u64 {
        if dev == self.root_dev {
            if ino == self.root_ino {
                return ROOT_FILE_ID;
            }
            if (ROOT_FILE_ID + 1..HASHED).contains(&ino) {
                return ino;
            }
        }
        HASHED | (mix(dev ^ mix(ino)) & !HASHED)
    }
}

/// SplitMix64's finalizer: a cheap, well-distributed 64-bit mix.
fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Owner presentation under `owners=`: with [`Owners::Mapped`], the
/// session user's guest ids appear as the host user's, in both
/// directions; nothing else changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnerMap {
    mode: Owners,
    guest: (u32, u32),
    host: (u32, u32),
}

impl OwnerMap {
    #[must_use]
    pub fn new(mode: Owners, guest: (u32, u32), host: (u32, u32)) -> OwnerMap {
        OwnerMap { mode, guest, host }
    }

    /// Guest ids as the host sees them.
    #[must_use]
    pub fn to_host(&self, uid: u32, gid: u32) -> (u32, u32) {
        match self.mode {
            Owners::Guest => (uid, gid),
            Owners::Mapped => (
                if uid == self.guest.0 {
                    self.host.0
                } else {
                    uid
                },
                if gid == self.guest.1 {
                    self.host.1
                } else {
                    gid
                },
            ),
        }
    }

    /// Host ids (a `chown` from the host) as guest ids.
    #[must_use]
    pub fn to_guest(&self, uid: u32, gid: u32) -> (u32, u32) {
        match self.mode {
            Owners::Guest => (uid, gid),
            Owners::Mapped => (
                if uid == self.host.0 {
                    self.guest.0
                } else {
                    uid
                },
                if gid == self.host.1 {
                    self.guest.1
                } else {
                    gid
                },
            ),
        }
    }
}

/// Linux namespaces other than `user.` that `xattrs=all` shows verbatim.
const OTHER_NAMESPACES: &[&[u8]] = &[b"security.", b"trusted.", b"system."];

/// The guest name for host xattr `name`, or `None` when the volume
/// doesn't expose xattrs.
#[must_use]
pub fn xattr_to_guest(mode: Xattrs, name: &[u8]) -> Option<Vec<u8>> {
    match mode {
        Xattrs::Off => None,
        Xattrs::All if OTHER_NAMESPACES.iter().any(|p| name.starts_with(p)) => Some(name.to_vec()),
        Xattrs::User | Xattrs::All => Some([b"user.", name].concat()),
    }
}

/// The host name for guest xattr `name`, or `None` to hide it.
#[must_use]
pub fn xattr_to_host(mode: Xattrs, name: &[u8]) -> Option<Vec<u8>> {
    match mode {
        Xattrs::Off => None,
        _ if name.len() > 5 && name.starts_with(b"user.") => Some(name[5..].to_vec()),
        Xattrs::All if OTHER_NAMESPACES.iter().any(|p| name.starts_with(p)) => Some(name.to_vec()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_root_filesystem_keeps_inode_numbers_and_the_root_is_two() {
        let ids = FileIds::new(254, 2);
        assert_eq!(ids.id(254, 2), ROOT_FILE_ID);
        assert_eq!(ids.id(254, 12345), 12345);
        // An overlay root whose inode isn't 2: inode 2 elsewhere on it
        // must not pose as the root, nor 0/1 as FSKit's reserved ids.
        let ids = FileIds::new(7, 900);
        assert_eq!(ids.id(7, 900), ROOT_FILE_ID);
        for ino in [0, 1, 2] {
            assert!(ids.id(7, ino) & HASHED != 0, "{ino}");
        }
    }

    #[test]
    fn test_other_filesystems_hash_apart() {
        let ids = FileIds::new(254, 2);
        let tmpfs = ids.id(31, 12345);
        assert_ne!(tmpfs, 12345);
        assert!(tmpfs & HASHED != 0);
        assert_ne!(tmpfs, ids.id(32, 12345));
        assert_ne!(tmpfs, ids.id(31, 12346));
        assert_eq!(tmpfs, ids.id(31, 12345), "stable within a volume");
    }

    #[test]
    fn test_mapped_owners_swap_only_the_session_user() {
        let m = OwnerMap::new(Owners::Mapped, (1000, 1000), (501, 20));
        assert_eq!(m.to_host(1000, 1000), (501, 20));
        assert_eq!(m.to_host(0, 0), (0, 0));
        assert_eq!(m.to_guest(501, 20), (1000, 1000));
        assert_eq!(m.to_guest(0, 1000), (0, 1000));
        let g = OwnerMap::new(Owners::Guest, (1000, 1000), (501, 20));
        assert_eq!(g.to_host(1000, 1000), (1000, 1000));
    }

    #[test]
    fn test_xattr_names_map_through_the_user_namespace() {
        let q = b"com.apple.quarantine";
        assert_eq!(
            xattr_to_guest(Xattrs::User, q).unwrap(),
            b"user.com.apple.quarantine"
        );
        assert_eq!(
            xattr_to_host(Xattrs::User, b"user.com.apple.quarantine").unwrap(),
            q
        );
        assert_eq!(xattr_to_host(Xattrs::User, b"security.selinux"), None);
        assert_eq!(xattr_to_host(Xattrs::User, b"user."), None);
        // `all` adds the other namespaces verbatim.
        assert_eq!(
            xattr_to_host(Xattrs::All, b"security.selinux").unwrap(),
            b"security.selinux"
        );
        assert_eq!(
            xattr_to_guest(Xattrs::All, b"trusted.x").unwrap(),
            b"trusted.x"
        );
        assert_eq!(
            xattr_to_guest(Xattrs::All, q).unwrap(),
            b"user.com.apple.quarantine"
        );
        assert_eq!(xattr_to_guest(Xattrs::Off, q), None);
        assert_eq!(xattr_to_host(Xattrs::Off, b"user.x"), None);
    }
}
