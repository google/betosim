// Copyright 2025 The Android Open Source Project
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#![deny(unsafe_code)]

//! Device Actor
//!
//! This crate provides the `DeviceActor` which manages the lifecycle of devices
//! and their associated chips.

mod device_actor;
pub mod err;
mod error;
mod lifecycle;
mod service;
mod stats;
#[cfg(test)]
mod test_utils;
mod utils;

pub mod client;
use std::{
    fs,
    path::{Path, PathBuf},
};

pub use actor_framework::{ResourceActor, ResourceClient};
pub use client::DeviceClient;
use common::util::bluetooth_mac::{
    AVD_SCAN_TIMEOUT, is_avd_directory, is_trusted_avd_ini, load_avd_mac_context_until,
    read_avd_ini_target_path, resolve_non_symlink_path, run_avd_blocking_bounded,
};
pub use device_actor::DeviceActor;
pub use device_api::{DeviceAction, DeviceActionResult};
pub use error::DeviceError;
use netsim_model::{AvdMacSnapshot, ChipKind};
use tracing::warn;

/// Creates a new Device actor runner and its client.
pub fn new() -> (ResourceActor<DeviceActor>, DeviceClient) {
    let (runner, client) = ResourceActor::new(32);
    // TODO: Expose configuration for timeouts
    (runner, DeviceClient::new(Box::new(client)))
}

fn canonicalize_avd_input(raw_path: &str) -> Option<PathBuf> {
    let normalized = match resolve_non_symlink_path(Path::new(raw_path)) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {
            warn!(%error, "Ignoring symlinked avd_path: {raw_path}");
            return None;
        }
        Err(_) => return None,
    };
    let meta = fs::symlink_metadata(&normalized).ok()?;
    if meta.file_type().is_symlink() {
        warn!("Ignoring symlinked avd_path: {}", normalized.display());
        return None;
    }
    let is_ini =
        meta.is_file() && normalized.extension().is_some_and(|e| e.eq_ignore_ascii_case("ini"));
    if is_ini {
        let target =
            read_avd_ini_target_path(&normalized).and_then(|p| resolve_non_symlink_path(&p).ok());
        // Check the target AVD before verifying `.ini` ownership so non-AVD
        // `.ini` files (such as `netsim.ini`) avoid invoking `geteuid()`.
        if target.as_deref().is_some_and(is_avd_directory) && is_trusted_avd_ini(&normalized) {
            return Some(normalized);
        }
        warn!("Ignoring untrusted or non-AVD .ini: {}", normalized.display());
        return None;
    }
    if is_avd_directory(&normalized) {
        Some(normalized)
    } else {
        warn!("Ignoring non-AVD avd_path: {}", normalized.display());
        None
    }
}

/// Validates, canonicalizes, and loads an AVD Bluetooth MAC snapshot off-actor.
///
/// Rejects arbitrary non-AVD filesystem paths, final-component symlinks,
/// netsimd's discovery directory, and (on Unix) world-writable or
/// other-user-owned directories before scanning or persisting `netsim.ini`.
pub async fn load_avd_mac_snapshot(
    chip_kind: ChipKind,
    use_legacy_address: bool,
    avd_path: &str,
) -> Option<AvdMacSnapshot> {
    load_avd_mac_snapshot_until(
        chip_kind,
        use_legacy_address,
        avd_path,
        tokio::time::Instant::now() + AVD_SCAN_TIMEOUT,
    )
    .await
}

async fn load_avd_mac_snapshot_until(
    chip_kind: ChipKind,
    use_legacy_address: bool,
    avd_path: &str,
    deadline: tokio::time::Instant,
) -> Option<AvdMacSnapshot> {
    if chip_kind != ChipKind::BLUETOOTH || use_legacy_address || avd_path.is_empty() {
        return None;
    }
    let raw = avd_path.to_string();
    let canonical =
        run_avd_blocking_bounded(avd_path, deadline, move || canonicalize_avd_input(&raw)).await?;
    let ctx = load_avd_mac_context_until(canonical.to_str()?, deadline).await?;
    let avd_dir = ctx.avd_dir;
    let canonical_dir = run_avd_blocking_bounded(avd_path, deadline, move || {
        let dir = resolve_non_symlink_path(&avd_dir).ok()?;
        if is_avd_directory(&dir) {
            Some(dir)
        } else {
            warn!("Ignoring resolved non-AVD directory: {}", dir.display());
            None
        }
    })
    .await?;
    Some(AvdMacSnapshot {
        avd_dir: canonical_dir,
        persisted_mac: ctx.persisted_mac,
        sibling_macs: ctx.sibling_macs,
    })
}

#[cfg(test)]
mod avd_mac_tests {
    use std::collections::HashSet;

    use super::*;

    #[tokio::test]
    async fn test_load_avd_mac_snapshot_rejects_non_avd_dir_with_netsim_ini() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("not_an_avd");
        fs::create_dir_all(&plain).unwrap();
        fs::write(plain.join("netsim.ini"), "grpc.port=8555\npid=1234\n").unwrap();
        assert_eq!(
            load_avd_mac_snapshot(ChipKind::BLUETOOTH, false, plain.to_str().unwrap()).await,
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_is_avd_directory_rejects_symlink_to_avd_directory() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("Real.avd");
        let link = dir.path().join("Link.avd");
        fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(is_avd_directory(&real));
        assert!(!is_avd_directory(&link));
        assert!(!is_avd_directory(&link.join("")));
    }

    #[tokio::test]
    async fn test_load_avd_mac_snapshot_rejects_ini_pointing_to_non_avd_directory() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("plain_target");
        fs::create_dir_all(&target).unwrap();
        let ini = dir.path().join("evil.ini");
        fs::write(&ini, format!("path={}\n", target.display())).unwrap();
        assert_eq!(
            load_avd_mac_snapshot(ChipKind::BLUETOOTH, false, ini.to_str().unwrap()).await,
            None
        );
    }

    #[tokio::test]
    async fn test_load_avd_mac_snapshot_loads_avd_and_ini_and_skips_legacy_or_non_bt() {
        let dir = tempfile::tempdir().unwrap();
        let avd = dir.path().join("Pixel_9.avd");
        fs::create_dir_all(&avd).unwrap();
        fs::write(avd.join("netsim.ini"), "bluetooth.address = aa-bb-cc-00-00-11\n").unwrap();
        let ini = dir.path().join("Pixel_9.ini");
        fs::write(&ini, format!("path={}\n", avd.display())).unwrap();
        let expected = Some(AvdMacSnapshot {
            avd_dir: fs::canonicalize(&avd).unwrap(),
            persisted_mac: Some("AA:BB:CC:00:00:11".into()),
            sibling_macs: HashSet::from(["AA:BB:CC:00:00:11".into()]),
        });
        let path = avd.to_str().unwrap();
        assert_eq!(load_avd_mac_snapshot(ChipKind::BLUETOOTH, false, path).await, expected);
        assert_eq!(
            load_avd_mac_snapshot(ChipKind::BLUETOOTH, false, ini.to_str().unwrap()).await,
            expected
        );
        assert_eq!(load_avd_mac_snapshot(ChipKind::BLUETOOTH, true, path).await, None);
        assert_eq!(load_avd_mac_snapshot(ChipKind::WIFI, false, path).await, None);
    }

    #[cfg(unix)]
    #[test]
    fn test_canonicalize_avd_input_rejects_symlinked_avd_dir() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("Real.avd");
        let link = dir.path().join("Link.avd");
        fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(canonicalize_avd_input(link.to_str().unwrap()), None);
        assert_eq!(canonicalize_avd_input(link.join("").to_str().unwrap()), None);
        assert_eq!(canonicalize_avd_input(link.join(".").to_str().unwrap()), None);
    }

    #[cfg(unix)]
    #[test]
    fn test_canonicalize_avd_input_rejects_symlinked_ini() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("Real.avd");
        fs::create_dir_all(&real).unwrap();
        let ini = dir.path().join("Real.ini");
        fs::write(&ini, format!("path={}\n", real.display())).unwrap();
        let link = dir.path().join("Link.ini");
        std::os::unix::fs::symlink(&ini, &link).unwrap();
        assert_eq!(canonicalize_avd_input(link.to_str().unwrap()), None);
    }

    #[cfg(unix)]
    #[test]
    fn test_canonicalize_avd_input_rejects_ini_pointing_to_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("Real.avd");
        let link = dir.path().join("Link.avd");
        fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let ini = dir.path().join("Real.ini");
        fs::write(&ini, format!("path={}\n", link.display())).unwrap();
        assert_eq!(canonicalize_avd_input(ini.to_str().unwrap()), None);
        fs::write(&ini, format!("path={}/\n", link.display())).unwrap();
        assert_eq!(canonicalize_avd_input(ini.to_str().unwrap()), None);
    }

    #[cfg(unix)]
    #[test]
    fn test_canonicalize_avd_input_accepts_ancestor_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real_root = dir.path().join("real_root");
        let alias_root = dir.path().join("alias_root");
        let avd = real_root.join("Pixel_9.avd");
        fs::create_dir_all(&avd).unwrap();
        std::os::unix::fs::symlink(&real_root, &alias_root).unwrap();
        let via_alias = alias_root.join("Pixel_9.avd");
        assert_eq!(
            canonicalize_avd_input(via_alias.to_str().unwrap()),
            Some(fs::canonicalize(&avd).unwrap())
        );
    }

    #[tokio::test]
    async fn test_load_avd_mac_snapshot_returns_none_when_deadline_expired() {
        let dir = tempfile::tempdir().unwrap();
        let avd = dir.path().join("Pixel_9.avd");
        fs::create_dir_all(&avd).unwrap();
        let expired = tokio::time::Instant::now();
        assert_eq!(
            load_avd_mac_snapshot_until(ChipKind::BLUETOOTH, false, avd.to_str().unwrap(), expired)
                .await,
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_canonicalize_avd_input_rejects_ini_in_world_writable_parent() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("Real.avd");
        let shared = dir.path().join("shared");
        fs::create_dir_all(&real).unwrap();
        fs::create_dir_all(&shared).unwrap();
        let ini = shared.join("evil.ini");
        fs::write(&ini, format!("path={}\n", real.display())).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(canonicalize_avd_input(ini.to_str().unwrap()), None);
    }
}
