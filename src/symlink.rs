/*
 * Copyright (c) 2026 Daphne Pfister
 * SPDX-License-Identifier: BSD-2-Clause
 * See LICENSE file for full license text
 */

//! Symlink target rewriting for host presentation.
//!
//! A macOS VFS resolves symlinks itself, so a guest link
//! `/etc/x -> /Users/me/.ssh` would point into the *host*, and enough
//! `../` would climb out of the mount. Targets are therefore resolved
//! lexically with chroot semantics inside the guest root (absolute ⇒
//! from the root, `..` at the root stays there) and re-emitted as a
//! relative path from the link's directory, which can never leave the
//! volume. Lexical resolution can disagree with the guest kernel when
//! an intermediate component is itself a symlink followed by `..`; that
//! only changes *which* in-volume file is reached, never whether it
//! stays in the volume.
//!
//! A mount picks a [`Mode`]: confined (the default, and all the CLI
//! uses), confined except links into the container's host [`Share`]s,
//! or verbatim for trusted guests ([`present`]).

/// How link targets are presented on a host mount
/// (docs/design/fskit.md "Symlinks").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// Confined to the volume ([`confine`]).
    #[default]
    Guarded,
    /// Confined, except targets inside one of the container's host
    /// shares, which become that share's host path ([`Share`]).
    Shares,
    /// Verbatim, as the guest stores them — for trusted guests.
    Native,
}

impl Mode {
    /// The `symlinks=` option value.
    #[must_use]
    pub fn parse(s: &str) -> Option<Mode> {
        match s {
            "guarded" => Some(Mode::Guarded),
            "shares" => Some(Mode::Shares),
            "native" => Some(Mode::Native),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Guarded => "guarded",
            Mode::Shares => "shares",
            Mode::Native => "native",
        }
    }
}

/// A host directory shared into the guest (virtiofs): `guest` is where
/// the guest sees it, `host` where it lives on the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Share {
    guest: Vec<Vec<u8>>,
    host: Vec<u8>,
}

impl Share {
    /// A share from `container inspect`'s `destination` and `source`.
    /// Both must be absolute; the guest side is normalized lexically
    /// and the host side loses trailing slashes.
    #[must_use]
    pub fn new(guest: &[u8], host: &[u8]) -> Option<Share> {
        if !guest.starts_with(b"/") || !host.starts_with(b"/") || host.contains(&0) {
            return None;
        }
        let guest = resolve(&[], guest)
            .into_iter()
            .map(<[u8]>::to_vec)
            .collect();
        let end = host.iter().rposition(|&b| b != b'/').map_or(1, |i| i + 1);
        Some(Share {
            guest,
            host: host[..end].to_vec(),
        })
    }
}

/// Present `target` of a link in directory `link_dir` under `mode`.
/// `shares` matter only for [`Mode::Shares`]; the deepest matching
/// share wins.
#[must_use]
pub fn present(mode: Mode, shares: &[Share], link_dir: &[&[u8]], target: &[u8]) -> Vec<u8> {
    match mode {
        Mode::Native => target.to_vec(),
        Mode::Guarded => confine(link_dir, target),
        Mode::Shares => {
            if target.is_empty() {
                return Vec::new();
            }
            let resolved = resolve(link_dir, target);
            let share = shares
                .iter()
                .filter(|s| {
                    s.guest.len() <= resolved.len()
                        && s.guest.iter().zip(&resolved).all(|(a, b)| a == b)
                })
                .max_by_key(|s| s.guest.len());
            match share {
                Some(s) => {
                    let mut out = s.host.clone();
                    for c in &resolved[s.guest.len()..] {
                        if out.last() != Some(&b'/') {
                            out.push(b'/');
                        }
                        out.extend_from_slice(c);
                    }
                    out
                }
                None => confine(link_dir, target),
            }
        }
    }
}

/// `target` resolved lexically from `link_dir` with chroot semantics:
/// absolute ⇒ from the root, `..` at the root stays there.
fn resolve<'a>(link_dir: &[&'a [u8]], target: &'a [u8]) -> Vec<&'a [u8]> {
    let mut resolved: Vec<&[u8]> = if target.first() == Some(&b'/') {
        Vec::new()
    } else {
        link_dir.to_vec()
    };
    for comp in target.split(|&b| b == b'/') {
        match comp {
            b"" | b"." => {}
            b".." => {
                resolved.pop();
            }
            c => resolved.push(c),
        }
    }
    resolved
}

/// Rewrite `target` of a link living in directory `link_dir` (the
/// directory's components from the guest root) into a relative,
/// volume-confined path. An empty target stays empty (invalid anyway).
#[must_use]
pub fn confine(link_dir: &[&[u8]], target: &[u8]) -> Vec<u8> {
    if target.is_empty() {
        return Vec::new();
    }
    let resolved = resolve(link_dir, target);
    let common = link_dir
        .iter()
        .zip(&resolved)
        .take_while(|(a, b)| a == b)
        .count();
    let mut parts: Vec<&[u8]> = vec![b".."; link_dir.len() - common];
    parts.extend_from_slice(&resolved[common..]);
    if parts.is_empty() {
        return b".".to_vec();
    }
    parts.join(&b'/')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(dir: &str, target: &str) -> String {
        let comps: Vec<&[u8]> = dir
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::as_bytes)
            .collect();
        String::from_utf8(confine(&comps, target.as_bytes())).unwrap()
    }

    #[test]
    fn test_absolute_targets_become_relative_to_the_link() {
        assert_eq!(c("/usr/bin", "/usr/lib/x"), "../lib/x");
        assert_eq!(c("/etc", "/Users/me/.ssh"), "../Users/me/.ssh");
        assert_eq!(c("/", "/etc/passwd"), "etc/passwd");
        assert_eq!(c("/a/b", "/"), "../..");
        assert_eq!(c("/a", "/a"), ".");
    }

    #[test]
    fn test_relative_targets_are_clamped_at_the_root() {
        assert_eq!(c("/a", "../../../../etc/passwd"), "../etc/passwd");
        assert_eq!(c("/", ".."), ".");
        assert_eq!(c("/a/b", "../c"), "../c");
        assert_eq!(c("/a/b", "c/./d//e"), "c/d/e");
        assert_eq!(c("/a/b", "../../.."), "../..");
    }

    #[test]
    fn test_result_never_climbs_above_the_link_depth() {
        for (dir, t) in [
            ("/x/y/z", "/../../../../../q"),
            ("/x", "../../../../.."),
            ("/", "../../a"),
        ] {
            let depth = dir.split('/').filter(|s| !s.is_empty()).count();
            let out = c(dir, t);
            let ups = out.split('/').take_while(|p| *p == "..").count();
            assert!(ups <= depth, "{dir} -> {t} gave {out}");
            assert!(!out.starts_with('/'), "{out}");
        }
    }

    fn p(mode: Mode, shares: &[Share], dir: &str, target: &str) -> String {
        let comps: Vec<&[u8]> = dir
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::as_bytes)
            .collect();
        String::from_utf8(present(mode, shares, &comps, target.as_bytes())).unwrap()
    }

    fn shares() -> Vec<Share> {
        vec![
            Share::new(b"/Users/me", b"/Users/me").unwrap(),
            Share::new(b"/work/", b"/Volumes/Data/work/").unwrap(),
            Share::new(b"/work/deep", b"/elsewhere").unwrap(),
        ]
    }

    #[test]
    fn test_native_mode_is_verbatim_and_guarded_confines() {
        assert_eq!(
            p(Mode::Native, &[], "/etc", "/Users/me/.ssh"),
            "/Users/me/.ssh"
        );
        assert_eq!(p(Mode::Native, &[], "/a", "../../../x"), "../../../x");
        assert_eq!(
            p(Mode::Guarded, &shares(), "/etc", "/Users/me/.ssh"),
            "../Users/me/.ssh"
        );
    }

    #[test]
    fn test_shares_mode_maps_targets_inside_a_share_to_the_host() {
        let s = shares();
        assert_eq!(
            p(Mode::Shares, &s, "/home/me", "/Users/me/src/x"),
            "/Users/me/src/x"
        );
        // Relative targets resolve lexically before matching.
        assert_eq!(
            p(Mode::Shares, &s, "/home/me", "../../Users/me/x"),
            "/Users/me/x"
        );
        assert_eq!(
            p(Mode::Shares, &s, "/", "work/a/b"),
            "/Volumes/Data/work/a/b"
        );
        assert_eq!(p(Mode::Shares, &s, "/", "/work"), "/Volumes/Data/work");
        // The deepest share wins.
        assert_eq!(p(Mode::Shares, &s, "/", "/work/deep/q"), "/elsewhere/q");
    }

    #[test]
    fn test_shares_mode_matches_whole_components_and_confines_the_rest() {
        let s = shares();
        assert_eq!(
            p(Mode::Shares, &s, "/etc", "/Users/meow/x"),
            "../Users/meow/x"
        );
        assert_eq!(p(Mode::Shares, &s, "/etc", "/Users/me/../x"), "../Users/x");
        assert_eq!(p(Mode::Shares, &s, "/etc", "/etc/passwd"), "passwd");
        assert_eq!(p(Mode::Shares, &s, "/a", "../../../../etc"), "../etc");
        assert_eq!(p(Mode::Shares, &s, "/a", ""), "");
    }

    #[test]
    fn test_share_rejects_relative_paths_and_keeps_a_root_host() {
        assert!(Share::new(b"work", b"/w").is_none());
        assert!(Share::new(b"/w", b"w").is_none());
        let root = Share::new(b"/host", b"///").unwrap();
        assert_eq!(p(Mode::Shares, &[root], "/", "/host/etc"), "/etc");
    }

    #[test]
    fn test_mode_names_round_trip() {
        for m in [Mode::Guarded, Mode::Shares, Mode::Native] {
            assert_eq!(Mode::parse(m.as_str()), Some(m));
        }
        assert_eq!(Mode::parse("follow"), None);
    }

    #[test]
    fn test_non_utf8_components_survive() {
        let dir: Vec<&[u8]> = vec![b"d\xff"];
        assert_eq!(confine(&dir, b"/d\xff/x\xfe"), b"x\xfe".to_vec());
        assert!(confine(&dir, b"").is_empty());
    }
}
