/*
 * Copyright (c) 2026 Daphne Pfister
 * SPDX-License-Identifier: BSD-2-Clause
 * See LICENSE file for full license text
 */

//! The FSKit module's executable — `ContainerMount.appex` (built by
//! `scripts/build-fskit.sh`; docs/design/fskit.md). Everything lives in
//! `container_mount::fskit`; this only enters Foundation's extension
//! runtime.

#[cfg(target_os = "macos")]
fn main() {
    container_mount::fskit::filesystem::run()
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("container-mount-fskit is a macOS FSKit module");
    std::process::exit(1);
}
