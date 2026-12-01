/*
 * Copyright (c) 2026 Daphne Pfister
 * SPDX-License-Identifier: BSD-2-Clause
 * See LICENSE file for full license text
 */

//! The FSKit front end (docs/design/fskit.md).
//!
//! The platform-neutral half — mount [`options`], the volume's item
//! [`tree`], and how guest attributes are [`present`]ed — is always
//! built and tested. The module's Objective-C classes and the agent
//! protocol need the `fskit` feature on macOS; the `container-mount-fskit`
//! app extension is their executable.

pub mod options;
pub mod present;
pub mod tree;

#[cfg(all(target_os = "macos", feature = "fskit"))]
pub mod sys;

#[cfg(all(target_os = "macos", feature = "fskit"))]
pub mod agent;

#[cfg(all(target_os = "macos", feature = "fskit"))]
pub mod volume;

#[cfg(all(target_os = "macos", feature = "fskit"))]
pub mod filesystem;
