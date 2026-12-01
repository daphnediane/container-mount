/*
 * Copyright (c) 2026 Daphne Pfister
 * SPDX-License-Identifier: BSD-2-Clause
 * See LICENSE file for full license text
 */

//! The module's principal class: an `FSUnaryFileSystem` that turns one
//! `container-mount://TARGET` resource into one [`Volume`]
//! (docs/design/fskit.md "The module").

use std::ffi::{c_char, c_int};
use std::os::unix::net::UnixStream;
use std::ptr::null_mut;
use std::sync::Mutex;

use block2::DynBlock;
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyObject, NSObjectProtocol};
use objc2::{AnyThread, ClassType, DefinedClass, define_class, msg_send};
use objc2_foundation::{NSError, NSObject, NSString, NSUUID};

use super::agent;
use super::options::{self, Options, Owners};
use super::present::OwnerMap;
use super::sys::*;
use super::volume::Volume;
use crate::client::Client;
use crate::connect::Stream;
use crate::symlink::Share;

/// `EXExtensionPrincipalClass` in the module's `Info.plist`.
pub const PRINCIPAL_CLASS: &str = "ContainerMountFileSystem";

unsafe extern "C" {
    fn NSLog(format: *const NSString, ...);
    fn NSExtensionMain(argc: c_int, argv: *const *const c_char) -> c_int;
}

/// Write to the unified log (Console.app, `log stream --process
/// ContainerMount`); the extension has no terminal.
fn log(msg: &str) {
    let format = NSString::from_str("container-mount: %@");
    let msg = NSString::from_str(msg);
    unsafe { NSLog(&*format, &*msg as *const NSString) };
}

pub struct State {
    volume: Mutex<Option<Retained<Volume>>>,
}

define_class!(
    #[unsafe(super(FSUnaryFileSystem, NSObject))]
    #[name = "ContainerMountFileSystem"]
    #[ivars = State]
    pub struct FileSystem;

    impl FileSystem {
        #[unsafe(method_id(init))]
        fn init(this: Allocated<Self>) -> Retained<Self> {
            let this = this.set_ivars(State {
                volume: Mutex::new(None),
            });
            unsafe { msg_send![super(this), init] }
        }
    }

    unsafe impl NSObjectProtocol for FileSystem {}

    unsafe impl FSUnaryFileSystemOperations for FileSystem {
        #[unsafe(method(probeResource:replyHandler:))]
        fn probe(&self, resource: &FSResource, reply: &DynBlock<dyn Fn(*mut FSProbeResult, *mut NSError)>) {
            let result = match url_target(resource) {
                Ok(target) => {
                    let id = FSContainerIdentifier::initWithUUID(FSContainerIdentifier::alloc(), &NSUUID::new());
                    FSProbeResult::usableProbeResultWithName_containerID(&NSString::from_str(&target), &id)
                }
                Err(_) => FSProbeResult::notRecognizedProbeResult(),
            };
            reply.call((Retained::as_ptr(&result).cast_mut(), null_mut()));
        }

        #[unsafe(method(loadResource:options:replyHandler:))]
        fn load(
            &self,
            resource: &FSResource,
            options: &FSTaskOptions,
            reply: &DynBlock<dyn Fn(*mut FSVolume, *mut NSError)>,
        ) {
            let args: Vec<String> = options.taskOptions().iter().map(|s| s.to_string()).collect();
            match self.load_volume(resource, &args) {
                Ok(volume) => {
                    self.setContainerStatus(&FSContainerStatus::ready());
                    reply.call((Retained::as_ptr(&volume).cast_mut().cast(), null_mut()));
                }
                Err((code, msg)) => {
                    log(&msg);
                    reply.call((null_mut(), Retained::as_ptr(&posix_error(code)).cast_mut()));
                }
            }
        }

        #[unsafe(method(unloadResource:options:replyHandler:))]
        fn unload(&self, _resource: &FSResource, _options: &FSTaskOptions, reply: &DynBlock<dyn Fn(*mut NSError)>) {
            // Dropping the volume drops its session; the server exits.
            self.ivars().volume.lock().unwrap_or_else(|e| e.into_inner()).take();
            reply.call((null_mut(),));
        }

        #[unsafe(method(didFinishLoading))]
        fn did_finish_loading(&self) {}
    }
);

fn url_target(resource: &FSResource) -> Result<String, options::Error> {
    let any: &AnyObject = resource;
    let url = any
        .downcast_ref::<FSGenericURLResource>()
        .and_then(|r| r.url().absoluteString())
        .map(|s| s.to_string())
        .unwrap_or_default();
    options::target(&url)
}

impl FileSystem {
    fn load_volume(
        &self,
        resource: &FSResource,
        args: &[String],
    ) -> Result<Retained<Volume>, (c_int, String)> {
        let target = url_target(resource).map_err(|e| (libc::EINVAL, e.to_string()))?;
        let options = Options::parse(args).map_err(|e| (libc::EINVAL, e.to_string()))?;
        let mut slot = self
            .ivars()
            .volume
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            return Err((libc::EBUSY, format!("{target} is already loaded")));
        }
        let granted = agent::request(&agent::Request {
            target: target.clone(),
            user: options.user.clone(),
            read_only: options.read_only,
        })
        .map_err(|e| (libc::EIO, format!("{target}: {e}")))?;
        let client = Client::handshake(Stream::Unix(UnixStream::from(granted.fd)), &granted.token)
            .map_err(|e| (libc::EIO, format!("{target}: {e}")))?;
        let shares = granted
            .shares
            .iter()
            .filter_map(|(guest, host)| Share::new(guest.as_bytes(), host.as_bytes()))
            .collect();
        let owners = match options.owners {
            Owners::Guest => OwnerMap::new(Owners::Guest, (0, 0), (0, 0)),
            Owners::Mapped => {
                let u = client
                    .lookup_user(granted.user.as_bytes())
                    .map_err(|e| (libc::EIO, format!("{target}: user `{}`: {e}", granted.user)))?;
                // SAFETY: getuid/getgid can't fail.
                let host = unsafe { (libc::getuid(), libc::getgid()) };
                OwnerMap::new(Owners::Mapped, (u.uid, u.gid), host)
            }
        };
        let name = options.name.clone().unwrap_or_else(|| target.clone());
        let volume = Volume::new(client, options, shares, owners, &name);
        *slot = Some(volume.clone());
        Ok(volume)
    }
}

/// The extension's `main`: register the principal class, then hand the
/// process to Foundation's extension runtime.
pub fn run() -> ! {
    ensure_volume_operations();
    let _ = FileSystem::class();
    let args: Vec<std::ffi::CString> = std::env::args_os()
        .filter_map(|a| std::ffi::CString::new(a.into_encoded_bytes()).ok())
        .collect();
    let mut argv: Vec<*const c_char> = args.iter().map(|a| a.as_ptr()).collect();
    argv.push(std::ptr::null());
    let code = unsafe { NSExtensionMain(args.len() as c_int, argv.as_ptr()) };
    std::process::exit(code)
}

#[cfg(test)]
mod tests {
    use objc2::ClassType;
    use objc2::runtime::{AnyClass, AnyProtocol};

    use super::FileSystem;
    use crate::fskit::volume::{Item, Volume};

    /// Registering the classes runs objc2's debug checks: every method
    /// we define under an FSKit protocol must be one of that protocol's
    /// own, and every required one must be there.
    #[test]
    fn test_classes_register_and_conform_to_the_fskit_protocols() {
        crate::fskit::sys::ensure_volume_operations();
        let conforms = |class: &AnyClass, name: &str| {
            let p = AnyProtocol::get(&std::ffi::CString::new(name).unwrap())
                .unwrap_or_else(|| panic!("FSKit protocol {name} not loaded"));
            assert!(
                class.conforms_to(p),
                "{} doesn't conform to {name}",
                class.name().to_string_lossy()
            );
        };
        conforms(FileSystem::class(), "FSUnaryFileSystemOperations");
        for p in [
            "FSVolumeOperations",
            "FSVolumeCommonOperations",
            "FSVolumePathConfOperations",
            "FSVolumeOpenCloseOperations",
            "FSVolumeReadWriteOperations",
            "FSVolumeXattrOperations",
        ] {
            conforms(Volume::class(), p);
        }
        assert_eq!(
            Item::class().superclass().unwrap().name().to_str(),
            Ok("FSItem")
        );
    }

    /// objc2 doesn't compare signatures: every method we implement must
    /// have FSKit's type encoding (offsets aside), or a call is UB.
    #[test]
    fn test_method_encodings_match_the_fskit_protocols() {
        crate::fskit::sys::ensure_volume_operations();
        let strip = |t: &str| {
            t.chars()
                .filter(|c| !c.is_ascii_digit())
                .collect::<String>()
        };
        let compared = std::cell::Cell::new(0);
        let check = |class: &AnyClass, proto: &str| {
            use objc2::ffi;
            use std::ffi::CStr;
            let p = AnyProtocol::get(&std::ffi::CString::new(proto).unwrap()).unwrap();
            for required in [true, false] {
                let mut n = 0;
                // SAFETY: the runtime returns `n` descriptions (or null),
                // freed below; type strings are static.
                unsafe {
                    let list = ffi::protocol_copyMethodDescriptionList(
                        p,
                        objc2::runtime::Bool::new(required),
                        objc2::runtime::Bool::YES,
                        &mut n,
                    );
                    for d in (0..n as usize).map(|i| *list.add(i)) {
                        let Some(sel) = d.name else { continue };
                        let Some(m) = class.instance_method(sel) else {
                            continue;
                        };
                        let ours = CStr::from_ptr(ffi::method_getTypeEncoding(m)).to_string_lossy();
                        let theirs = CStr::from_ptr(d.types).to_string_lossy();
                        assert_eq!(strip(&ours), strip(&theirs), "-[{proto} {sel}]");
                        compared.set(compared.get() + 1);
                    }
                    if !list.is_null() {
                        ffi::free(list.cast());
                    }
                }
            }
        };
        check(FileSystem::class(), "FSUnaryFileSystemOperations");
        for p in [
            "FSVolumeOperations",
            "FSVolumeCommonOperations",
            "FSVolumePathConfOperations",
            "FSVolumeOpenCloseOperations",
            "FSVolumeReadWriteOperations",
            "FSVolumeXattrOperations",
        ] {
            check(Volume::class(), p);
        }
        assert!(
            compared.get() >= 30,
            "only {} methods compared",
            compared.get()
        );
    }
}
