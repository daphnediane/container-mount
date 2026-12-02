/*
 * Copyright (c) 2026 Daphne Pfister
 * SPDX-License-Identifier: BSD-2-Clause
 * See LICENSE file for full license text
 */

//! The mounted volume: an `FSVolume` subclass over one authenticated
//! [`Client`] session (docs/design/fskit.md "Item model").
//!
//! Everything the host kernel learns about the guest passes through
//! here, after the client's validation: names, attributes (with
//! setuid/setgid dropped unless the mount says `suid`, and devices
//! shown as plain files, since FSKit has no `rdev`), and link targets
//! presented under the mount's [`symlink::Mode`].
//!
//! Calls are answered synchronously on FSKit's queue; the client
//! pipelines requests from concurrent callers over its one connection.

use std::os::unix::net::UnixStream;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use block2::DynBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, NSObjectProtocol};
use objc2::{AnyThread, ClassType, DefinedClass, Message, define_class, ffi, msg_send};
use objc2_foundation::{NSArray, NSData, NSError, NSInteger, NSObject, NSString, NSUUID};

use super::agent;
use super::filesystem::log;
use super::options::{Options, Owners, Xattrs};
use super::present::{FileIds, OwnerMap, ROOT_FILE_ID, xattr_to_guest, xattr_to_host};
use super::sys::*;
use super::tree::{Entry, Tree};
use crate::client::{Client, Error as ClientError};
use crate::connect::Stream;
use crate::mode;
use crate::proto::{
    Attr, CAP_DIR_SYNC, CAP_EVENTS, CAP_XATTR, Event, FileHandle, FileKind, Invalidate, MAX_IO,
    OpenFlags, SetAttr, Time, TimeSet,
};
use crate::symlink::{self, Share};

/// Server entries asked for per `ReadDir` while packing.
const PAGE: u32 = 256;

/// Directory-enumeration cookies: 0 and 1 are `.` and `..` (packed only
/// when FSKit wants no attributes); a server cookie `c` is `c + 2`.
const COOKIE_BASE: u64 = 2;

/// The `f_fstypename` (`FSShortName`).
pub const TYPE_NAME: &str = "containermount";

type Reply0 = DynBlock<dyn Fn(*mut NSError)>;

fn err_ptr(e: &Retained<NSError>) -> *mut NSError {
    Retained::as_ptr(e).cast_mut()
}

fn errno(e: &ClientError) -> Retained<NSError> {
    posix_error(e.darwin_errno())
}

// --- Items -----------------------------------------------------------------

/// An open server handle and whether it allows writes.
#[derive(Debug, Default)]
struct Open {
    fh: Option<FileHandle>,
    write: bool,
    /// The server placed an inotify watch on this open — events can
    /// invalidate what the kernel caches (`Reply::Opened.watched`).
    watched: bool,
}

pub struct ItemState {
    entry: Arc<Entry>,
    open: Mutex<Open>,
    /// The coherency type the kernel was last granted (`FSVolumeDataCacheHandler`).
    coherency: AtomicIsize,
}

define_class!(
    #[unsafe(super(FSItem, NSObject))]
    #[name = "ContainerMountItem"]
    #[ivars = ItemState]
    pub struct Item;

    unsafe impl NSObjectProtocol for Item {}
);

impl Item {
    fn new(entry: &Arc<Entry>) -> Retained<Item> {
        let this = Item::alloc().set_ivars(ItemState {
            entry: Arc::clone(entry),
            open: Mutex::new(Open::default()),
            coherency: AtomicIsize::new(FSKernelCacheCoherencyType::NoCache.0),
        });
        unsafe { msg_send![super(this), init] }
    }

    fn entry(&self) -> &Arc<Entry> {
        &self.ivars().entry
    }
}

fn item(obj: &FSItem) -> Option<&Item> {
    let any: *const AnyObject = obj as *const FSItem as _;
    // FSKit sometimes passes items it synthesized itself rather than our
    // `Item` subclass (seen live during a rename: `getAttributes` arrived
    // for an object whose class does not implement `isKindOfClass:`, so
    // `AnyObject::downcast_ref` panics in `panic_verify`). Walk the isa
    // chain directly — no message send, no panic path.
    let want = Item::class() as *const AnyClass;
    let mut cls = unsafe { ffi::object_getClass(any) };
    while !cls.is_null() {
        if cls == want {
            // SAFETY: the isa chain includes `Item`, so `obj` is one.
            return Some(unsafe { &*any.cast::<Item>() });
        }
        cls = unsafe { ffi::class_getSuperclass(cls) };
    }
    None
}

// --- The volume -------------------------------------------------------------

/// A volume is born *pending*: macOS 27 delivers the mount's task
/// options at `activate`, not `loadResource`, so the parse, the agent
/// connection, and everything derived from it land in `activate`
/// ([`Volume::activate`]). `pending` holds what `loadResource` knew —
/// its own (empty on 27) options, honored if `activate` gets none —
/// and `live` is `None` until activation succeeds.
pub struct State {
    pending: Mutex<Pending>,
    live: OnceLock<Live>,
    eject: Arc<AtomicBool>,
}

pub struct Pending {
    target: String,
    options: Options,
}

pub struct Live {
    client: Client,
    tree: Tree<Retained<Item>>,
    options: Options,
    shares: Vec<Share>,
    ids: FileIds,
    owners: OwnerMap,
}

impl Live {
    fn read_only(&self) -> Result<(), Retained<NSError>> {
        if self.options.read_only {
            Err(posix_error(libc::EROFS))
        } else {
            Ok(())
        }
    }

    fn xattrs(&self) -> bool {
        self.options.xattrs != Xattrs::Off && self.client.caps() & CAP_XATTR != 0
    }

    /// The entry's file id, remembered for its children's `parentID`.
    fn file_id(&self, entry: &Entry, a: &Attr) -> u64 {
        let id = if entry.parent().is_none() {
            ROOT_FILE_ID
        } else {
            self.ids.id(a.dev, a.ino)
        };
        entry.set_file_id(id);
        id
    }

    fn parent_id(&self, entry: &Entry) -> u64 {
        match entry.parent() {
            None => FSItemID::ParentOfRoot.0,
            Some(p) if p.parent().is_none() => ROOT_FILE_ID,
            Some(p) => match p.file_id() {
                0 => self
                    .client
                    .getattr(p.node)
                    .map_or(0, |a| self.file_id(&p, &a)),
                id => id,
            },
        }
    }

    fn attributes(&self, entry: &Entry, a: &Attr) -> Retained<FSItemAttributes> {
        let out = self.entry_attributes(a);
        out.setFileID(FSItemID(self.file_id(entry, a)));
        out.setParentID(FSItemID(self.parent_id(entry)));
        out
    }

    /// Everything but the ids, which depend on the item's place.
    fn entry_attributes(&self, a: &Attr) -> Retained<FSItemAttributes> {
        let out = FSItemAttributes::new();
        let (kind, ftype) = kind(a.kind);
        let (uid, gid) = self.owners.to_host(a.uid, a.gid);
        // No setuid/setgid unless the mount opted in (`-o suid`): a
        // guest-root setuid binary must not run as host root just because
        // a mount path lost the kernel's `nosuid` default.
        let perm = if self.options.suid {
            mode::ALLPERMS
        } else {
            mode::ALLPERMS & !(mode::S_ISUID | mode::S_ISGID)
        };
        out.setMode(ftype | (a.perm & perm));
        out.setType(kind);
        out.setLinkCount(a.nlink.min(u64::from(u32::MAX)) as u32);
        out.setUid(uid);
        out.setGid(gid);
        out.setFlags(0);
        out.setSize(if kind == FSItemType::File && a.kind != FileKind::File {
            0
        } else {
            a.size
        });
        out.setAllocSize(a.blocks.saturating_mul(512));
        out.setAccessTime(ts(a.atime));
        out.setModifyTime(ts(a.mtime));
        out.setChangeTime(ts(a.ctime));
        out.setBirthTime(ts(a.ctime));
        out
    }

    /// Fresh attributes for `entry` — a getattr round trip, for the
    /// result objects macOS 27 wants post-op attributes in.
    fn attrs_of(&self, entry: &Arc<Entry>) -> Result<Retained<FSItemAttributes>, ClientError> {
        self.client
            .getattr(entry.node)
            .map(|a| self.attributes(entry, &a))
    }

    /// Record a server answer in the tree and return its item.
    fn found(
        &self,
        parent: &Arc<Entry>,
        name: &[u8],
        node: u64,
        kind: FileKind,
    ) -> Result<Retained<Item>, Retained<NSError>> {
        self.tree
            .found(parent, name, node, kind, Item::new)
            .map_err(|_| posix_error(libc::EIO))
    }

    /// The item's server handle, opened (or reopened) for `write`.
    fn handle(&self, it: &Item, write: bool) -> Result<FileHandle, ClientError> {
        let mut open = it.ivars().open.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(fh) = open.fh
            && (open.write || !write)
        {
            return Ok(fh);
        }
        let (fh, watched) = self.client.open(
            it.entry().node,
            OpenFlags {
                read: true,
                write,
                ..OpenFlags::default()
            },
        )?;
        open.watched = watched;
        if let Some(old) = open.fh.replace(fh) {
            let _ = self.client.release(old);
        }
        open.write = write;
        Ok(fh)
    }

    fn statistics(&self) -> Retained<FSStatFSResult> {
        let out = FSStatFSResult::initWithFileSystemTypeName(
            FSStatFSResult::alloc(),
            &NSString::from_str(TYPE_NAME),
        );
        if let Ok(s) = self.client.statfs(crate::proto::ROOT) {
            let bs = u64::from(s.bsize.max(512));
            out.setBlockSize(bs as NSInteger);
            out.setIoSize(MAX_IO as NSInteger);
            out.setTotalBlocks(s.blocks);
            out.setFreeBlocks(s.bfree);
            out.setAvailableBlocks(s.bavail);
            out.setUsedBlocks(s.blocks.saturating_sub(s.bfree));
            out.setTotalBytes(s.blocks.saturating_mul(bs));
            out.setFreeBytes(s.bfree.saturating_mul(bs));
            out.setAvailableBytes(s.bavail.saturating_mul(bs));
            out.setUsedBytes(s.blocks.saturating_sub(s.bfree).saturating_mul(bs));
            out.setTotalFiles(s.files);
            out.setFreeFiles(s.ffree);
        }
        out
    }
}

impl State {
    /// The connected state; `EIO` until `activate` completes.
    fn live(&self) -> Result<&Live, Retained<NSError>> {
        self.live.get().ok_or_else(|| posix_error(libc::EIO))
    }

    /// The coherency type an `open`/`upgrade` should grant: nothing
    /// without `CAP_EVENTS` and a placed watch (`watched` — the only
    /// nodes events can invalidate), write-through on writable opens,
    /// read-caching otherwise. Never write-back — a guest-side change
    /// mustn't strand dirty host pages.
    fn grant(&self, write: bool, watched: bool) -> FSKernelCacheCoherencyType {
        match self.live.get() {
            Some(s) if watched && !s.client.is_closed() && s.client.caps() & CAP_EVENTS != 0 => {
                if write {
                    FSKernelCacheCoherencyType::WriteThrough
                } else {
                    FSKernelCacheCoherencyType::ReadCache
                }
            }
            _ => FSKernelCacheCoherencyType::NoCache,
        }
    }

    /// `activate`: parse the task options (which macOS 27 delivers
    /// here, not at `loadResource`), connect the session through the
    /// agent, and answer with the root item.
    fn activate(&self, options: &FSTaskOptions) -> Result<Retained<Item>, Retained<NSError>> {
        let args: Vec<String> = options
            .taskOptions()
            .iter()
            .map(|s| s.to_string())
            .collect();
        let pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let parsed = if args.is_empty() {
            pending.options.clone()
        } else {
            Options::parse(&args).map_err(|e| posix_error_msg(libc::EINVAL, &e.to_string()))?
        };
        if self.live.get().is_none() {
            let granted = agent::request(&agent::Request {
                target: pending.target.clone(),
                user: parsed.user.clone(),
                read_only: parsed.read_only,
            })
            .map_err(|e| posix_error_msg(libc::EIO, &format!("{}: {e}", pending.target)))?;
            let client =
                Client::handshake(Stream::Unix(UnixStream::from(granted.fd)), &granted.token)
                    .map_err(|e| posix_error_msg(libc::EIO, &format!("{}: {e}", pending.target)))?;
            let shares = granted
                .shares
                .iter()
                .filter_map(|(guest, host)| Share::new(guest.as_bytes(), host.as_bytes()))
                .collect();
            let owners = match parsed.owners {
                Owners::Guest => OwnerMap::new(Owners::Guest, (0, 0), (0, 0)),
                Owners::Mapped => {
                    let u = client.lookup_user(granted.user.as_bytes()).map_err(|e| {
                        posix_error_msg(libc::EIO, &format!("{}: {e}", pending.target))
                    })?;
                    // SAFETY: getuid/getgid can't fail.
                    let host = unsafe { (libc::getuid(), libc::getgid()) };
                    OwnerMap::new(Owners::Mapped, (u.uid, u.gid), host)
                }
            };
            let root = client.root_attr().clone();
            let _ = self.live.set(Live {
                ids: FileIds::new(root.dev, root.ino),
                tree: Tree::new(FileKind::Dir, Item::new),
                client,
                options: parsed,
                shares,
                owners,
            });
        }
        let l = self.live.get().ok_or_else(|| posix_error(libc::EIO))?;
        l.tree
            .handle(l.tree.root())
            .ok_or_else(|| posix_error(libc::EIO))
    }
}

/// FSKit type and `S_IFMT` bits. Devices become plain files: FSKit
/// carries no `rdev`, and a device node the host kernel opened itself
/// would bypass the server.
fn kind(k: FileKind) -> (FSItemType, u32) {
    match k {
        FileKind::Dir => (FSItemType::Directory, mode::S_IFDIR),
        FileKind::Symlink => (FSItemType::Symlink, mode::S_IFLNK),
        FileKind::Fifo => (FSItemType::FIFO, mode::S_IFIFO),
        FileKind::Socket => (FSItemType::Socket, mode::S_IFSOCK),
        FileKind::File | FileKind::Char | FileKind::Block => (FSItemType::File, mode::S_IFREG),
    }
}

fn ts(t: Time) -> Timespec {
    Timespec {
        tv_sec: t.sec as _,
        tv_nsec: t.nsec as _,
    }
}

fn time(t: Timespec) -> Time {
    Time {
        sec: t.tv_sec,
        nsec: t.tv_nsec.clamp(0, 999_999_999) as u32,
    }
}

define_class!(
    #[unsafe(super(FSVolume, NSObject))]
    #[name = "ContainerMountVolume"]
    #[ivars = State]
    pub struct Volume;

    unsafe impl NSObjectProtocol for Volume {}

    unsafe impl FSVolumePathConfOperations for Volume {
        #[unsafe(method(maximumLinkCount))]
        fn maximum_link_count(&self) -> NSInteger {
            65000
        }

        #[unsafe(method(maximumNameLength))]
        fn maximum_name_length(&self) -> NSInteger {
            crate::proto::NAME_MAX as NSInteger
        }

        #[unsafe(method(restrictsOwnershipChanges))]
        fn restricts_ownership_changes(&self) -> bool {
            true
        }

        #[unsafe(method(truncatesLongNames))]
        fn truncates_long_names(&self) -> bool {
            false
        }

        #[unsafe(method(maximumFileSizeInBits))]
        fn maximum_file_size_in_bits(&self) -> NSInteger {
            64
        }
    }

    unsafe impl FSVolumeHandler for Volume {
        #[unsafe(method_id(supportedVolumeCapabilities))]
        fn supported_volume_capabilities(&self) -> Retained<FSVolumeSupportedCapabilities> {
            let c = FSVolumeSupportedCapabilities::new();
            c.setSupportsSymbolicLinks(true);
            c.setSupportsHardLinks(true);
            c.setSupportsSparseFiles(true);
            c.setSupports2TBFiles(true);
            c.setSupports64BitObjectIDs(true);
            c.setSupportsHiddenFiles(false);
            c.setDoesNotSupportImmutableFiles(true);
            c.setCaseFormat(FSVolumeCaseFormat::Sensitive);
            c
        }

        #[unsafe(method_id(volumeStatistics))]
        fn volume_statistics(&self) -> Retained<FSStatFSResult> {
            self.ivars()
                .live()
                .map(|l| l.statistics())
                .unwrap_or_else(|_| {
                    FSStatFSResult::initWithFileSystemTypeName(
                        FSStatFSResult::alloc(),
                        &NSString::from_str(TYPE_NAME),
                    )
                })
        }

        #[unsafe(method(mountWithOptions:replyHandler:))]
        fn mount(&self, _options: &FSTaskOptions, reply: &Reply0) {
            reply.call((null_mut(),));
        }

        #[unsafe(method(unmountWithReplyHandler:))]
        fn unmount(&self, reply: &DynBlock<dyn Fn()>) {
            self.ivars().eject.store(false, Ordering::SeqCst);
            if let Ok(s) = self.ivars().live() {
                s.client.suppress_disconnect();
            }
            reply.call(());
        }

        #[unsafe(method(synchronizeWithFlags:replyHandler:))]
        fn synchronize(&self, _flags: FSSyncFlags, reply: &Reply0) {
            let Ok(s) = self.ivars().live() else {
                return reply.call((err_ptr(&posix_error(libc::EIO)),));
            };
            match s.client.caps() & CAP_DIR_SYNC != 0 && !s.options.read_only {
                true => match s.client.syncfs(crate::proto::ROOT) {
                    Ok(()) => reply.call((null_mut(),)),
                    Err(e) => reply.call((err_ptr(&errno(&e)),)),
                },
                false => reply.call((null_mut(),)),
            }
        }

        #[unsafe(method(reclaimItem:replyHandler:))]
        fn reclaim(&self, it: &FSItem, reply: &Reply0) {
            if let Some(it) = item(it)
                && let Ok(s) = self.ivars().live()
            {
                let open =
                    std::mem::take(&mut *it.ivars().open.lock().unwrap_or_else(|e| e.into_inner()));
                if let Some(fh) = open.fh {
                    let _ = s.client.release(fh);
                }
                let n = s.tree.reclaim(it.entry());
                if n > 0 {
                    let _ = s.client.forget(it.entry().node, n);
                }
            }
            reply.call((null_mut(),));
        }

        #[unsafe(method(activateVolumeWithOptions:replyHandler:))]
        fn activate(
            &self,
            options: &FSTaskOptions,
            reply: &DynBlock<dyn Fn(*mut FSActivateResult, *mut NSError)>,
        ) {
            match self.ivars().activate(options) {
                Ok(it) => {
                    if let Ok(s) = self.ivars().live()
                        && s.client.caps() & CAP_EVENTS != 0
                    {
                        // SAFETY: a volume lives for the mount's
                        // lifetime, which outlives the client it owns.
                        let this = unsafe { Retained::retain(self as *const _ as *mut Volume) };
                        if let Some(this) = this {
                            s.client.set_event_handler(move |ev| this.on_event(ev));
                        }
                    }
                    reply.call((
                        Retained::as_ptr(&FSActivateResult::initWithRootItem(
                            FSActivateResult::alloc(),
                            &it,
                        ))
                        .cast_mut(),
                        null_mut(),
                    ));
                    if let Ok(s) = self.ivars().live() {
                        let eject = Arc::clone(&self.ivars().eject);
                        s.client.set_disconnect_handler(move || {
                            if eject.swap(false, Ordering::SeqCst) {
                                log("guest session lost; ejecting volume");
                                std::process::exit(0);
                            }
                        });
                    }
                }
                Err(e) => {
                    reply.call((null_mut(), err_ptr(&e)));
                    // A failed activate leaves the resource "busy" in
                    // fskitd until this process dies; exit so a retry
                    // can mount. Each volume has its own process, so
                    // only this mount is lost — the reply is on the
                    // wire, but give it a beat to flush.
                    std::thread::spawn(|| {
                        std::thread::sleep(std::time::Duration::from_millis(200));
                        std::process::exit(0);
                    });
                }
            }
        }

        #[unsafe(method(deactivateVolumeWithOptions:replyHandler:))]
        fn deactivate(&self, _options: FSDeactivateOptions, reply: &Reply0) {
            self.close();
            reply.call((null_mut(),));
        }

        #[unsafe(method(lookupItemNamed:inDirectory:context:replyHandler:))]
        fn lookup(
            &self,
            name: &FSFileName,
            dir: &FSItem,
            _context: &FSContext,
            reply: &DynBlock<dyn Fn(*mut FSLookupItemResult, *mut NSError)>,
        ) {
            let fail = |e: Retained<NSError>| reply.call((null_mut(), err_ptr(&e)));
            let Ok(s) = self.ivars().live() else {
                return fail(posix_error(libc::EIO));
            };
            let Some(dir) = item(dir) else {
                return fail(posix_error(libc::EINVAL));
            };
            let bytes = name.to_bytes();
            let found = match bytes.as_slice() {
                b"." => s
                    .attrs_of(dir.entry())
                    .map_err(|e| errno(&e))
                    .map(|a| (dir.retain(), a)),
                // From the tree, never the server: `..` is where the kernel
                // walked from, which is what symlink depth is counted against.
                b".." => {
                    let up = dir
                        .entry()
                        .parent()
                        .unwrap_or_else(|| Arc::clone(s.tree.root()));
                    match s.tree.handle(&up).ok_or_else(|| posix_error(libc::ENOENT)) {
                        Ok(h) => s.attrs_of(&up).map_err(|e| errno(&e)).map(|a| (h, a)),
                        Err(e) => Err(e),
                    }
                }
                _ => match s.client.lookup(dir.entry().node, &bytes) {
                    Ok((node, attr)) => s.found(dir.entry(), &bytes, node, attr.kind).map(|it| {
                        let a = s.attributes(it.entry(), &attr);
                        (it, a)
                    }),
                    Err(e) => Err(errno(&e)),
                },
            };
            match found {
                Ok((it, attrs)) => reply.call((
                    Retained::as_ptr(
                        &FSLookupItemResult::initWithFoundItem_itemName_itemAttributes(
                            FSLookupItemResult::alloc(),
                            &it,
                            &FSFileName::from_bytes(&bytes),
                            &attrs,
                        ),
                    )
                    .cast_mut(),
                    null_mut(),
                )),
                Err(e) => fail(e),
            }
        }

        #[unsafe(method(getAttributes:ofItem:context:replyHandler:))]
        fn get_attributes(
            &self,
            _wanted: &FSItemGetAttributesRequest,
            it: &FSItem,
            _context: &FSContext,
            reply: &DynBlock<dyn Fn(*mut FSGetAttributesResult, *mut NSError)>,
        ) {
            let Ok(s) = self.ivars().live() else {
                return reply.call((null_mut(), err_ptr(&posix_error(libc::EIO))));
            };
            let Some(it) = item(it) else {
                return reply.call((null_mut(), err_ptr(&posix_error(libc::EINVAL))));
            };
            match s.client.getattr(it.entry().node) {
                Ok(a) => {
                    let attrs = s.attributes(it.entry(), &a);
                    reply.call((
                        Retained::as_ptr(&FSGetAttributesResult::initWithAttributes(
                            FSGetAttributesResult::alloc(),
                            &attrs,
                        ))
                        .cast_mut(),
                        null_mut(),
                    ));
                }
                Err(e) => reply.call((null_mut(), err_ptr(&errno(&e)))),
            }
        }

        #[unsafe(method(setAttributes:onItem:context:replyHandler:))]
        fn set_attributes(
            &self,
            req: &FSItemSetAttributesRequest,
            it: &FSItem,
            _context: &FSContext,
            reply: &DynBlock<dyn Fn(*mut FSSetAttributesResult, *mut NSError)>,
        ) {
            let fail = |e: Retained<NSError>| reply.call((null_mut(), err_ptr(&e)));
            let Ok(s) = self.ivars().live() else {
                return fail(posix_error(libc::EIO));
            };
            let Some(it) = item(it) else {
                return fail(posix_error(libc::EINVAL));
            };
            if let Err(e) = s.read_only() {
                return fail(e);
            }
            let mut set = SetAttr::default();
            let mut used = 0;
            let mut take = |a: FSItemAttribute| {
                let valid = req.isValid(a);
                if valid {
                    used |= a.0;
                }
                valid
            };
            if take(FSItemAttribute::Mode) {
                set.perm = Some(req.mode() & mode::ALLPERMS);
            }
            let (uid, gid) = (take(FSItemAttribute::UID), take(FSItemAttribute::GID));
            if uid || gid {
                let (u, g) = s.owners.to_guest(req.uid(), req.gid());
                set.uid = uid.then_some(u);
                set.gid = gid.then_some(g);
            }
            if take(FSItemAttribute::Size) {
                set.size = Some(req.size());
            }
            if take(FSItemAttribute::AccessTime) {
                set.atime = Some(TimeSet::At(time(req.accessTime())));
            }
            if take(FSItemAttribute::ModifyTime) {
                set.mtime = Some(TimeSet::At(time(req.modifyTime())));
            }
            // Flags and the other times have no Linux counterpart; leaving
            // them unconsumed tells FSKit so.
            req.setConsumedAttributes(FSItemAttribute(used));
            match s.client.setattr(it.entry().node, set) {
                Ok(a) => {
                    let attrs = s.attributes(it.entry(), &a);
                    reply.call((
                        Retained::as_ptr(&FSSetAttributesResult::initWithAttributes_freeSpace(
                            FSSetAttributesResult::alloc(),
                            &attrs,
                            None,
                        ))
                        .cast_mut(),
                        null_mut(),
                    ));
                }
                Err(e) => fail(errno(&e)),
            }
        }

        #[unsafe(method(enumerateDirectory:startingAtCookie:verifier:providingAttributes:usingPacker:context:replyHandler:))]
        fn enumerate(
            &self,
            dir: &FSItem,
            cookie: FSDirectoryCookie,
            _verifier: FSDirectoryVerifier,
            wanted: Option<&FSItemGetAttributesRequest>,
            packer: &FSDirectoryEntryPacker,
            _context: &FSContext,
            reply: &DynBlock<dyn Fn(*mut FSEnumerateDirectoryResult, *mut NSError)>,
        ) {
            // Server cookies stay valid across changes (the server
            // seekdirs statelessly), so one verifier serves forever.
            const VERIFIER: FSDirectoryVerifier = 1;
            let done = |e: Option<Retained<NSError>>| {
                reply.call((
                    Retained::as_ptr(&FSEnumerateDirectoryResult::initWithVerifier(
                        FSEnumerateDirectoryResult::alloc(),
                        VERIFIER,
                    ))
                    .cast_mut(),
                    e.map_or(null_mut(), |e| err_ptr(&e)),
                ));
            };
            let fail = |e: Retained<NSError>| reply.call((null_mut(), err_ptr(&e)));
            let Ok(s) = self.ivars().live() else {
                return fail(posix_error(libc::EIO));
            };
            let Some(dir) = item(dir) else {
                return fail(posix_error(libc::EINVAL));
            };
            let with_attrs = wanted.is_some();
            let dir_id = s
                .client
                .getattr(dir.entry().node)
                .map_or(ROOT_FILE_ID, |a| s.file_id(dir.entry(), &a));
            if !with_attrs {
                for (c, name) in [(0u64, &b"."[..]), (1, &b".."[..])] {
                    if cookie <= c {
                        let id = if c == 0 {
                            dir_id
                        } else {
                            s.parent_id(dir.entry())
                        };
                        if !packer.packEntry(
                            &FSFileName::from_bytes(name),
                            FSItemType::Directory,
                            FSItemID(id),
                            c + 1,
                            None,
                        ) {
                            return done(None);
                        }
                    }
                }
            }
            let mut server = cookie.saturating_sub(COOKIE_BASE);
            loop {
                let (page, eof) = match s.client.readdir(dir.entry().node, server, PAGE) {
                    Ok(p) => p,
                    Err(e) => return fail(errno(&e)),
                };
                for e in &page {
                    let Some(next) = e.cookie.checked_add(COOKIE_BASE) else {
                        return fail(posix_error(libc::EOVERFLOW));
                    };
                    let (kind, _) = kind(e.attr.kind);
                    let id = s.ids.id(e.attr.dev, e.attr.ino);
                    let attrs = with_attrs.then(|| {
                        let a = s.entry_attributes(&e.attr);
                        a.setFileID(FSItemID(id));
                        a.setParentID(FSItemID(dir_id));
                        a
                    });
                    if !packer.packEntry(
                        &FSFileName::from_bytes(&e.name),
                        kind,
                        FSItemID(id),
                        next,
                        attrs.as_deref(),
                    ) {
                        return done(None);
                    }
                    server = e.cookie;
                }
                if eof || page.is_empty() {
                    return done(None);
                }
            }
        }

        #[unsafe(method(readSymbolicLink:context:replyHandler:))]
        fn read_symbolic_link(
            &self,
            it: &FSItem,
            _context: &FSContext,
            reply: &DynBlock<dyn Fn(*mut FSReadSymlinkResult, *mut NSError)>,
        ) {
            let fail = |e: Retained<NSError>| reply.call((null_mut(), err_ptr(&e)));
            let Ok(s) = self.ivars().live() else {
                return fail(posix_error(libc::EIO));
            };
            let Some(it) = item(it) else {
                return fail(posix_error(libc::EINVAL));
            };
            match s.client.readlink_raw(it.entry().node) {
                Ok(raw) => {
                    let dir = it.entry().dir_components();
                    let dir: Vec<&[u8]> = dir.iter().map(Vec::as_slice).collect();
                    let shown = symlink::present(s.options.symlinks, &s.shares, &dir, &raw);
                    match s.attrs_of(it.entry()).map_err(|e| errno(&e)) {
                        Ok(attrs) => reply.call((
                            Retained::as_ptr(
                                &FSReadSymlinkResult::initWithContents_symlinkAttributes(
                                    FSReadSymlinkResult::alloc(),
                                    &FSFileName::from_bytes(&shown),
                                    &attrs,
                                ),
                            )
                            .cast_mut(),
                            null_mut(),
                        )),
                        Err(e) => fail(e),
                    }
                }
                Err(e) => fail(errno(&e)),
            }
        }

        #[unsafe(method(createItemNamed:type:inDirectory:attributes:context:replyHandler:))]
        fn create_item(
            &self,
            name: &FSFileName,
            kind: FSItemType,
            dir: &FSItem,
            attrs: &FSItemSetAttributesRequest,
            _context: &FSContext,
            reply: &DynBlock<dyn Fn(*mut FSCreateItemResult, *mut NSError)>,
        ) {
            let fail = |e: Retained<NSError>| reply.call((null_mut(), err_ptr(&e)));
            let Ok(s) = self.ivars().live() else {
                return fail(posix_error(libc::EIO));
            };
            let Some(dir) = item(dir) else {
                return fail(posix_error(libc::EINVAL));
            };
            if let Err(e) = s.read_only() {
                return fail(e);
            }
            let bytes = name.to_bytes();
            let perm = if attrs.isValid(FSItemAttribute::Mode) {
                attrs.mode() & mode::ALLPERMS
            } else {
                mode::NEW_FILE_MODE
            };
            let made = match kind {
                FSItemType::File => s
                    .client
                    .create(
                        dir.entry().node,
                        &bytes,
                        perm,
                        true,
                        OpenFlags {
                            read: true,
                            write: true,
                            ..OpenFlags::default()
                        },
                    )
                    .map(|(node, attr, fh)| {
                        let _ = s.client.release(fh);
                        (node, attr)
                    }),
                FSItemType::Directory => s.client.mkdir(dir.entry().node, &bytes, perm),
                _ => return fail(posix_error(libc::ENOTSUP)),
            };
            let made = made.map_err(|e| errno(&e)).and_then(|(node, attr)| {
                s.found(dir.entry(), &bytes, node, attr.kind)
                    .and_then(|it| {
                        let dir_attrs = s.attrs_of(dir.entry()).map_err(|e| errno(&e))?;
                        let item_attrs = s.attributes(it.entry(), &attr);
                        Ok((it, item_attrs, dir_attrs))
                    })
            });
            match made {
                Ok((it, item_attrs, dir_attrs)) => reply.call((
                    Retained::as_ptr(&FSCreateItemResult::initWithNewItem_newItemName_newItemAttributes_directoryAttributes_freeSpace(
                        FSCreateItemResult::alloc(),
                        &it,
                        &FSFileName::from_bytes(&bytes),
                        &item_attrs,
                        &dir_attrs,
                        None,
                    ))
                    .cast_mut(),
                    null_mut(),
                )),
                Err(e) => fail(e),
            }
        }

        #[unsafe(method(createSymbolicLinkNamed:inDirectory:attributes:linkContents:context:replyHandler:))]
        fn create_symbolic_link(
            &self,
            name: &FSFileName,
            dir: &FSItem,
            _attrs: &FSItemSetAttributesRequest,
            contents: &FSFileName,
            _context: &FSContext,
            reply: &DynBlock<dyn Fn(*mut FSCreateSymlinkResult, *mut NSError)>,
        ) {
            let fail = |e: Retained<NSError>| reply.call((null_mut(), err_ptr(&e)));
            let Ok(s) = self.ivars().live() else {
                return fail(posix_error(libc::EIO));
            };
            let Some(dir) = item(dir) else {
                return fail(posix_error(libc::EINVAL));
            };
            if let Err(e) = s.read_only() {
                return fail(e);
            }
            let bytes = name.to_bytes();
            // The host user's own text, stored verbatim; reading it back
            // goes through the mount's symlink mode like any other link.
            let made = s
                .client
                .symlink(dir.entry().node, &bytes, &contents.to_bytes())
                .map_err(|e| errno(&e))
                .and_then(|(node, _)| {
                    s.found(dir.entry(), &bytes, node, FileKind::Symlink)
                        .and_then(|it| {
                            let item_attrs = s.attrs_of(it.entry()).map_err(|e| errno(&e))?;
                            let dir_attrs = s.attrs_of(dir.entry()).map_err(|e| errno(&e))?;
                            Ok((it, item_attrs, dir_attrs))
                        })
                });
            match made {
                Ok((it, item_attrs, dir_attrs)) => reply.call((
                    Retained::as_ptr(&FSCreateSymlinkResult::initWithNewItem_newItemName_newItemAttributes_directoryAttributes_freeSpace(
                        FSCreateSymlinkResult::alloc(),
                        &it,
                        &FSFileName::from_bytes(&bytes),
                        &item_attrs,
                        &dir_attrs,
                        None,
                    ))
                    .cast_mut(),
                    null_mut(),
                )),
                Err(e) => fail(e),
            }
        }

        #[unsafe(method(createLinkToItem:named:inDirectory:context:replyHandler:))]
        fn create_link(
            &self,
            it: &FSItem,
            name: &FSFileName,
            dir: &FSItem,
            _context: &FSContext,
            reply: &DynBlock<dyn Fn(*mut FSCreateLinkResult, *mut NSError)>,
        ) {
            let fail = |e: Retained<NSError>| reply.call((null_mut(), err_ptr(&e)));
            let Ok(s) = self.ivars().live() else {
                return fail(posix_error(libc::EIO));
            };
            let (Some(it), Some(dir)) = (item(it), item(dir)) else {
                return fail(posix_error(libc::EINVAL));
            };
            if let Err(e) = s.read_only() {
                return fail(e);
            }
            let bytes = name.to_bytes();
            match s.client.link(it.entry().node, dir.entry().node, &bytes) {
                // The server counted a lookup for the new name; give it back
                // — FSKit keeps using the item it already has.
                Ok((node, _)) => {
                    let _ = s.client.forget(node, 1);
                    let made = s
                        .attrs_of(it.entry())
                        .and_then(|a| s.attrs_of(dir.entry()).map(|d| (a, d)))
                        .map_err(|e| errno(&e));
                    match made {
                        Ok((link_attrs, dir_attrs)) => reply.call((
                            Retained::as_ptr(&FSCreateLinkResult::initWithLinkName_linkAttributes_directoryAttributes_freeSpace(
                                FSCreateLinkResult::alloc(),
                                &FSFileName::from_bytes(&bytes),
                                &link_attrs,
                                &dir_attrs,
                                None,
                            ))
                            .cast_mut(),
                            null_mut(),
                        )),
                        Err(e) => fail(e),
                    }
                }
                Err(e) => fail(errno(&e)),
            }
        }

        #[unsafe(method(renameItem:inDirectory:named:toNewName:inDirectory:overItem:context:replyHandler:))]
        fn rename(
            &self,
            it: &FSItem,
            from_dir: &FSItem,
            from: &FSFileName,
            to: &FSFileName,
            to_dir: &FSItem,
            _over: Option<&FSItem>,
            _context: &FSContext,
            reply: &DynBlock<dyn Fn(*mut FSRenameItemResult, *mut NSError)>,
        ) {
            let fail = |e: Retained<NSError>| reply.call((null_mut(), err_ptr(&e)));
            let Ok(s) = self.ivars().live() else {
                return fail(posix_error(libc::EIO));
            };
            let (Some(it), Some(from_dir), Some(to_dir)) = (item(it), item(from_dir), item(to_dir))
            else {
                return fail(posix_error(libc::EINVAL));
            };
            if let Err(e) = s.read_only() {
                return fail(e);
            }
            let (from, to) = (from.to_bytes(), to.to_bytes());
            if let Err(e) =
                s.client
                    .rename(from_dir.entry().node, &from, to_dir.entry().node, &to, 0)
            {
                return fail(errno(&e));
            }
            s.tree.removed(to_dir.entry(), &to);
            if s.tree.renamed(it.entry(), to_dir.entry(), &to).is_err() {
                return fail(posix_error(libc::EIO));
            }
            let attrs = s
                .attrs_of(it.entry())
                .and_then(|r| {
                    s.attrs_of(from_dir.entry()).and_then(|f| {
                        if Arc::ptr_eq(from_dir.entry(), to_dir.entry()) {
                            Ok((r, f.clone(), f))
                        } else {
                            s.attrs_of(to_dir.entry()).map(|t| (r, f, t))
                        }
                    })
                })
                .map_err(|e| errno(&e));
            match attrs {
                Ok((renamed, src_dir, dst_dir)) => reply.call((
                    Retained::as_ptr(&FSRenameItemResult::initWithNewName_renamedItemAttributes_sourceDirectoryAttributes_destinationDirectoryAttributes_overItemAttributes_freeSpace(
                        FSRenameItemResult::alloc(),
                        &FSFileName::from_bytes(&to),
                        &renamed,
                        &src_dir,
                        &dst_dir,
                        None,
                        None,
                    ))
                    .cast_mut(),
                    null_mut(),
                )),
                Err(e) => fail(e),
            }
        }

        #[unsafe(method(removeItem:named:fromDirectory:context:replyHandler:))]
        fn remove(
            &self,
            it: &FSItem,
            name: &FSFileName,
            dir: &FSItem,
            _context: &FSContext,
            reply: &DynBlock<dyn Fn(*mut FSRemoveItemResult, *mut NSError)>,
        ) {
            let fail = |e: Retained<NSError>| reply.call((null_mut(), err_ptr(&e)));
            let Ok(s) = self.ivars().live() else {
                return fail(posix_error(libc::EIO));
            };
            let (Some(it), Some(dir)) = (item(it), item(dir)) else {
                return fail(posix_error(libc::EINVAL));
            };
            if let Err(e) = s.read_only() {
                return fail(e);
            }
            // The removed item's attributes go in the result, so they
            // must be read before it goes away.
            let item_attrs = match s.attrs_of(it.entry()) {
                Ok(a) => a,
                Err(e) => return fail(errno(&e)),
            };
            let bytes = name.to_bytes();
            let done = if it.entry().kind == FileKind::Dir {
                s.client.rmdir(dir.entry().node, &bytes)
            } else {
                s.client.unlink(dir.entry().node, &bytes)
            };
            match done {
                Ok(()) => {
                    s.tree.removed(dir.entry(), &bytes);
                    match s.attrs_of(dir.entry()) {
                        Ok(dir_attrs) => reply.call((
                            Retained::as_ptr(&FSRemoveItemResult::initWithItemAttributes_directoryAttributes_freeSpace(
                                FSRemoveItemResult::alloc(),
                                &item_attrs,
                                &dir_attrs,
                                None,
                            ))
                            .cast_mut(),
                            null_mut(),
                        )),
                        Err(e) => fail(errno(&e)),
                    }
                }
                Err(e) => fail(errno(&e)),
            }
        }
    }

    unsafe impl FSVolumeDataCacheHandler for Volume {
        #[unsafe(method(openItem:modes:cacheMode:context:replyHandler:))]
        fn cache_open(
            &self,
            it: &FSItem,
            modes: FSVolumeOpenModes,
            _cache_mode: FSDataCacheMode,
            _context: &FSContext,
            reply: &DynBlock<dyn Fn(*mut FSOpenItemResult, *mut NSError)>,
        ) {
            let fail = |e: Retained<NSError>| reply.call((null_mut(), err_ptr(&e)));
            let granted = |it: &Item, c: FSKernelCacheCoherencyType| {
                it.ivars()
                    .coherency
                    .store(c.0, std::sync::atomic::Ordering::Relaxed);
                match FSOpenItemResult::initWithGrantedCoherency(FSOpenItemResult::alloc(), c) {
                    Some(r) => reply.call((Retained::as_ptr(&r).cast_mut(), null_mut())),
                    None => fail(posix_error(libc::EIO)),
                }
            };
            let Ok(s) = self.ivars().live() else {
                return fail(posix_error(libc::EIO));
            };
            let Some(it) = item(it) else {
                return fail(posix_error(libc::EINVAL));
            };
            let write = modes.0 & FSVolumeOpenModes::Write.0 != 0;
            if write && let Err(e) = s.read_only() {
                return fail(e);
            }
            // Non-files never carry a data cache.
            if it.entry().kind != FileKind::File {
                return granted(it, FSKernelCacheCoherencyType::NoCache);
            }
            match s.handle(it, write) {
                Ok(_) => {
                    let watched = it.ivars().open.lock().map(|o| o.watched).unwrap_or(false);
                    granted(it, self.ivars().grant(write, watched));
                }
                Err(e) => fail(errno(&e)),
            }
        }

        #[unsafe(method(closeItem:context:replyHandler:))]
        fn cache_close(&self, it: &FSItem, _context: &FSContext, reply: &DynBlock<dyn Fn()>) {
            if let Some(it) = item(it) {
                let open =
                    std::mem::take(&mut *it.ivars().open.lock().unwrap_or_else(|e| e.into_inner()));
                if let Some(fh) = open.fh
                    && let Ok(s) = self.ivars().live()
                {
                    let _ = s.client.release(fh);
                }
                it.ivars().coherency.store(
                    FSKernelCacheCoherencyType::NoCache.0,
                    std::sync::atomic::Ordering::Relaxed,
                );
            }
            reply.call(());
        }

        #[unsafe(method(upgradeItem:cacheMode:context:replyHandler:))]
        fn cache_upgrade(
            &self,
            it: &FSItem,
            _cache_mode: FSDataCacheMode,
            _context: &FSContext,
            reply: &DynBlock<dyn Fn(*mut FSUpgradeItemResult, *mut NSError)>,
        ) {
            let fail = |e: Retained<NSError>| reply.call((null_mut(), err_ptr(&e)));
            let Some(it) = item(it) else {
                return fail(posix_error(libc::EINVAL));
            };
            let (write, watched) = it
                .ivars()
                .open
                .lock()
                .map(|o| (o.write, o.watched))
                .unwrap_or((false, false));
            let c = self.ivars().grant(write, watched);
            it.ivars()
                .coherency
                .store(c.0, std::sync::atomic::Ordering::Relaxed);
            match FSUpgradeItemResult::initWithGrantedCoherency(FSUpgradeItemResult::alloc(), c) {
                Some(r) => reply.call((Retained::as_ptr(&r).cast_mut(), null_mut())),
                None => fail(posix_error(libc::EIO)),
            }
        }
    }

    unsafe impl FSVolumeOpenCloseHandler for Volume {
        #[unsafe(method(openItem:withModes:context:replyHandler:))]
        fn open_item(
            &self,
            it: &FSItem,
            modes: FSVolumeOpenModes,
            _context: &FSContext,
            reply: &Reply0,
        ) {
            let Ok(s) = self.ivars().live() else {
                return reply.call((err_ptr(&posix_error(libc::EIO)),));
            };
            let Some(it) = item(it) else {
                return reply.call((err_ptr(&posix_error(libc::EINVAL)),));
            };
            let write = modes.0 & FSVolumeOpenModes::Write.0 != 0;
            if write && let Err(e) = s.read_only() {
                return reply.call((err_ptr(&e),));
            }
            if it.entry().kind != FileKind::File {
                return reply.call((null_mut(),));
            }
            match s.handle(it, write) {
                Ok(_) => reply.call((null_mut(),)),
                Err(e) => reply.call((err_ptr(&errno(&e)),)),
            }
        }

        #[unsafe(method(closeItem:keepingModes:context:replyHandler:))]
        fn close_item(
            &self,
            it: &FSItem,
            keep: FSVolumeOpenModes,
            _context: &FSContext,
            reply: &Reply0,
        ) {
            if let Some(it) = item(it)
                && keep.0 == 0
            {
                let open =
                    std::mem::take(&mut *it.ivars().open.lock().unwrap_or_else(|e| e.into_inner()));
                if let Some(fh) = open.fh
                    && let Ok(s) = self.ivars().live()
                {
                    let _ = s.client.release(fh);
                }
            }
            reply.call((null_mut(),));
        }
    }

    unsafe impl FSVolumeReadWriteHandler for Volume {
        #[unsafe(method(readFromFile:offset:length:intoBuffer:replyHandler:))]
        fn read(
            &self,
            it: &FSItem,
            offset: libc::off_t,
            length: usize,
            buffer: &FSMutableFileDataBuffer,
            reply: &DynBlock<dyn Fn(*mut FSReadFileResult, *mut NSError)>,
        ) {
            let fail = |e: Retained<NSError>| reply.call((null_mut(), err_ptr(&e)));
            let Ok(s) = self.ivars().live() else {
                return fail(posix_error(libc::EIO));
            };
            let Some(it) = item(it) else {
                return fail(posix_error(libc::EINVAL));
            };
            let (Ok(offset), cap) = (u64::try_from(offset), length.min(buffer.length())) else {
                return fail(posix_error(libc::EINVAL));
            };
            let fh = match s.handle(it, false) {
                Ok(fh) => fh,
                Err(e) => return fail(errno(&e)),
            };
            let dst = buffer.mutableBytes().cast::<u8>();
            let mut done = 0usize;
            while done < cap {
                let want = (cap - done).min(MAX_IO as usize) as u32;
                match s.client.read(fh, offset + done as u64, want) {
                    Ok(d) if d.is_empty() => break,
                    Ok(d) => {
                        let n = d.len().min(cap - done);
                        // SAFETY: FSKit's buffer holds `buffer.length()`
                        // bytes and `done + n <= cap` stays within it.
                        unsafe { std::ptr::copy_nonoverlapping(d.as_ptr(), dst.add(done), n) };
                        done += n;
                    }
                    Err(e) if done == 0 => return fail(errno(&e)),
                    Err(_) => break,
                }
            }
            match s.attrs_of(it.entry()) {
                Ok(attrs) => reply.call((
                    Retained::as_ptr(&FSReadFileResult::initWithBytesRead_itemAttributes(
                        FSReadFileResult::alloc(),
                        done,
                        &attrs,
                    ))
                    .cast_mut(),
                    null_mut(),
                )),
                Err(e) => fail(errno(&e)),
            }
        }

        #[unsafe(method(writeContents:toFile:atOffset:replyHandler:))]
        fn write(
            &self,
            contents: &NSData,
            it: &FSItem,
            offset: libc::off_t,
            reply: &DynBlock<dyn Fn(*mut FSWriteFileResult, *mut NSError)>,
        ) {
            let fail = |e: Retained<NSError>| reply.call((null_mut(), err_ptr(&e)));
            let Ok(s) = self.ivars().live() else {
                return fail(posix_error(libc::EIO));
            };
            let Some(it) = item(it) else {
                return fail(posix_error(libc::EINVAL));
            };
            if let Err(e) = s.read_only() {
                return fail(e);
            }
            let Ok(offset) = u64::try_from(offset) else {
                return fail(posix_error(libc::EINVAL));
            };
            let fh = match s.handle(it, true) {
                Ok(fh) => fh,
                Err(e) => return fail(errno(&e)),
            };
            let data = contents.to_vec();
            let mut done = 0usize;
            for chunk in data.chunks(MAX_IO as usize) {
                match s.client.write(fh, offset + done as u64, chunk) {
                    Ok(n) => {
                        done += n as usize;
                        if (n as usize) < chunk.len() {
                            break;
                        }
                    }
                    Err(e) if done == 0 => return fail(errno(&e)),
                    Err(_) => break,
                }
            }
            match s.attrs_of(it.entry()) {
                Ok(attrs) => reply.call((
                    Retained::as_ptr(
                        &FSWriteFileResult::initWithBytesWritten_itemAttributes_freeSpace(
                            FSWriteFileResult::alloc(),
                            done,
                            &attrs,
                            None,
                        ),
                    )
                    .cast_mut(),
                    null_mut(),
                )),
                Err(e) => fail(errno(&e)),
            }
        }
    }

    unsafe impl FSVolumeXattrHandler for Volume {
        #[unsafe(method(xattrOperationsInhibited))]
        fn xattr_operations_inhibited(&self) -> bool {
            self.ivars().live().map(|l| !l.xattrs()).unwrap_or(true)
        }

        #[unsafe(method(getXattrNamed:ofItem:context:replyHandler:))]
        fn get_xattr(
            &self,
            name: &FSFileName,
            it: &FSItem,
            _context: &FSContext,
            reply: &DynBlock<dyn Fn(*mut FSGetXattrResult, *mut NSError)>,
        ) {
            let fail = |e: Retained<NSError>| reply.call((null_mut(), err_ptr(&e)));
            let Ok(s) = self.ivars().live() else {
                return fail(posix_error(libc::EIO));
            };
            let Some(it) = item(it) else {
                return fail(posix_error(libc::EINVAL));
            };
            let Some(guest) = s
                .xattrs()
                .then(|| xattr_to_guest(s.options.xattrs, &name.to_bytes()))
                .flatten()
            else {
                return fail(posix_error(libc::ENOTSUP));
            };
            match s.client.getxattr(it.entry().node, &guest) {
                Ok(v) => reply.call((
                    Retained::as_ptr(&FSGetXattrResult::initWithXattrValue(
                        FSGetXattrResult::alloc(),
                        &NSData::with_bytes(&v),
                    ))
                    .cast_mut(),
                    null_mut(),
                )),
                Err(e) => fail(errno(&e)),
            }
        }

        #[unsafe(method(setXattrNamed:toData:onItem:policy:context:replyHandler:))]
        fn set_xattr(
            &self,
            name: &FSFileName,
            value: Option<&NSData>,
            it: &FSItem,
            policy: FSSetXattrPolicy,
            _context: &FSContext,
            reply: &DynBlock<dyn Fn(*mut FSSetXattrResult, *mut NSError)>,
        ) {
            let fail = |e: Retained<NSError>| reply.call((null_mut(), err_ptr(&e)));
            let Ok(s) = self.ivars().live() else {
                return fail(posix_error(libc::EIO));
            };
            let Some(it) = item(it) else {
                return fail(posix_error(libc::EINVAL));
            };
            if let Err(e) = s.read_only() {
                return fail(e);
            }
            let Some(guest) = s
                .xattrs()
                .then(|| xattr_to_guest(s.options.xattrs, &name.to_bytes()))
                .flatten()
            else {
                return fail(posix_error(libc::ENOTSUP));
            };
            let node = it.entry().node;
            let done = match (policy, value) {
                (FSSetXattrPolicy::Delete, _) => s.client.removexattr(node, &guest),
                (_, None) => return fail(posix_error(libc::EINVAL)),
                (p, Some(v)) => s
                    .client
                    .setxattr(node, &guest, &v.to_vec(), p.0.min(2) as u32),
            };
            match done {
                Ok(()) => reply.call((
                    Retained::as_ptr(&FSSetXattrResult::initWithFreeSpace(
                        FSSetXattrResult::alloc(),
                        None,
                    ))
                    .cast_mut(),
                    null_mut(),
                )),
                Err(e) => fail(errno(&e)),
            }
        }

        #[unsafe(method(listXattrsOfItem:context:replyHandler:))]
        fn list_xattrs(
            &self,
            it: &FSItem,
            _context: &FSContext,
            reply: &DynBlock<dyn Fn(*mut FSListXattrsResult, *mut NSError)>,
        ) {
            let Ok(s) = self.ivars().live() else {
                return reply.call((null_mut(), err_ptr(&posix_error(libc::EIO))));
            };
            let Some(it) = item(it) else {
                return reply.call((null_mut(), err_ptr(&posix_error(libc::EINVAL))));
            };
            let names = if s.xattrs() {
                match s.client.listxattr(it.entry().node) {
                    Ok(n) => n,
                    Err(e) => return reply.call((null_mut(), err_ptr(&errno(&e)))),
                }
            } else {
                Vec::new()
            };
            let shown: Vec<Retained<FSFileName>> = names
                .iter()
                .filter_map(|n| xattr_to_host(s.options.xattrs, n))
                .map(|n| FSFileName::from_bytes(&n))
                .collect();
            let array = NSArray::from_retained_slice(&shown);
            reply.call((
                Retained::as_ptr(&FSListXattrsResult::initWithXattrNames(
                    FSListXattrsResult::alloc(),
                    &array,
                ))
                .cast_mut(),
                null_mut(),
            ));
        }
    }
);

// FSKit already calls every method on arbitrary queues; the client's
// event reader is just one more. `Retained<Volume>` can move to it.
unsafe impl Send for Volume {}
unsafe impl Sync for Volume {}

impl Volume {
    /// A pending volume: the session connects at `activate`, where
    /// macOS 27 delivers the task options.
    pub fn new(target: String, options: Options, name: &str) -> Retained<Volume> {
        let state = State {
            pending: Mutex::new(Pending { target, options }),
            live: OnceLock::new(),
            eject: Arc::new(AtomicBool::new(true)),
        };
        let id = FSVolumeIdentifier::initWithUUID(FSVolumeIdentifier::alloc(), &NSUUID::new());
        let this = Volume::alloc().set_ivars(state);
        unsafe {
            msg_send![super(this), initWithVolumeID: &*id, volumeName: &*FSFileName::from_bytes(name.as_bytes())]
        }
    }

    pub fn close(&self) {
        self.ivars().eject.store(false, Ordering::SeqCst);
        if let Ok(s) = self.ivars().live() {
            s.client.close();
        }
    }

    /// Activation succeeded at least once — used to let a fresh
    /// `loadResource` replace a volume that never went live.
    pub fn is_live(&self) -> bool {
        self.ivars().live.get().is_some()
    }

    /// A server-pushed `Invalidate` becomes a kernel cache state
    /// change on the item it names: `Invalidate` drops cached
    /// data/attributes and a directory's name cache, `Revoke` does
    /// that and starts reclamation for a gone item. Downgrading to
    /// `NoCache` is safe — the next open re-negotiates.
    fn on_event(&self, ev: &Event) {
        let Event::Invalidate { node, what } = ev;
        let Ok(s) = self.ivars().live() else {
            return;
        };
        let Some(it) = s.tree.by_node(*node) else {
            return;
        };
        let action = match what {
            Invalidate::Gone => FSKernelCacheCoherencyAction::Revoke,
            _ => FSKernelCacheCoherencyAction::Invalidate,
        };
        let fsitem: &FSItem = unsafe { &*(Retained::as_ptr(&it) as *const FSItem) };
        // SAFETY: `self` is an `FSVolume`.
        let vol: &FSVolume = unsafe { &*(self as *const _ as *const FSVolume) };
        let e = vol.set_cache_state(
            fsitem,
            FSDataCacheMode::ReadWriteWithCache,
            FSKernelCacheCoherencyType::NoCache,
            action,
        );
        if !e.is_null() {
            let e = unsafe { &*e };
            log(&format!("setCacheState for a {what:?} event failed: {e}"));
        }
    }
}
