/*
 * Copyright (c) 2026 Daphne Pfister
 * SPDX-License-Identifier: BSD-2-Clause
 * See LICENSE file for full license text
 */

//! The module ↔ agent hand-off (docs/design/fskit.md "The agent").
//!
//! The sandboxed module can't run `container` or reach the apiserver,
//! so it asks `container-mount fskit-agent` — a launchd agent vending
//! [`SERVICE`] — for a connection. One XPC request (`target`, `user`,
//! `read_only`) gets one reply: the dialed fd, the session token, the
//! user the server owns new files as, and the container's host shares
//! (for `symlinks=shares`), or an error. The module runs the handshake
//! itself, so it verifies its own peer; the agent is out of the data
//! path from then on.
//!
//! Both ends pin each other's code signature: the identifier, plus —
//! in a build stamped with `CONTAINER_MOUNT_TEAM_ID`, which every
//! profile-signed build is — an Apple-issued certificate from that
//! team. Same-user processes can already run `container mount`, so the
//! pins are defense in depth, not the boundary.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use block2::RcBlock;

/// The agent's Mach service (the launchd `MachServices` key).
pub const SERVICE: &str = "io.github.daphnediane.container-mount.agent";

/// The FSKit module's code-signing identifier.
pub const MODULE_ID: &str = "io.github.daphnediane.container-mount.fskit";

/// The agent's (the `container-mount` binary's) code-signing identifier.
pub const AGENT_ID: &str = "io.github.daphnediane.container-mount";

/// The Apple team this build pins its peer to, stamped at build time
/// from the signing profile (`build.rs` checks its shape). `None` in an
/// unstamped build — ad-hoc ones, which can't mount anyway.
pub const TEAM_ID: Option<&str> = match option_env!("CONTAINER_MOUNT_TEAM_ID") {
    Some(t) if !t.is_empty() => Some(t),
    _ => None,
};

/// A code requirement for `identifier`, pinned to `team` when given.
#[must_use]
pub fn requirement(identifier: &str, team: Option<&str>) -> String {
    match team {
        Some(team) => format!(
            "identifier \"{identifier}\" and anchor apple generic \
             and certificate leaf[subject.OU] = \"{team}\""
        ),
        None => format!("identifier \"{identifier}\""),
    }
}

/// What the agent requires of a client: the FSKit module.
#[must_use]
pub fn module_requirement() -> String {
    requirement(MODULE_ID, TEAM_ID)
}

/// What the module requires of the agent: the `container-mount` binary.
#[must_use]
pub fn agent_requirement() -> String {
    requirement(AGENT_ID, TEAM_ID)
}

/// How long the agent lingers after its last request.
const IDLE: Duration = Duration::from_secs(60);

/// A connection request from the module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// Container id or machine name (the resource URL's host).
    pub target: String,
    /// `user=`, or `None` for the target's default.
    pub user: Option<String>,
    pub read_only: bool,
}

/// What the agent hands back.
#[derive(Debug)]
pub struct Granted {
    /// A connected stream to a server that hasn't handshaken yet.
    pub fd: OwnedFd,
    pub token: [u8; 32],
    /// The user spec the server owns new files as.
    pub user: String,
    /// `(guest destination, host source)` of each virtiofs share.
    pub shares: Vec<(String, String)>,
}

type Xpc = *mut c_void;

#[repr(C)]
struct Opaque {
    _p: [u8; 0],
}

const LISTENER: u64 = 1;

unsafe extern "C" {
    static _xpc_type_dictionary: Opaque;
    static _xpc_type_connection: Opaque;
    static _xpc_type_error: Opaque;
    static _xpc_error_key_description: c_char;

    fn xpc_connection_create_mach_service(
        name: *const c_char,
        queue: *mut c_void,
        flags: u64,
    ) -> Xpc;
    fn xpc_connection_set_event_handler(conn: Xpc, handler: *const c_void);
    fn xpc_connection_set_peer_code_signing_requirement(
        conn: Xpc,
        requirement: *const c_char,
    ) -> c_int;
    fn xpc_connection_activate(conn: Xpc);
    fn xpc_connection_cancel(conn: Xpc);
    fn xpc_connection_send_message(conn: Xpc, msg: Xpc);
    fn xpc_connection_send_message_with_reply_sync(conn: Xpc, msg: Xpc) -> Xpc;
    fn xpc_dictionary_create(keys: *const *const c_char, values: *const Xpc, count: usize) -> Xpc;
    fn xpc_dictionary_create_reply(original: Xpc) -> Xpc;
    fn xpc_dictionary_set_string(dict: Xpc, key: *const c_char, value: *const c_char);
    fn xpc_dictionary_get_string(dict: Xpc, key: *const c_char) -> *const c_char;
    fn xpc_dictionary_set_bool(dict: Xpc, key: *const c_char, value: bool);
    fn xpc_dictionary_get_bool(dict: Xpc, key: *const c_char) -> bool;
    fn xpc_dictionary_set_data(dict: Xpc, key: *const c_char, bytes: *const c_void, len: usize);
    fn xpc_dictionary_get_data(dict: Xpc, key: *const c_char, len: *mut usize) -> *const c_void;
    fn xpc_dictionary_set_fd(dict: Xpc, key: *const c_char, fd: c_int);
    fn xpc_dictionary_dup_fd(dict: Xpc, key: *const c_char) -> c_int;
    fn xpc_get_type(obj: Xpc) -> *const Opaque;
    fn xpc_release(obj: Xpc);
    fn dispatch_main() -> !;
}

/// An owned XPC object.
struct Obj(Xpc);

impl Drop for Obj {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { xpc_release(self.0) };
        }
    }
}

fn cstring(s: &str) -> Result<CString, String> {
    CString::new(s).map_err(|_| format!("`{s}` contains NUL"))
}

unsafe fn get_string(dict: Xpc, key: &CStr) -> Option<String> {
    let p = unsafe { xpc_dictionary_get_string(dict, key.as_ptr()) };
    (!p.is_null()).then(|| unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
}

unsafe fn get_data(dict: Xpc, key: &CStr) -> Option<Vec<u8>> {
    let mut len = 0usize;
    let p = unsafe { xpc_dictionary_get_data(dict, key.as_ptr(), &mut len) };
    (!p.is_null()).then(|| unsafe { std::slice::from_raw_parts(p.cast::<u8>(), len) }.to_vec())
}

unsafe fn set_string(dict: Xpc, key: &CStr, value: &str) -> Result<(), String> {
    let v = cstring(value)?;
    unsafe { xpc_dictionary_set_string(dict, key.as_ptr(), v.as_ptr()) };
    Ok(())
}

/// Ask the agent for a connection (module side). Blocks until the
/// agent has started and dialed a server, a few seconds at most.
pub fn request(req: &Request) -> Result<Granted, String> {
    let service = cstring(SERVICE)?;
    let pin = cstring(&agent_requirement())?;
    let ignore = RcBlock::new(|_event: Xpc| {});
    unsafe {
        let conn = Obj(xpc_connection_create_mach_service(
            service.as_ptr(),
            std::ptr::null_mut(),
            0,
        ));
        if conn.0.is_null() {
            return Err(format!("couldn't create an XPC connection to {SERVICE}"));
        }
        xpc_connection_set_event_handler(conn.0, (&raw const *ignore).cast());
        if xpc_connection_set_peer_code_signing_requirement(conn.0, pin.as_ptr()) != 0 {
            return Err("couldn't pin the agent's code signature".into());
        }
        xpc_connection_activate(conn.0);

        let msg = Obj(xpc_dictionary_create(std::ptr::null(), std::ptr::null(), 0));
        set_string(msg.0, c"op", "connect")?;
        set_string(msg.0, c"target", &req.target)?;
        if let Some(u) = &req.user {
            set_string(msg.0, c"user", u)?;
        }
        xpc_dictionary_set_bool(msg.0, c"read_only".as_ptr(), req.read_only);
        let reply = Obj(xpc_connection_send_message_with_reply_sync(conn.0, msg.0));
        xpc_connection_cancel(conn.0);

        if xpc_get_type(reply.0) == &raw const _xpc_type_error {
            let p = xpc_dictionary_get_string(reply.0, &raw const _xpc_error_key_description);
            let why = if p.is_null() {
                "unknown error".into()
            } else {
                CStr::from_ptr(p).to_string_lossy()
            };
            return Err(format!(
                "the container-mount agent isn't reachable ({why}) — run `container-mount fskit install`"
            ));
        }
        if xpc_get_type(reply.0) != &raw const _xpc_type_dictionary {
            return Err("unexpected reply from the container-mount agent".into());
        }
        if let Some(e) = get_string(reply.0, c"error") {
            return Err(e);
        }
        let token: [u8; 32] = get_data(reply.0, c"token")
            .and_then(|t| t.try_into().ok())
            .ok_or("agent reply carried no token")?;
        let user = get_string(reply.0, c"user").ok_or("agent reply carried no user")?;
        let shares = match get_string(reply.0, c"shares") {
            Some(json) => serde_json::from_str(&json).map_err(|e| format!("agent shares: {e}"))?,
            None => Vec::new(),
        };
        let fd = xpc_dictionary_dup_fd(reply.0, c"fd".as_ptr());
        if fd < 0 {
            return Err("agent reply carried no fd".into());
        }
        Ok(Granted {
            fd: OwnedFd::from_raw_fd(fd),
            token,
            user,
            shares,
        })
    }
}

/// Run the agent's listener forever (agent side). `handle` does the
/// `container` work for one request; it runs on the requesting
/// connection's queue. Exits after [`IDLE`] without a request — launchd
/// starts it again on the next lookup.
pub fn serve<F>(require: Option<&str>, handle: F) -> !
where
    F: Fn(Request) -> Result<Granted, String> + Send + Sync + 'static,
{
    let handle = Arc::new(handle);
    let busy = Arc::new(AtomicUsize::new(0));
    let last = Arc::new(AtomicU64::new(now()));
    let service = cstring(SERVICE).expect("constant has no NUL");
    let require = require.map(|r| cstring(r).expect("requirement has no NUL"));
    {
        let (busy, last) = (Arc::clone(&busy), Arc::clone(&last));
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(5));
                if busy.load(Ordering::SeqCst) == 0
                    && now().saturating_sub(last.load(Ordering::SeqCst)) > IDLE.as_secs()
                {
                    std::process::exit(0);
                }
            }
        });
    }
    unsafe {
        let listener =
            xpc_connection_create_mach_service(service.as_ptr(), std::ptr::null_mut(), LISTENER);
        if listener.is_null() {
            eprintln!(
                "container-mount fskit-agent: can't listen on {SERVICE} (not started by launchd?)"
            );
            std::process::exit(1);
        }
        let on_peer = RcBlock::new(move |peer: Xpc| {
            if xpc_get_type(peer) != &raw const _xpc_type_connection {
                return;
            }
            if let Some(r) = &require
                && xpc_connection_set_peer_code_signing_requirement(peer, r.as_ptr()) != 0
            {
                xpc_connection_cancel(peer);
                return;
            }
            let (handle, busy, last) = (Arc::clone(&handle), Arc::clone(&busy), Arc::clone(&last));
            let on_message = RcBlock::new(move |msg: Xpc| {
                if xpc_get_type(msg) != &raw const _xpc_type_dictionary {
                    return; // errors: the peer went away or failed the pin
                }
                busy.fetch_add(1, Ordering::SeqCst);
                let reply = Obj(xpc_dictionary_create_reply(msg));
                if !reply.0.is_null() {
                    match parse(msg).and_then(|req| handle(req)) {
                        Ok(g) => {
                            let shares =
                                serde_json::to_string(&g.shares).unwrap_or_else(|_| "[]".into());
                            xpc_dictionary_set_fd(reply.0, c"fd".as_ptr(), g.fd.as_raw_fd());
                            xpc_dictionary_set_data(
                                reply.0,
                                c"token".as_ptr(),
                                g.token.as_ptr().cast(),
                                g.token.len(),
                            );
                            let _ = set_string(reply.0, c"user", &g.user);
                            let _ = set_string(reply.0, c"shares", &shares);
                        }
                        Err(e) => {
                            let _ = set_string(reply.0, c"error", &e);
                        }
                    }
                    xpc_connection_send_message(peer, reply.0);
                }
                last.store(now(), Ordering::SeqCst);
                busy.fetch_sub(1, Ordering::SeqCst);
            });
            xpc_connection_set_event_handler(peer, (&raw const *on_message).cast());
            xpc_connection_activate(peer);
        });
        xpc_connection_set_event_handler(listener, (&raw const *on_peer).cast());
        xpc_connection_activate(listener);
        dispatch_main()
    }
}

unsafe fn parse(msg: Xpc) -> Result<Request, String> {
    unsafe {
        if get_string(msg, c"op").as_deref() != Some("connect") {
            return Err("unknown agent request".into());
        }
        let target = get_string(msg, c"target").ok_or("request names no target")?;
        Ok(Request {
            target,
            user: get_string(msg, c"user"),
            read_only: xpc_dictionary_get_bool(msg, c"read_only".as_ptr()),
        })
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_requirement_pins_team_with_apple_anchor() {
        assert_eq!(
            requirement(MODULE_ID, Some("ABCDE12345")),
            "identifier \"io.github.daphnediane.container-mount.fskit\" and anchor apple generic \
             and certificate leaf[subject.OU] = \"ABCDE12345\""
        );
    }

    #[test]
    fn test_requirement_without_team_is_identifier_only() {
        assert_eq!(
            requirement(AGENT_ID, None),
            "identifier \"io.github.daphnediane.container-mount\""
        );
    }

    #[test]
    fn test_requirements_follow_the_build_stamp() {
        assert_eq!(module_requirement(), requirement(MODULE_ID, TEAM_ID));
        assert_eq!(agent_requirement(), requirement(AGENT_ID, TEAM_ID));
    }
}
