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
    io::Read as _,
    path::{Path, PathBuf},
};

pub use actor_framework::{ResourceActor, ResourceClient};
pub use client::DeviceClient;
use common::util::bluetooth_mac::is_avd_directory;
pub use device_actor::DeviceActor;
pub use device_api::{DeviceAction, DeviceActionResult};
pub use error::DeviceError;
use netsim_model::{AvdMacSnapshot, ChipKind};
use tracing::warn;

const MAX_AVD_INI_BYTES: u64 = 64 * 1024;

/// Creates a new Device actor runner and its client.
pub fn new() -> (ResourceActor<DeviceActor>, DeviceClient) {
    let (runner, client) = ResourceActor::new(32);
    // TODO: Expose configuration for timeouts
    (runner, DeviceClient::new(Box::new(client)))
}

fn read_ini_target_path(ini_path: &Path) -> Option<PathBuf> {
    let meta = fs::metadata(ini_path).ok()?;
    if !meta.is_file() || meta.len() > MAX_AVD_INI_BYTES {
        return None;
    }
    let mut content = String::new();
    fs::File::open(ini_path).ok()?.take(MAX_AVD_INI_BYTES + 1).read_to_string(&mut content).ok()?;
    if content.len() as u64 > MAX_AVD_INI_BYTES {
        return None;
    }
    content.lines().find_map(|line| {
        let trimmed = line.trim();
        trimmed
            .starts_with("path=")
            .then(|| trimmed.split_once('=').map(|(_, v)| PathBuf::from(v.trim())))?
    })
}

fn canonicalize_avd_input(raw_path: &str) -> Option<PathBuf> {
    let canonical = fs::canonicalize(raw_path).ok()?;
    let is_ini =
        canonical.is_file() && canonical.extension().is_some_and(|e| e.eq_ignore_ascii_case("ini"));
    if is_ini {
        let target = read_ini_target_path(&canonical).and_then(|p| fs::canonicalize(p).ok());
        if target.as_deref().is_some_and(is_avd_directory) {
            return Some(canonical);
        }
        warn!("Ignoring AVD .ini pointing to non-AVD path: {}", canonical.display());
        return None;
    }
    if is_avd_directory(&canonical) {
        Some(canonical)
    } else {
        warn!("Ignoring non-AVD avd_path: {}", canonical.display());
        None
    }
}

/// Validates, canonicalizes, and loads an AVD Bluetooth MAC snapshot off-actor.
///
/// Rejects arbitrary non-AVD filesystem paths and netsimd's discovery directory before scanning or
/// persisting `netsim.ini`.
pub async fn load_avd_mac_snapshot(
    chip_kind: ChipKind,
    use_legacy_address: bool,
    avd_path: &str,
) -> Option<AvdMacSnapshot> {
    if chip_kind != ChipKind::BLUETOOTH || use_legacy_address || avd_path.is_empty() {
        return None;
    }
    let raw = avd_path.to_string();
    let canonical =
        tokio::task::spawn_blocking(move || canonicalize_avd_input(&raw)).await.ok().flatten()?;
    let ctx = common::util::bluetooth_mac::load_avd_mac_context(canonical.to_str()?).await?;
    let avd_dir = ctx.avd_dir;
    let canonical_dir = tokio::task::spawn_blocking(move || {
        let dir = fs::canonicalize(&avd_dir).ok()?;
        if is_avd_directory(&dir) {
            Some(dir)
        } else {
            warn!("Ignoring resolved non-AVD directory: {}", dir.display());
            None
        }
    })
    .await
    .ok()
    .flatten()?;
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
}
