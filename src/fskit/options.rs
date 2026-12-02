/*
 * Copyright (c) 2026 Daphne Pfister
 * SPDX-License-Identifier: BSD-2-Clause
 * See LICENSE file for full license text
 */

//! Mount options for the FSKit module (docs/design/fskit.md "Mount
//! options").
//!
//! FSKit hands the module `mount`'s arguments as an argv-style list:
//! `-o a,b=c` arrives as `-o` `a,b=c`, and the unary-filesystem contract
//! adds `--rdonly` and `-f`. Anything unknown or malformed fails the
//! mount — a typo'd `symlinks=natve` must not quietly mean `guarded`.
//! The generic `mount(8)` flags belong to the kernel and are accepted
//! and ignored here, except `suid`/`nosuid`, which the module also
//! reads: the safe default is stripping setuid/setgid, and `suid`
//! opts out.

use std::fmt;

use crate::proto::{NAME_MAX, USER_SPEC_MAX};
use crate::symlink::Mode;

/// Who files appear to belong to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Owners {
    /// Real guest uid/gid; the host kernel checks them as-is.
    #[default]
    Guest,
    /// The session user's ids presented as the mounting host user's.
    Mapped,
}

/// Which extended attributes the volume exposes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Xattrs {
    /// Host name `N` is guest `user.N`; only `user.*` is listed.
    #[default]
    User,
    /// `user.*` as above, plus the other guest namespaces verbatim.
    All,
    /// None: the volume reports no xattr support.
    Off,
}

/// The parsed options of one mount.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Options {
    pub symlinks: Mode,
    /// Guest user (`NAME|UID[:GID]`) that owns new files; `None` lets
    /// the agent pick the target's default.
    pub user: Option<String>,
    pub owners: Owners,
    pub xattrs: Xattrs,
    pub read_only: bool,
    /// `suid`: present setuid/setgid bits instead of dropping them. The
    /// kernel flag of the same name decides whether they're honored —
    /// a user's mount stays `nosuid` regardless; a root mount doesn't.
    pub suid: bool,
    /// `-f`: FSKit's force flag (accepted; nothing to force yet).
    pub force: bool,
    /// Volume name for Finder; `None` means the target's name.
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

fn bad(msg: impl Into<String>) -> Error {
    Error(msg.into())
}

/// Generic `mount(8)` options (and their `no` forms) that the kernel,
/// not the module, acts on.
const KERNEL: &[&str] = &[
    "async",
    "atime",
    "auto",
    "browse",
    "dev",
    "exec",
    "noatime",
    "noauto",
    "nobrowse",
    "nodev",
    "noexec",
    "nofollow",
    "noowners",
    "owners",
    "quarantine",
    "rw",
    "sync",
];

impl Options {
    /// Parse FSKit task options.
    pub fn parse<S: AsRef<str>>(args: &[S]) -> Result<Options, Error> {
        let mut o = Options::default();
        let mut it = args.iter().map(AsRef::as_ref);
        while let Some(arg) = it.next() {
            match arg {
                "--rdonly" => o.read_only = true,
                "-f" => o.force = true,
                "-o" => o.apply_list(it.next().ok_or_else(|| bad("-o needs a value"))?)?,
                a if a.starts_with("-o") => o.apply_list(&a[2..])?,
                a => return Err(bad(format!("unexpected mount argument `{a}`"))),
            }
        }
        Ok(o)
    }

    fn apply_list(&mut self, list: &str) -> Result<(), Error> {
        for opt in list.split(',').filter(|s| !s.is_empty()) {
            self.apply(opt)?;
        }
        Ok(())
    }

    fn apply(&mut self, opt: &str) -> Result<(), Error> {
        let (key, value) = match opt.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (opt, None),
        };
        let need = || value.ok_or_else(|| bad(format!("`{key}` needs a value (`{key}=…`)")));
        match key {
            "ro" | "rdonly" if value.is_none() => self.read_only = true,
            "suid" if value.is_none() => self.suid = true,
            "nosuid" if value.is_none() => self.suid = false,
            "symlinks" => {
                self.symlinks = Mode::parse(need()?)
                    .ok_or_else(|| bad("`symlinks` is one of guarded, shares, native"))?;
            }
            "owners" if value.is_some() => {
                self.owners = match need()? {
                    "guest" => Owners::Guest,
                    "mapped" => Owners::Mapped,
                    _ => return Err(bad("`owners` is one of guest, mapped")),
                };
            }
            "xattrs" => {
                self.xattrs = match need()? {
                    "user" => Xattrs::User,
                    "all" => Xattrs::All,
                    "off" => Xattrs::Off,
                    _ => return Err(bad("`xattrs` is one of user, all, off")),
                };
            }
            "user" => {
                let v = need()?;
                if v.is_empty() || v.len() > USER_SPEC_MAX || v.contains('\0') {
                    return Err(bad("`user` is NAME, UID, or UID:GID"));
                }
                self.user = Some(v.to_owned());
            }
            "name" => {
                let v = need()?;
                if v.is_empty() || v.len() > NAME_MAX || v.contains(['/', '\0']) {
                    return Err(bad("`name` must be one path component"));
                }
                self.name = Some(v.to_owned());
            }
            k if value.is_none() && KERNEL.contains(&k) => {}
            // The key, never the value: a `-o key=secret` typo must not
            // echo `secret` into `mount`'s output or the log.
            _ => return Err(bad(format!("unknown mount option `{key}`"))),
        }
        Ok(())
    }
}

/// The URL scheme the module serves (`FSSupportedSchemes`).
pub const SCHEME: &str = "container-mount";

/// The target named by a `container-mount://TARGET` resource URL. Only
/// the host part is meaningful, so anything else — a user, port, path,
/// query, fragment, or percent-escape — is refused rather than ignored.
/// Container ids and machine names are `[A-Za-z0-9_.-]`, starting with
/// a letter or digit.
pub fn target(url: &str) -> Result<String, Error> {
    let rest = url
        .split_once("://")
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case(SCHEME))
        .map(|(_, rest)| rest)
        .ok_or_else(|| bad(format!("`{url}` is not a {SCHEME}:// URL")))?;
    let host = rest.strip_suffix('/').unwrap_or(rest);
    let ok = host.len() <= NAME_MAX
        && host
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if !ok {
        return Err(bad(format!(
            "`{url}` must be {SCHEME}://TARGET with a container id or machine name"
        )));
    }
    Ok(host.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_target_takes_only_a_plain_host() {
        assert_eq!(target("container-mount://web").unwrap(), "web");
        assert_eq!(
            target("Container-Mount://my_box.1-a/").unwrap(),
            "my_box.1-a"
        );
        for bad in [
            "container-mount://",
            "container-mount:///",
            "container-mount://web/etc",
            "container-mount://root@web",
            "container-mount://web:22",
            "container-mount://web?x",
            "container-mount://web#x",
            "container-mount://w%65b",
            "container-mount://-web",
            "container-mount://..",
            "ftp://web",
            "web",
        ] {
            assert!(target(bad).is_err(), "{bad}");
        }
    }

    fn parse(args: &[&str]) -> Result<Options, Error> {
        Options::parse(args)
    }

    #[test]
    fn test_defaults_are_guarded_guest_owned_user_xattrs() {
        let o = parse(&[]).unwrap();
        assert_eq!(o, Options::default());
        assert_eq!(o.symlinks, Mode::Guarded);
        assert_eq!(
            (o.owners, o.xattrs, o.read_only),
            (Owners::Guest, Xattrs::User, false)
        );
    }

    #[test]
    fn test_option_lists_in_every_spelling() {
        let o = parse(&[
            "-o",
            "symlinks=shares,user=alice,nobrowse",
            "-oowners=mapped",
            "-o",
            "xattrs=all,name=web",
            "--rdonly",
            "-f",
        ])
        .unwrap();
        assert_eq!(o.symlinks, Mode::Shares);
        assert_eq!(o.user.as_deref(), Some("alice"));
        assert_eq!((o.owners, o.xattrs), (Owners::Mapped, Xattrs::All));
        assert_eq!(o.name.as_deref(), Some("web"));
        assert!(o.read_only && o.force);
        assert!(parse(&["-o", "ro"]).unwrap().read_only);
        // Last one wins, as with mount(8).
        let o = parse(&["-o", "symlinks=native,symlinks=guarded"]).unwrap();
        assert_eq!(o.symlinks, Mode::Guarded);
    }

    #[test]
    fn test_kernel_flags_are_accepted_but_not_ours() {
        let o = parse(&["-o", "nobrowse,nosuid,nodev,noexec,noowners,rw"]).unwrap();
        assert_eq!(o, Options::default());
        // `owners` without a value is the kernel flag, with one it's ours.
        assert!(parse(&["-o", "owners"]).is_ok());
    }

    #[test]
    fn test_suid_is_an_opt_in_and_the_last_one_wins() {
        assert!(!parse(&[]).unwrap().suid);
        assert!(parse(&["-o", "suid"]).unwrap().suid);
        assert!(!parse(&["-o", "suid,nosuid"]).unwrap().suid);
        assert!(parse(&["-o", "nosuid", "-o", "suid"]).unwrap().suid);
        assert!(parse(&["-o", "suid=1"]).is_err());
    }

    #[test]
    fn test_unknown_and_malformed_options_fail_the_mount() {
        for bad in [
            &["-o", "symlinks=natve"][..],
            &["-o", "symlinks"],
            &["-o", "follow"],
            &["-o", "owners=root"],
            &["-o", "xattrs=some"],
            &["-o", "user="],
            &["-o", "name=a/b"],
            &["-o", "nobrowse=1"],
            &["-o"],
            &["web"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        let e = parse(&["-o", "color=red"]).unwrap_err();
        assert!(e.to_string().contains("color"), "{e}");
        assert!(!e.to_string().contains("red"), "{e}");
    }
}
