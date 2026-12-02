/*
 * Copyright (c) 2026 Daphne Pfister
 * SPDX-License-Identifier: BSD-2-Clause
 * See LICENSE file for full license text
 */

//! The FSKit subset the module uses, declared by hand against the
//! macOS 27 SDK headers (docs/design/fskit.md "Bindings").
//!
//! Only what `filesystem.rs` and `volume.rs` call is here. Protocols
//! are declared empty: `define_class!` registers conformance from the
//! runtime protocol objects, and debug builds check every method we
//! implement against FSKit's own type encodings. Classes are resolved
//! at run time, so `build.rs` keeps FSKit linked.

#![allow(non_snake_case, non_upper_case_globals, clippy::missing_safety_doc)]

use std::ffi::{c_char, c_int, c_long, c_void};

use block2::DynBlock;
use objc2::encode::{Encode, Encoding, RefEncode};
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyObject, AnyProtocol, NSObject, NSObjectProtocol, ProtocolBuilder};
use objc2::{
    AnyThread, extern_class, extern_conformance, extern_methods, extern_protocol, msg_send, sel,
};
use objc2_foundation::{
    NSArray, NSData, NSDictionary, NSError, NSInteger, NSString, NSUInteger, NSURL, NSUUID,
};

macro_rules! ns_enum {
    ($(#[$m:meta])* $name:ident($repr:ty) { $($variant:ident = $value:expr),* $(,)? }) => {
        $(#[$m])*
        #[repr(transparent)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub struct $name(pub $repr);
        impl $name {
            $(pub const $variant: Self = Self($value);)*
        }
        unsafe impl Encode for $name {
            const ENCODING: Encoding = <$repr>::ENCODING;
        }
        unsafe impl RefEncode for $name {
            const ENCODING_REF: Encoding = Encoding::Pointer(&Self::ENCODING);
        }
    };
}

ns_enum!(
    /// `FSItemAttribute` (an `NS_OPTIONS` mask).
    FSItemAttribute(NSInteger) {
        Type = 1 << 0,
        Mode = 1 << 1,
        LinkCount = 1 << 2,
        UID = 1 << 3,
        GID = 1 << 4,
        Flags = 1 << 5,
        Size = 1 << 6,
        AllocSize = 1 << 7,
        FileID = 1 << 8,
        ParentID = 1 << 9,
        AccessTime = 1 << 10,
        ModifyTime = 1 << 11,
        ChangeTime = 1 << 12,
        BirthTime = 1 << 13,
    }
);

ns_enum!(FSItemType(NSInteger) {
    Unknown = 0,
    File = 1,
    Directory = 2,
    Symlink = 3,
    FIFO = 4,
    CharDevice = 5,
    BlockDevice = 6,
    Socket = 7,
});

ns_enum!(FSItemID(u64) {
    Invalid = 0,
    ParentOfRoot = 1,
    RootDirectory = 2,
});

ns_enum!(FSVolumeCaseFormat(NSInteger) { Sensitive = 0 });

ns_enum!(FSMatchResult(NSInteger) {
    NotRecognized = 0,
    Recognized = 1,
    UsableButLimited = 2,
    Usable = 3,
});

ns_enum!(FSDeactivateOptions(NSInteger) { Force = 1 });

ns_enum!(FSSyncFlags(NSInteger) {
    Wait = 1,
    NoWait = 2,
    DWait = 4,
});

ns_enum!(FSSetXattrPolicy(NSUInteger) {
    AlwaysSet = 0,
    MustCreate = 1,
    MustReplace = 2,
    Delete = 3,
});

ns_enum!(
    /// `FSVolumeOpenModes`: `FREAD`/`FWRITE`.
    FSVolumeOpenModes(NSUInteger) {
        Read = 1,
        Write = 2,
    }
);

pub type FSDirectoryCookie = u64;
pub type FSDirectoryVerifier = u64;

/// `struct timespec` with the encoding FSKit's properties use.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Timespec {
    pub tv_sec: c_long,
    pub tv_nsec: c_long,
}

unsafe impl Encode for Timespec {
    const ENCODING: Encoding = Encoding::Struct("timespec", &[c_long::ENCODING, c_long::ENCODING]);
}

unsafe impl RefEncode for Timespec {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Self::ENCODING);
}

#[link(name = "FSKit", kind = "framework")]
unsafe extern "C-unwind" {
    fn fs_errorForPOSIXError(code: c_int) -> *mut NSError;
}

/// An `NSPOSIXErrorDomain` error for a Darwin errno.
#[must_use]
pub fn posix_error(code: c_int) -> Retained<NSError> {
    // SAFETY: FSKit's function returns a non-null, autoreleased error.
    unsafe { Retained::retain_autoreleased(fs_errorForPOSIXError(code)) }
        .expect("fs_errorForPOSIXError returns non-null")
}

/// `posix_error` with a `NSLocalizedDescriptionKey` override, so
/// `mount(8)` prints why a load failed instead of bare strerror.
#[must_use]
pub fn posix_error_msg(code: c_int, msg: &str) -> Retained<NSError> {
    let key = NSString::from_str("NSLocalizedDescription");
    let value = NSString::from_str(msg);
    let user_info = NSDictionary::from_slices(&[&*key], &[&*value]);
    let domain = NSString::from_str("NSPOSIXErrorDomain");
    unsafe {
        let this = NSError::alloc();
        msg_send![this, initWithDomain:&*domain, code:code as NSInteger, userInfo:&*user_info]
    }
}

// --- Names, identifiers, resources ---------------------------------------

extern_class!(
    #[unsafe(super(NSObject))]
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct FSFileName;
);

extern_conformance!(
    unsafe impl NSObjectProtocol for FSFileName {}
);

impl FSFileName {
    extern_methods!(
        #[unsafe(method(data))]
        pub fn data(&self) -> Retained<NSData>;

        #[unsafe(method(nameWithBytes:length:))]
        pub unsafe fn nameWithBytes_length(
            bytes: *const c_char,
            length: NSUInteger,
        ) -> Retained<Self>;
    );

    /// A name holding exactly `bytes` (guest names needn't be UTF-8).
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Retained<Self> {
        // SAFETY: FSKit copies `length` bytes from a valid slice; a slice
        // pointer is non-null even when empty.
        unsafe { Self::nameWithBytes_length(bytes.as_ptr().cast(), bytes.len()) }
    }

    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        self.data().to_vec()
    }
}

extern_class!(
    #[unsafe(super(NSObject))]
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct FSEntityIdentifier;
);

extern_class!(
    #[unsafe(super(FSEntityIdentifier, NSObject))]
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct FSVolumeIdentifier;
);

impl FSVolumeIdentifier {
    extern_methods!(
        #[unsafe(method(initWithUUID:))]
        pub fn initWithUUID(this: Allocated<Self>, uuid: &NSUUID) -> Retained<Self>;
    );
}

extern_class!(
    #[unsafe(super(FSEntityIdentifier, NSObject))]
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct FSContainerIdentifier;
);

impl FSContainerIdentifier {
    extern_methods!(
        #[unsafe(method(initWithUUID:))]
        pub fn initWithUUID(this: Allocated<Self>, uuid: &NSUUID) -> Retained<Self>;
    );
}

extern_class!(
    #[unsafe(super(NSObject))]
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct FSContainerStatus;
);

impl FSContainerStatus {
    extern_methods!(
        #[unsafe(method(ready))]
        pub fn ready() -> Retained<Self>;
    );
}

extern_class!(
    #[unsafe(super(NSObject))]
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct FSResource;
);

extern_class!(
    #[unsafe(super(FSResource, NSObject))]
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct FSGenericURLResource;
);

impl FSGenericURLResource {
    extern_methods!(
        #[unsafe(method(url))]
        pub fn url(&self) -> Retained<NSURL>;
    );
}

extern_class!(
    #[unsafe(super(NSObject))]
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct FSTaskOptions;
);

impl FSTaskOptions {
    extern_methods!(
        #[unsafe(method(taskOptions))]
        pub fn taskOptions(&self) -> Retained<NSArray<NSString>>;
    );
}

extern_class!(
    #[unsafe(super(NSObject))]
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct FSProbeResult;
);

impl FSProbeResult {
    extern_methods!(
        #[unsafe(method(notRecognizedProbeResult))]
        pub fn notRecognizedProbeResult() -> Retained<Self>;

        #[unsafe(method(usableProbeResultWithName:containerID:))]
        pub fn usableProbeResultWithName_containerID(
            name: &NSString,
            container: &FSContainerIdentifier,
        ) -> Retained<Self>;
    );
}

// --- The file system and its volume --------------------------------------

extern_protocol!(
    pub unsafe trait FSFileSystemBase: NSObjectProtocol {}
);

extern_protocol!(
    pub unsafe trait FSUnaryFileSystemOperations: NSObjectProtocol {}
);

extern_class!(
    #[unsafe(super(NSObject))]
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct FSUnaryFileSystem;
);

extern_conformance!(
    unsafe impl NSObjectProtocol for FSUnaryFileSystem {}
);
extern_conformance!(
    unsafe impl FSFileSystemBase for FSUnaryFileSystem {}
);

impl FSUnaryFileSystem {
    extern_methods!(
        #[unsafe(method(setContainerStatus:))]
        pub fn setContainerStatus(&self, status: &FSContainerStatus);
    );
}

extern_class!(
    #[unsafe(super(NSObject))]
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct FSVolume;
);

extern_conformance!(
    unsafe impl NSObjectProtocol for FSVolume {}
);

impl FSVolume {
    extern_methods!(
        #[unsafe(method(initWithVolumeID:volumeName:))]
        pub fn initWithVolumeID_volumeName(
            this: Allocated<Self>,
            id: &FSVolumeIdentifier,
            name: &FSFileName,
        ) -> Retained<Self>;
    );
}

extern_protocol!(
    pub unsafe trait FSVolumePathConfOperations: NSObjectProtocol {}
);

extern_protocol!(
    pub unsafe trait FSVolumeCommonOperations {}
);

extern_protocol!(
    pub unsafe trait FSVolumeOperations:
        NSObjectProtocol + FSVolumeCommonOperations + FSVolumePathConfOperations
    {
    }
);

/// Register `FSVolumeOperations` if FSKit didn't. On macOS 27 it's the
/// deprecated predecessor of `FSVolumeHandler` and FSKit's own image no
/// longer carries it (*verified*: `objc_getProtocol` finds every other
/// protocol we adopt, not this one), so without this `define_class!`
/// would silently skip the conformance. The method list and encodings
/// are the SDK's (`protocol_copyMethodDescriptionList` on a binary that
/// references it). Call before the volume class is first used.
pub fn ensure_volume_operations() {
    if AnyProtocol::get(c"FSVolumeOperations").is_some() {
        return;
    }
    let Some(mut b) = ProtocolBuilder::new(c"FSVolumeOperations") else {
        return; // registered concurrently
    };
    for parent in [
        c"NSObject",
        c"FSVolumeCommonOperations",
        c"FSVolumePathConfOperations",
    ] {
        if let Some(p) = AnyProtocol::get(parent) {
            b.add_protocol(p);
        }
    }
    type O = *mut AnyObject;
    type B = &'static DynBlock<dyn Fn()>;
    b.add_method_description::<(O, B), ()>(sel!(activateWithOptions:replyHandler:), true);
    b.add_method_description::<(NSInteger, B), ()>(sel!(deactivateWithOptions:replyHandler:), true);
    b.add_method_description::<(O, O, B), ()>(
        sel!(lookupItemNamed:inDirectory:replyHandler:),
        true,
    );
    b.add_method_description::<(O, NSInteger, O, O, B), ()>(
        sel!(createItemNamed:type:inDirectory:attributes:replyHandler:),
        true,
    );
    b.add_method_description::<(O, O, O, O, B), ()>(
        sel!(createSymbolicLinkNamed:inDirectory:attributes:linkContents:replyHandler:),
        true,
    );
    b.add_method_description::<(O, O, O, B), ()>(
        sel!(createLinkToItem:named:inDirectory:replyHandler:),
        true,
    );
    b.add_method_description::<(O, O, O, O, O, O, B), ()>(
        sel!(renameItem:inDirectory:named:toNewName:inDirectory:overItem:replyHandler:),
        true,
    );
    b.add_method_description::<(O, O, O, B), ()>(
        sel!(removeItem:named:fromDirectory:replyHandler:),
        true,
    );
    b.add_method_description::<(O, O, B), ()>(sel!(getAttributes:ofItem:replyHandler:), true);
    b.add_method_description::<(O, O, B), ()>(sel!(setAttributes:onItem:replyHandler:), true);
    b.add_method_description::<(O, u64, u64, O, O, B), ()>(
        sel!(enumerateDirectory:startingAtCookie:verifier:providingAttributes:usingPacker:replyHandler:),
        true,
    );
    b.add_method_description::<(O, B), ()>(sel!(readSymbolicLink:replyHandler:), true);
    b.register();
}

extern_protocol!(
    pub unsafe trait FSVolumeOpenCloseOperations: NSObjectProtocol {}
);

extern_protocol!(
    pub unsafe trait FSVolumeReadWriteOperations: NSObjectProtocol {}
);

extern_protocol!(
    pub unsafe trait FSVolumeXattrOperations: NSObjectProtocol {}
);

extern_class!(
    #[unsafe(super(NSObject))]
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct FSVolumeSupportedCapabilities;
);

impl FSVolumeSupportedCapabilities {
    extern_methods!(
        #[unsafe(method(new))]
        pub fn new() -> Retained<Self>;
        #[unsafe(method(setSupportsSymbolicLinks:))]
        pub fn setSupportsSymbolicLinks(&self, v: bool);
        #[unsafe(method(setSupportsHardLinks:))]
        pub fn setSupportsHardLinks(&self, v: bool);
        #[unsafe(method(setSupportsSparseFiles:))]
        pub fn setSupportsSparseFiles(&self, v: bool);
        #[unsafe(method(setSupports2TBFiles:))]
        pub fn setSupports2TBFiles(&self, v: bool);
        #[unsafe(method(setSupports64BitObjectIDs:))]
        pub fn setSupports64BitObjectIDs(&self, v: bool);
        #[unsafe(method(setSupportsHiddenFiles:))]
        pub fn setSupportsHiddenFiles(&self, v: bool);
        #[unsafe(method(setDoesNotSupportImmutableFiles:))]
        pub fn setDoesNotSupportImmutableFiles(&self, v: bool);
        #[unsafe(method(setCaseFormat:))]
        pub fn setCaseFormat(&self, v: FSVolumeCaseFormat);
    );
}

extern_class!(
    #[unsafe(super(NSObject))]
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct FSStatFSResult;
);

impl FSStatFSResult {
    extern_methods!(
        #[unsafe(method(initWithFileSystemTypeName:))]
        pub fn initWithFileSystemTypeName(this: Allocated<Self>, name: &NSString)
        -> Retained<Self>;
        #[unsafe(method(setBlockSize:))]
        pub fn setBlockSize(&self, v: NSInteger);
        #[unsafe(method(setIoSize:))]
        pub fn setIoSize(&self, v: NSInteger);
        #[unsafe(method(setTotalBlocks:))]
        pub fn setTotalBlocks(&self, v: u64);
        #[unsafe(method(setAvailableBlocks:))]
        pub fn setAvailableBlocks(&self, v: u64);
        #[unsafe(method(setFreeBlocks:))]
        pub fn setFreeBlocks(&self, v: u64);
        #[unsafe(method(setUsedBlocks:))]
        pub fn setUsedBlocks(&self, v: u64);
        #[unsafe(method(setTotalBytes:))]
        pub fn setTotalBytes(&self, v: u64);
        #[unsafe(method(setAvailableBytes:))]
        pub fn setAvailableBytes(&self, v: u64);
        #[unsafe(method(setFreeBytes:))]
        pub fn setFreeBytes(&self, v: u64);
        #[unsafe(method(setUsedBytes:))]
        pub fn setUsedBytes(&self, v: u64);
        #[unsafe(method(setTotalFiles:))]
        pub fn setTotalFiles(&self, v: u64);
        #[unsafe(method(setFreeFiles:))]
        pub fn setFreeFiles(&self, v: u64);
    );
}

// --- Items -----------------------------------------------------------------

extern_class!(
    #[unsafe(super(NSObject))]
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct FSItem;
);

extern_conformance!(
    unsafe impl NSObjectProtocol for FSItem {}
);

extern_class!(
    #[unsafe(super(NSObject))]
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct FSItemAttributes;
);

impl FSItemAttributes {
    extern_methods!(
        #[unsafe(method(new))]
        pub fn new() -> Retained<Self>;
        #[unsafe(method(isValid:))]
        pub fn isValid(&self, a: FSItemAttribute) -> bool;
        #[unsafe(method(uid))]
        pub fn uid(&self) -> u32;
        #[unsafe(method(setUid:))]
        pub fn setUid(&self, v: u32);
        #[unsafe(method(gid))]
        pub fn gid(&self) -> u32;
        #[unsafe(method(setGid:))]
        pub fn setGid(&self, v: u32);
        #[unsafe(method(mode))]
        pub fn mode(&self) -> u32;
        #[unsafe(method(setMode:))]
        pub fn setMode(&self, v: u32);
        #[unsafe(method(setType:))]
        pub fn setType(&self, v: FSItemType);
        #[unsafe(method(setLinkCount:))]
        pub fn setLinkCount(&self, v: u32);
        #[unsafe(method(setFlags:))]
        pub fn setFlags(&self, v: u32);
        #[unsafe(method(size))]
        pub fn size(&self) -> u64;
        #[unsafe(method(setSize:))]
        pub fn setSize(&self, v: u64);
        #[unsafe(method(setAllocSize:))]
        pub fn setAllocSize(&self, v: u64);
        #[unsafe(method(setFileID:))]
        pub fn setFileID(&self, v: FSItemID);
        #[unsafe(method(setParentID:))]
        pub fn setParentID(&self, v: FSItemID);
        #[unsafe(method(accessTime))]
        pub fn accessTime(&self) -> Timespec;
        #[unsafe(method(setAccessTime:))]
        pub fn setAccessTime(&self, v: Timespec);
        #[unsafe(method(modifyTime))]
        pub fn modifyTime(&self) -> Timespec;
        #[unsafe(method(setModifyTime:))]
        pub fn setModifyTime(&self, v: Timespec);
        #[unsafe(method(setChangeTime:))]
        pub fn setChangeTime(&self, v: Timespec);
        #[unsafe(method(setBirthTime:))]
        pub fn setBirthTime(&self, v: Timespec);
    );
}

extern_class!(
    #[unsafe(super(FSItemAttributes, NSObject))]
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct FSItemSetAttributesRequest;
);

impl FSItemSetAttributesRequest {
    extern_methods!(
        #[unsafe(method(consumedAttributes))]
        pub fn consumedAttributes(&self) -> FSItemAttribute;
        #[unsafe(method(setConsumedAttributes:))]
        pub fn setConsumedAttributes(&self, v: FSItemAttribute);
    );
}

extern_class!(
    #[unsafe(super(NSObject))]
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct FSItemGetAttributesRequest;
);

impl FSItemGetAttributesRequest {
    extern_methods!(
        #[unsafe(method(wantedAttributes))]
        pub fn wantedAttributes(&self) -> FSItemAttribute;
    );
}

extern_class!(
    #[unsafe(super(NSObject))]
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct FSDirectoryEntryPacker;
);

impl FSDirectoryEntryPacker {
    extern_methods!(
        /// `false` when the buffer is full: stop, the next call resumes at
        /// this entry's cookie.
        #[unsafe(method(packEntryWithName:itemType:itemID:nextCookie:attributes:))]
        pub fn packEntry(
            &self,
            name: &FSFileName,
            kind: FSItemType,
            id: FSItemID,
            next: FSDirectoryCookie,
            attributes: Option<&FSItemAttributes>,
        ) -> bool;
    );
}

extern_class!(
    #[unsafe(super(NSObject))]
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct FSMutableFileDataBuffer;
);

impl FSMutableFileDataBuffer {
    extern_methods!(
        #[unsafe(method(length))]
        pub fn length(&self) -> NSUInteger;
        #[unsafe(method(mutableBytes))]
        pub fn mutableBytes(&self) -> *mut c_void;
    );
}
