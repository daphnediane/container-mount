/*
 * Copyright (c) 2026 Daphne Pfister
 * SPDX-License-Identifier: BSD-2-Clause
 * See LICENSE file for full license text
 */

//! `container-mount fskit …` — the FSKit front end's host side
//! (docs/design/fskit.md "The agent").
//!
//! These run from the copy of this binary inside `ContainerMount.app`
//! (its `CFBundleExecutable`), so the agent, the module beside it, and
//! the servers in its Resources are one build. `agent` is what launchd
//! starts on the module's first lookup of [`agent::SERVICE`]; `install`
//! registers the app the running binary belongs to — or, run from
//! outside one (the pkg's `/usr/local/bin` copy), the installed app.

use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use container_mount::fskit::agent::{self, Granted, Request};
use container_mount::mode;

use super::engine;

/// The launchd job (and its plist's file name).
const LABEL: &str = "io.github.daphnediane.container-mount.agent";

/// The module's bundle id, which `pluginkit` knows it by.
const MODULE_ID: &str = agent::MODULE_ID;

const APPEX: &str = "ContainerMount.appex";

const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/\
                          LaunchServices.framework/Support/lsregister";

const USAGE: &str = "\
usage: container-mount fskit COMMAND

  install     register ContainerMount.app's FSKit module and its launchd
              agent (this binary's app, else /Applications, ~/Applications)
  uninstall   remove both registrations
  status      show what's registered
  requirements  print the code requirements the module and agent pin
  settings    open System Settings at File System Extensions
  agent       the agent itself (started by launchd, not by hand)

  Then: mount -F -t containermount [-o OPTIONS] container-mount://TARGET DIR
  OPTIONS: symlinks=guarded|shares|native, user=SPEC, owners=guest|mapped,
           xattrs=user|all|off, rdonly, name=NAME (docs/design/fskit.md)";

pub fn run(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("agent") => serve(),
        Some("install") => install(),
        Some("uninstall") => uninstall(),
        Some("status") => status(),
        Some("requirements") => {
            println!("module: {}", agent::module_requirement());
            println!("agent:  {}", agent::agent_requirement());
            Ok(())
        }
        Some("settings") => super::mountfs::open_settings(),
        Some("-h" | "--help") => {
            println!("{USAGE}");
            Ok(())
        }
        _ => bail!("{USAGE}"),
    }
}

fn serve() -> ! {
    agent::serve(Some(&agent::module_requirement()), |req| {
        handle(&req).map_err(|e| format!("{e:#}"))
    })
}

/// One module request: what `container mount ls` does, minus the
/// handshake, which the module runs itself.
fn handle(req: &Request) -> Result<Granted> {
    let info = engine::inspect(false, &req.target)?;
    if info.state != "running" {
        bail!(
            "{} is {}; mounting needs a running container",
            req.target,
            info.state
        );
    }
    let user = req
        .user
        .clone()
        .or(info.user.clone())
        .unwrap_or_else(|| "0".into());
    let (fd, token, _port) = super::launch(false, &info.id, &user)?;
    Ok(Granted {
        fd,
        token,
        user,
        shares: info.shares,
    })
}

/// The app bundle the running binary is the executable of, or — run
/// from elsewhere, as `/usr/local/bin/container-mount` — the installed
/// app: the pkg's `/Applications` copy, then a `~/Applications` one.
fn this_app() -> Result<PathBuf> {
    let exe = std::env::current_exe()?.canonicalize()?;
    if let Some(app) = app_of(&exe) {
        return Ok(app.to_path_buf());
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    installed_app(Path::new("/Applications"), home.as_deref()).with_context(|| {
        format!(
            "{} isn't inside ContainerMount.app and no installed app was found — install \
             the .pkg (macOS 27+), or build one with scripts/build-fskit.sh --install",
            exe.display()
        )
    })
}

/// `X.app` when `exe` is `X.app/Contents/MacOS/…`.
fn app_of(exe: &Path) -> Option<&Path> {
    exe.parent()
        .filter(|d| d.ends_with("Contents/MacOS"))
        .and_then(Path::parent)
        .and_then(Path::parent)
        .filter(|a| a.extension().is_some_and(|e| e == "app"))
}

/// The first `ContainerMount.app` (with its module) under `system`,
/// then `home/Applications`.
fn installed_app(system: &Path, home: Option<&Path>) -> Option<PathBuf> {
    std::iter::once(system.to_path_buf())
        .chain(home.map(|h| h.join("Applications")))
        .map(|dir| dir.join("ContainerMount.app"))
        .find(|app| app.join("Contents/Extensions").join(APPEX).is_dir())
}

fn plist_path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home)
        .join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist")))
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The launchd job: started on demand by a lookup of the Mach service.
fn plist(exe: &Path) -> Result<String> {
    let exe = xml(exe.to_str().context("app path isn't UTF-8")?);
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{LABEL}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{exe}</string>
		<string>fskit</string>
		<string>agent</string>
	</array>
	<key>MachServices</key>
	<dict>
		<key>{service}</key>
		<true/>
	</dict>
	<key>ProcessType</key>
	<string>Adaptive</string>
</dict>
</plist>
"#,
        service = agent::SERVICE,
    ))
}

fn gui_domain() -> String {
    // SAFETY: getuid can't fail.
    format!("gui/{}", unsafe { libc::getuid() })
}

/// Run a tool, reporting (not failing on) a non-zero exit.
fn quietly(cmd: &mut Command) -> bool {
    cmd.stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn checked(cmd: &mut Command) -> Result<()> {
    let status = cmd
        .status()
        .with_context(|| format!("couldn't run {cmd:?}"))?;
    if !status.success() {
        bail!("{cmd:?} failed ({status})");
    }
    Ok(())
}

fn install() -> Result<()> {
    let app = this_app()?;
    let appex = app.join("Contents/Extensions").join(APPEX);
    if !appex.is_dir() {
        bail!("{} is missing — rebuild the app", appex.display());
    }
    let exe = app.join("Contents/MacOS/ContainerMount");

    // A fresh file, never written through a planted symlink.
    let path = plist_path()?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    match fs::symlink_metadata(&path) {
        Ok(_) => fs::remove_file(&path)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let contents = plist(&exe)?;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode::NEW_FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .and_then(|mut f| f.write_all(contents.as_bytes()))
        .with_context(|| format!("couldn't write {}", path.display()))?;

    let domain = gui_domain();
    quietly(Command::new("launchctl").args(["bootout", &format!("{domain}/{LABEL}")]));
    checked(
        Command::new("launchctl")
            .arg("bootstrap")
            .arg(&domain)
            .arg(&path),
    )?;
    quietly(Command::new(LSREGISTER).arg("-f").arg(&app));
    checked(Command::new("pluginkit").arg("-a").arg(&appex))?;
    let enabled = quietly(Command::new("pluginkit").args(["-e", "use", "-i", MODULE_ID]));

    println!("registered {} and the {LABEL} agent", app.display());
    if !enabled {
        println!(
            "enable it once in System Settings → General → Login Items & Extensions → \
             File System Extensions (ContainerMount)"
        );
    }
    println!("then: mount -F -t containermount container-mount://TARGET DIR");
    Ok(())
}

fn uninstall() -> Result<()> {
    let domain = gui_domain();
    quietly(Command::new("launchctl").args(["bootout", &format!("{domain}/{LABEL}")]));
    let path = plist_path()?;
    match fs::remove_file(&path) {
        Ok(()) => println!("removed {}", path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context(format!("couldn't remove {}", path.display())),
    }
    if let Ok(app) = this_app() {
        let appex = app.join("Contents/Extensions").join(APPEX);
        if quietly(Command::new("pluginkit").arg("-r").arg(&appex)) {
            println!("unregistered {}", appex.display());
        }
    }
    Ok(())
}

fn status() -> Result<()> {
    let module = Command::new("pluginkit")
        .args(["-m", "-v", "-i", MODULE_ID])
        .output()?;
    let listed = String::from_utf8_lossy(&module.stdout);
    match listed.trim() {
        "" => println!("module:  not registered"),
        line => println!("module:  {line}"),
    }
    let loaded =
        quietly(Command::new("launchctl").args(["print", &format!("{}/{LABEL}", gui_domain())]));
    println!(
        "agent:   {}",
        if loaded {
            "loaded in launchd"
        } else {
            "not loaded"
        }
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_plist_runs_the_agent_on_demand_and_escapes_the_path() {
        let p = plist(Path::new(
            "/Users/a&b/ContainerMount.app/Contents/MacOS/ContainerMount",
        ))
        .unwrap();
        assert!(p.contains(
            "<string>/Users/a&amp;b/ContainerMount.app/Contents/MacOS/ContainerMount</string>"
        ));
        assert!(p.contains(&format!("<key>{}</key>", agent::SERVICE)));
        assert!(p.contains("<string>agent</string>"));
    }

    #[test]
    fn test_app_of_takes_the_bundle_of_its_executable() {
        assert_eq!(
            app_of(Path::new(
                "/x/ContainerMount.app/Contents/MacOS/ContainerMount"
            )),
            Some(Path::new("/x/ContainerMount.app"))
        );
        assert_eq!(app_of(Path::new("/usr/local/bin/container-mount")), None);
    }

    #[test]
    fn test_installed_app_prefers_the_system_copy() {
        let root = tempfile::tempdir().unwrap();
        let system = root.path().join("sys");
        let home = root.path().join("home");
        let make = |dir: &Path| {
            fs::create_dir_all(
                dir.join("ContainerMount.app/Contents/Extensions")
                    .join(APPEX),
            )
            .unwrap();
        };
        assert_eq!(installed_app(&system, Some(&home)), None);
        make(&home.join("Applications"));
        assert_eq!(
            installed_app(&system, Some(&home)),
            Some(home.join("Applications/ContainerMount.app"))
        );
        make(&system);
        assert_eq!(
            installed_app(&system, Some(&home)),
            Some(system.join("ContainerMount.app"))
        );
    }
}
