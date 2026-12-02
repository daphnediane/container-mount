/*
 * Copyright (c) 2026 Daphne Pfister
 * SPDX-License-Identifier: BSD-2-Clause
 * See LICENSE file for full license text
 */

//! The host side of `attach`/`detach`/`list`: parse the `containermount`
//! rows out of `mount(8)`, run `umount`, and — when built with the
//! `fskit` feature — ask FSKit to mount a `container-mount://` resource
//! itself, at a mount point the system creates under `/Volumes`
//! (`FSClient.mountSingleVolume`, macOS 27).

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

/// The scheme every mounted volume's resource URL carries.
const SCHEME: &str = "container-mount://";

/// The module `attach` mounts through; `pluginkit` knows it by this.
#[cfg(feature = "fskit")]
const MODULE_ID: &str = "io.github.daphnediane.container-mount.fskit";

/// One live mount of the module.
#[derive(Debug, Clone)]
pub struct Mount {
    /// The `TARGET` of `container-mount://TARGET`.
    pub target: String,
    pub dir: String,
    /// Kernel mount flags plus the module options (nobrowse, rdonly, …).
    pub options: Vec<String>,
}

/// Every `containermount` row in `mount(8)`. A row looks like
/// `container-mount://web on /Volumes/web (containermount, nosuid, …)`.
pub fn mounts() -> Result<Vec<Mount>> {
    let out = Command::new("/sbin/mount")
        .output()
        .context("running /sbin/mount")?;
    let out = String::from_utf8_lossy(&out.stdout);
    let mut found = Vec::new();
    for line in out.lines() {
        let Some((from, rest)) = line.split_once(" on ") else {
            continue;
        };
        let Some(target) = from.strip_prefix(SCHEME) else {
            continue;
        };
        let Some((dir, flags)) = rest.rsplit_once(" (") else {
            continue;
        };
        let flags = flags.strip_suffix(')').unwrap_or(flags);
        // `mount` prints "<type>, opt, opt" — drop the type itself.
        let mut it = flags.split(", ").map(str::to_string);
        it.next();
        found.push(Mount {
            target: target.to_string(),
            dir: dir.to_string(),
            options: it.collect(),
        });
    }
    Ok(found)
}

/// Mount `container-mount://target` at `dir` (`mount -F …`), passing
/// `options` through `-o` verbatim.
pub fn mount_at(target: &str, dir: &Path, options: &[String]) -> Result<()> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating mount point {}", dir.display()))?;
    let mut cmd = Command::new("/sbin/mount");
    cmd.args(["-F", "-t", "containermount"]);
    if !options.is_empty() {
        cmd.arg("-o").arg(options.join(","));
    }
    cmd.arg(format!("{SCHEME}{target}")).arg(dir);
    let out = cmd.output().context("running /sbin/mount")?;
    if !out.status.success() {
        bail!("mount: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Mount `container-mount://target` at a system-chosen mount point
/// under `/Volumes`, returning where it landed. macOS 27+.
#[cfg(feature = "fskit")]
pub fn mount_volumes(target: &str, options: &[String]) -> Result<PathBuf> {
    fsclient::mount(target, options)
}

#[cfg(not(feature = "fskit"))]
pub fn mount_volumes(_target: &str, _options: &[String]) -> Result<PathBuf> {
    bail!("mounting without a mount point needs a build with the `fskit` feature");
}

/// Open System Settings at the File System Extensions pane, where the
/// user can enable the module (macOS 27's `FSClient` helper).
#[cfg(feature = "fskit")]
pub fn open_settings() -> Result<()> {
    fsclient::open_settings()
}

#[cfg(feature = "fskit")]
mod fsclient {
    //! `FSClient.mountSingleVolumeForResource:bundleID:options:` — the
    //! macOS 27 management call that loads the module, activates the
    //! volume, creates a mount point under `/Volumes`, and mounts it.
    //! Needs `com.apple.developer.fskit.mount` on this binary.

    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::time::Duration;

    use anyhow::{Context, Result, bail};
    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send, sel};
    use objc2_foundation::{NSArray, NSError, NSString, NSURL};

    use super::MODULE_ID;

    /// Timeout for the whole load+activate+mount workflow.
    const MOUNT_TIMEOUT: Duration = Duration::from_secs(30);

    fn client() -> Result<Retained<AnyObject>> {
        let client: *mut AnyObject = unsafe { msg_send![class!(FSClient), sharedInstance] };
        unsafe { Retained::retain(client) }.context("FSClient is unavailable")
    }

    /// The File System Extensions settings pane.
    pub fn open_settings() -> Result<()> {
        let client = client()?;
        let opened: bool = unsafe { msg_send![&*client, openFileSystemExtensionsSettings] };
        if !opened {
            bail!("System Settings wouldn't open the File System Extensions pane");
        }
        Ok(())
    }

    /// The installed FSKit modules as `(bundleIdentifier, enabled)` —
    /// only the ones visible to this caller, so an absent entry isn't
    /// proof of absence.
    fn installed() -> Result<Vec<(String, bool)>> {
        let client = client()?;
        let (tx, rx) = mpsc::channel();
        let block = RcBlock::new(move |mods: *mut NSArray<AnyObject>, _error: *mut NSError| {
            let mut found = Vec::new();
            if !mods.is_null() {
                for m in unsafe { &*mods }.iter() {
                    let id: Retained<NSString> = unsafe { msg_send![&*m, bundleIdentifier] };
                    let enabled: bool = unsafe { msg_send![&*m, isEnabled] };
                    found.push((id.to_string(), enabled));
                }
            }
            let _ = tx.send(found);
        });
        unsafe {
            let _: () = msg_send![
                &*client,
                fetchInstalledExtensionsWithCompletionHandler: &*block
            ];
        }
        rx.recv_timeout(MOUNT_TIMEOUT)
            .context("listing FSKit extensions timed out")
    }

    /// Why a mount failed, enriched with the module's enablement when
    /// FSClient can see it.
    fn explain(mut why: String) -> anyhow::Error {
        if let Ok(installed) = installed() {
            match installed.iter().find(|(id, _)| id == MODULE_ID) {
                None => why.push_str(
                    " — is the ContainerMount module installed? \
                     (`container-mount fskit install`)",
                ),
                Some((_, false)) => why.push_str(
                    " — the ContainerMount module is installed but not enabled; \
                     `container-mount fskit settings` opens the File System \
                     Extensions pane",
                ),
                Some(_) => {}
            }
        }
        anyhow::Error::msg(why)
    }

    pub fn mount(target: &str, options: &[String]) -> Result<PathBuf> {
        let client = client()?;
        // mountSingleVolumeForResource:…:…:completionHandler: is V3 —
        // exists only on macOS 27+.
        if !unsafe {
            msg_send![&*client, respondsToSelector: sel!(
                mountSingleVolumeForResource:bundleID:options:completionHandler:
            )]
        } {
            bail!("mounting at a system mount point needs macOS 27's FSClient");
        }

        let url = NSURL::URLWithString(&NSString::from_str(&format!("container-mount://{target}")))
            .context("bad container-mount URL")?;
        let resource: *mut AnyObject = unsafe { msg_send![class!(FSGenericURLResource), alloc] };
        let resource: *mut AnyObject = unsafe { msg_send![resource, initWithURL: &*url] };
        let resource = unsafe { Retained::retain(resource) }
            .context("couldn't create the container-mount URL resource")?;

        // Same shape `mount -o` produces for the module's
        // FSTaskOptions: "-o" then the comma-joined option list.
        let opts: Vec<Retained<NSString>> = ["-o".to_string(), options.join(",")]
            .iter()
            .map(|o| NSString::from_str(o))
            .collect();
        let opts = NSArray::from_retained_slice(&opts);
        let bundle = NSString::from_str(MODULE_ID);

        let (tx, rx) = mpsc::channel();
        let block = RcBlock::new(move |path: *mut NSURL, error: *mut NSError| {
            let r = if !error.is_null() {
                Err(format!("{}", unsafe { &*error }))
            } else if path.is_null() {
                Err("FSKit returned no mount path".into())
            } else {
                match unsafe { (*path).path() } {
                    Some(p) => Ok(p.to_string()),
                    None => Err("FSKit returned a mount path with no path".into()),
                }
            };
            let _ = tx.send(r);
        });

        unsafe {
            let _: () = msg_send![
                &*client,
                mountSingleVolumeForResource: &*resource,
                bundleID: &*bundle,
                options: &*opts,
                completionHandler: &*block
            ];
        }

        let r = rx
            .recv_timeout(MOUNT_TIMEOUT)
            .context("FSKit mount timed out")?;
        let path = r.map_err(explain)?;
        Ok(PathBuf::from(path))
    }
}
