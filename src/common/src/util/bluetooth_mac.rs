//  Copyright 2023 The Android Open Source Project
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

//! Persistent Bluetooth MAC address assignment for virtual devices.
//!
//! MACs are stored per AVD in `netsim.ini` when `avd_path` is known, and
//! otherwise tracked in memory by device name for the lifetime of netsimd.

use std::{
    collections::{HashMap, HashSet},
    error::Error,
    fmt::Write as _,
    fs,
    io::Read as _,
    ops::RangeInclusive,
    path::{Path, PathBuf},
};

use tokio::sync::Mutex;
use tracing::{info, warn};

use super::ini_file::{IniParserOptions, parse_ini};
use crate::err;

#[derive(Debug, Default, PartialEq)]
struct NetsimConfig {
    bluetooth_address: Option<String>,
}

fn parse_avd_ini(content: &str) -> Result<HashMap<String, String>, String> {
    parse_ini(content, &IniParserOptions { strict: true }).map_err(|e| e.to_string())
}

fn serialize_ini(config: &NetsimConfig) -> String {
    let mut content = String::new();
    if let Some(address) = &config.bluetooth_address {
        let _ = writeln!(content, "bluetooth.address = {address}");
    }
    content
}

impl NetsimConfig {
    fn from_ini(content: &str) -> Result<Self, String> {
        let map = parse_avd_ini(content)?;
        Ok(NetsimConfig { bluetooth_address: map.get("bluetooth.address").cloned() })
    }
}

fn list_avd_ini_files(avd_root: &Path) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let mut ini_files = Vec::new();
    if !avd_root.exists() {
        return Ok(ini_files);
    }
    for entry in fs::read_dir(avd_root)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file()
            && let Some(extension) = path.extension()
            && extension == "ini"
        {
            ini_files.push(path);
        } else if path.is_dir()
            && (path.extension().and_then(|ext| ext.to_str()) == Some("avd")
                || path.join("netsim.ini").exists())
        {
            ini_files.push(path);
        }
    }
    Ok(ini_files)
}

/// Prefix used by `websocket-server` for synthesized unnamed client device names.
pub const UNNAMED_WEBSOCKET_DEVICE_PREFIX: &str = "websocket-device-";

/// Prefix used by `hci-server` for ephemeral TCP client device names.
pub const UNNAMED_HCI_SOCKET_DEVICE_PREFIX: &str = "socket-";

/// Validates that a Bluetooth MAC address consists of 6 two-digit hex octets
/// separated by colons or hyphens (e.g. "00:11:22:33:44:55" or "00-11-22-33-44-55").
pub fn is_valid_mac_address(addr: &str) -> bool {
    let separator = if addr.contains(':') {
        ':'
    } else if addr.contains('-') {
        '-'
    } else {
        return false;
    };
    let parts: Vec<&str> = addr.split(separator).collect();
    parts.len() == 6
        && parts.iter().all(|part| part.len() == 2 && part.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Normalizes a validated MAC address to uppercase colon-separated form.
pub fn normalize_mac_address(addr: &str) -> String {
    addr.to_ascii_uppercase().replace('-', ":")
}

fn get_path_from_avd_ini(ini_content: &str) -> Result<PathBuf, String> {
    for line in ini_content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("path=")
            && let Some((_, path_value)) = trimmed.split_once('=')
        {
            return Ok(PathBuf::from(path_value.trim()));
        }
    }
    Err("Could not find the 'path=' key in the AVD .ini file.".to_string())
}

const MAX_INI_FILE_BYTES: u64 = 64 * 1024;

fn read_ini_file_bounded(path: &Path) -> Result<String, Box<dyn Error>> {
    let metadata = fs::metadata(path)?;
    if !metadata.is_file() {
        return Err(format!("INI path is not a regular file: {}", path.display()).into());
    }
    if metadata.len() > MAX_INI_FILE_BYTES {
        return Err(format!("INI file exceeds maximum size: {}", path.display()).into());
    }
    let file = fs::File::open(path)?;
    let mut content = String::new();
    file.take(MAX_INI_FILE_BYTES + 1).read_to_string(&mut content)?;
    if content.len() as u64 > MAX_INI_FILE_BYTES {
        return Err(format!("INI file exceeds maximum size: {}", path.display()).into());
    }
    Ok(content)
}

fn get_avd_data_path(avd_path: &Path) -> Result<PathBuf, Box<dyn Error>> {
    if !avd_path.exists() {
        return Err(format!("AVD path not found: {}", avd_path.display()).into());
    }
    if avd_path.is_dir() {
        return Ok(avd_path.to_path_buf());
    }
    let content = read_ini_file_bounded(avd_path)?;
    let avd_dir_path = get_path_from_avd_ini(&content)?;
    Ok(avd_dir_path)
}

fn read_netsim_config_for_avd(avd_ini_path: &Path) -> Result<NetsimConfig, Box<dyn Error>> {
    let avd_dir_path = get_avd_data_path(avd_ini_path)?;
    let config_path = avd_dir_path.join("netsim.ini");
    if !config_path.exists() {
        return Ok(NetsimConfig::default());
    }
    let contents = read_ini_file_bounded(&config_path)?;
    NetsimConfig::from_ini(&contents).map_err(Into::into)
}

fn write_netsim_config_for_avd(
    avd_ini_path: &Path,
    config: &NetsimConfig,
) -> Result<(), Box<dyn Error>> {
    let avd_dir_path = get_avd_data_path(avd_ini_path)?;
    if !avd_dir_path.exists() {
        fs::create_dir_all(&avd_dir_path)?;
    }
    let config_path = avd_dir_path.join("netsim.ini");
    let contents = serialize_ini(config);
    fs::write(config_path, contents)?;
    Ok(())
}

fn read_all_bluetooth_addresses(avd_root: &Path) -> Result<HashSet<String>, Box<dyn Error>> {
    let mut used_addresses = HashSet::new();
    let ini_files = list_avd_ini_files(avd_root)?;
    for ini_path in ini_files {
        match read_netsim_config_for_avd(&ini_path) {
            Ok(config) => {
                if let Some(address) = config.bluetooth_address
                    && is_valid_mac_address(&address)
                {
                    used_addresses.insert(normalize_mac_address(&address));
                }
            }
            Err(error) => {
                warn!(
                    code = err::Code::NetsimIniReadFailed as u32,
                    %error,
                    path = %ini_path.display(),
                    "Failed to read netsim.ini, skipping address scan"
                );
            }
        }
    }
    Ok(used_addresses)
}

const GENERATED_MAC_RANGE: RangeInclusive<u32> = 1..=0x00FF_FFFF;
const GENERATED_MAC_COUNT: u32 = *GENERATED_MAC_RANGE.end();

fn format_generated_mac(seq: u32) -> String {
    let [_, b1, b2, b3] = seq.to_be_bytes();
    format!("BB:BB:BB:{b1:02X}:{b2:02X}:{b3:02X}")
}

fn is_named_device(device_key: &str) -> bool {
    !device_key.is_empty()
        && device_key != "Unknown"
        && !device_key.starts_with(UNNAMED_WEBSOCKET_DEVICE_PREFIX)
        && !device_key.starts_with(UNNAMED_HCI_SOCKET_DEVICE_PREFIX)
}

/// In-memory Bluetooth MAC allocator for collision-free device assignment.
#[derive(Debug, Clone)]
pub struct BluetoothMacAllocator {
    by_device: HashMap<String, String>,
    next_seq: u32,
}

impl Default for BluetoothMacAllocator {
    fn default() -> Self {
        Self { by_device: HashMap::new(), next_seq: *GENERATED_MAC_RANGE.start() }
    }
}

impl BluetoothMacAllocator {
    fn next_available_mac(&mut self, active: &HashSet<String>) -> Option<String> {
        let start_offset = self.next_seq - *GENERATED_MAC_RANGE.start();
        for offset in 0..GENERATED_MAC_COUNT {
            let seq = ((start_offset + offset) % GENERATED_MAC_COUNT) + 1;
            let mac = format_generated_mac(seq);
            if !active.contains(&mac) && !self.by_device.values().any(|reserved| reserved == &mac) {
                self.next_seq = (seq % GENERATED_MAC_COUNT) + 1;
                return Some(mac);
            }
        }
        None
    }

    fn allocate_ephemeral(&mut self, device_key: &str, active: &HashSet<String>) -> Option<String> {
        self.next_available_mac(active).or_else(|| {
            warn!(
                code = err::Code::InMemoryMacGenerateFailed as u32,
                "Failed to generate in-memory MAC for device '{device_key}'"
            );
            None
        })
    }

    /// Allocates a non-colliding Bluetooth MAC address in memory.
    ///
    /// Returns `None` when `provided` is invalid, when an unnamed device omits an
    /// address (allowing legacy fallback), or if the generated pool is exhausted.
    pub fn allocate(
        &mut self,
        device_key: &str,
        provided: &str,
        active_macs: &HashSet<String>,
    ) -> Option<String> {
        let active: HashSet<String> =
            active_macs.iter().map(|a| normalize_mac_address(a)).collect();
        let named = is_named_device(device_key);

        if !provided.is_empty() {
            if !is_valid_mac_address(provided) {
                warn!(
                    code = err::Code::InMemoryMacInvalid as u32,
                    "Refusing invalid Bluetooth MAC '{provided}' for device '{device_key}'"
                );
                return None;
            }
            let norm = normalize_mac_address(provided);
            if !active.contains(&norm) {
                if named {
                    self.by_device.insert(device_key.to_string(), norm.clone());
                }
                return Some(norm);
            }
            warn!(
                code = err::Code::AvdMacCollision as u32,
                "Requested Bluetooth MAC {norm} for device '{device_key}' is already active; \
                 allocating ephemeral MAC"
            );
            return self.allocate_ephemeral(device_key, &active);
        }

        if !named {
            return None;
        }

        let existing = self.by_device.get(device_key).filter(|m| is_valid_mac_address(m));
        if let Some(reused) = existing.filter(|m| !active.contains(m.as_str())).cloned() {
            info!("Reusing persistent in-memory MAC {reused} for device {device_key}");
            return Some(reused);
        }
        let has_existing = existing.is_some();
        let new_mac = self.allocate_ephemeral(device_key, &active)?;
        if !has_existing {
            self.by_device.insert(device_key.to_string(), new_mac.clone());
        }
        info!(
            "Assigned {} in-memory MAC {new_mac} to device {device_key}",
            if has_existing { "ephemeral" } else { "persistent" }
        );
        Some(new_mac)
    }
}

fn generate_next_mac(used_addresses: &HashSet<String>) -> Result<String, Box<dyn Error>> {
    for i in GENERATED_MAC_RANGE {
        let mac = format_generated_mac(i);
        debug_assert!(is_valid_mac_address(&mac), "Generated MAC must be valid: {mac}");
        if !used_addresses.contains(&mac) {
            return Ok(mac);
        }
    }
    Err("No available MAC addresses in the range BB:BB:BB:00:00:01 - BB:BB:BB:FF:FF:FF".into())
}

/// Returns true if `mac` is already assigned to an active device other than the
/// AVD at `avd_ini_path`: another AVD path, or an in-memory (no `avd_path`)
/// device, named or anonymous. MACs that were only discovered by scanning sibling `netsim.ini`
/// files are not claims, so a secondary AVD keeps its persisted MAC.
fn is_claimed_by_other_device(cache: &BluetoothMacCache, avd_ini_path: &str, mac: &str) -> bool {
    let claimed_by_other_avd =
        cache.by_avd_path.iter().any(|(path, assigned)| path != avd_ini_path && assigned == mac);
    let claimed_by_any_avd = cache.by_avd_path.values().any(|assigned| assigned == mac);
    let claimed_in_memory = !claimed_by_any_avd
        && (cache.anonymous_claims.contains(mac)
            || cache.by_device.values().any(|assigned| assigned == mac));
    claimed_by_other_avd || claimed_in_memory
}

fn get_or_create_bluetooth_mac(
    avd_ini_path: &str,
    cache: &mut BluetoothMacCache,
) -> Result<String, Box<dyn Error>> {
    let avd_path = PathBuf::from(avd_ini_path);
    match read_netsim_config_for_avd(&avd_path) {
        Ok(config) => {
            if let Some(address) = config.bluetooth_address
                && !address.is_empty()
                && is_valid_mac_address(&address)
            {
                let normalized = normalize_mac_address(&address);
                if !is_claimed_by_other_device(cache, avd_ini_path, &normalized) {
                    if let Some(avd_root) = avd_path.parent()
                        && let Ok(disk_addresses) = read_all_bluetooth_addresses(avd_root)
                    {
                        cache.used_macs.extend(disk_addresses);
                    }
                    cache.by_avd_path.insert(avd_ini_path.to_string(), normalized.clone());
                    cache.used_macs.insert(normalized.clone());
                    return Ok(normalized);
                }
                warn!(
                    code = err::Code::AvdMacCollision as u32,
                    "Configured MAC {normalized} for AVD {avd_ini_path} collides with an active \
                     device; generating a new MAC"
                );
            }
        }
        Err(error) => {
            warn!(
                code = err::Code::AvdConfigReadFailed as u32,
                %error,
                "Error reading config for {}. Will attempt to create/overwrite.",
                avd_ini_path
            );
        }
    }

    let avd_root = avd_path.parent().ok_or("Invalid AVD path")?;
    let used_addresses = read_all_bluetooth_addresses(avd_root)?;
    cache.used_macs.extend(used_addresses);
    let new_mac = generate_next_mac(&cache.used_macs)?;

    let new_config = NetsimConfig { bluetooth_address: Some(new_mac.clone()) };
    write_netsim_config_for_avd(&avd_path, &new_config)?;
    cache.by_avd_path.insert(avd_ini_path.to_string(), new_mac.clone());
    cache.used_macs.insert(new_mac.clone());
    info!("Generated and assigned new MAC {} to AVD {}", new_mac, avd_ini_path);
    Ok(new_mac)
}

fn set_bluetooth_mac(avd_path: &str, address: &str) -> Result<(), Box<dyn Error>> {
    let avd_ini_path = PathBuf::from(avd_path);
    let mut config = read_netsim_config_for_avd(&avd_ini_path).unwrap_or_default();
    if address.is_empty() {
        config.bluetooth_address = None;
    } else {
        if !is_valid_mac_address(address) {
            return Err(format!("Invalid Bluetooth MAC address: '{address}'").into());
        }
        if config.bluetooth_address.as_deref() == Some(address) {
            return Ok(());
        }
        config.bluetooth_address = Some(address.to_string());
    }
    write_netsim_config_for_avd(&avd_ini_path, &config)?;
    info!("Successfully updated MAC address for AVD: '{}'", avd_path);
    Ok(())
}

#[derive(Default)]
struct BluetoothMacCache {
    by_device: HashMap<String, String>,
    by_avd_path: HashMap<String, String>,
    /// Explicit MACs claimed by devices without a stable name (empty or
    /// "Unknown"). Like `by_device`, claims last for the netsimd lifetime.
    anonymous_claims: HashSet<String>,
    used_macs: HashSet<String>,
}

static AVD_CONFIG_LOCK: Mutex<Option<BluetoothMacCache>> = Mutex::const_new(None);

fn resolve_in_memory_bluetooth_mac(
    cache: &mut BluetoothMacCache,
    device_name: &str,
    provided_address: &str,
) -> String {
    if device_name.is_empty() || device_name == "Unknown" {
        if !provided_address.is_empty() && is_valid_mac_address(provided_address) {
            let normalized = normalize_mac_address(provided_address);
            cache.anonymous_claims.insert(normalized.clone());
            cache.used_macs.insert(normalized.clone());
            return normalized;
        }
        return String::new();
    }
    if !provided_address.is_empty() {
        if !is_valid_mac_address(provided_address) {
            warn!(
                code = err::Code::InMemoryMacInvalid as u32,
                "Refusing to persist invalid MAC address '{provided_address}' for device \
                 {device_name}"
            );
            return String::new();
        }
        let normalized = normalize_mac_address(provided_address);
        cache.by_device.insert(device_name.to_string(), normalized.clone());
        cache.used_macs.insert(normalized.clone());
        return normalized;
    }
    if let Some(existing) = cache.by_device.get(device_name)
        && is_valid_mac_address(existing)
    {
        info!("Reusing persistent in-memory MAC {existing} for device {device_name}");
        return existing.clone();
    }
    match generate_next_mac(&cache.used_macs) {
        Ok(new_mac) => {
            cache.by_device.insert(device_name.to_string(), new_mac.clone());
            cache.used_macs.insert(new_mac.clone());
            info!("Assigned persistent in-memory MAC {new_mac} to device {device_name}");
            new_mac
        }
        Err(error) => {
            warn!(
                code = err::Code::InMemoryMacGenerateFailed as u32,
                %error,
                "Failed to generate in-memory MAC for device {device_name}"
            );
            String::new()
        }
    }
}

/// Resolves or persists the Bluetooth MAC address asynchronously for an AVD path.
///
/// Serializes concurrent calls across async connection streams using an async
/// mutex, and offloads blocking filesystem directory scans and writes
/// to Tokio's blocking thread pool (`spawn_blocking`).
pub async fn resolve_bluetooth_mac(avd_path: &str, provided_address: &str) -> String {
    resolve_bluetooth_mac_for_device(avd_path, "", provided_address).await
}

/// Resolves or persists the Bluetooth MAC address for a device, using `avd_path`
/// when available and falling back to an in-memory map keyed by `device_name`
/// (e.g. when `qemu_next` connects without setting `avd_path`) so the device
/// retains a stable Bluetooth MAC address across `adb reboot`.
pub async fn resolve_bluetooth_mac_for_device(
    avd_path: &str,
    device_name: &str,
    provided_address: &str,
) -> String {
    let mut guard = AVD_CONFIG_LOCK.lock().await;
    if avd_path.is_empty() {
        let cache = guard.get_or_insert_with(BluetoothMacCache::default);
        return resolve_in_memory_bluetooth_mac(cache, device_name, provided_address);
    }
    let avd_path = avd_path.to_string();
    let device_name = device_name.to_string();
    let address = provided_address.to_string();
    tokio::task::spawn_blocking(move || {
        let cache = guard.get_or_insert_with(BluetoothMacCache::default);
        resolve_bluetooth_mac_blocking(cache, &avd_path, &device_name, &address)
    })
    .await
    .unwrap_or_else(|error| {
        warn!(
            code = err::Code::BtMacResolveJoinFailed as u32,
            %error,
            "Failed to join spawn_blocking for resolve_bluetooth_mac"
        );
        String::new()
    })
}

fn resolve_bluetooth_mac_blocking(
    cache: &mut BluetoothMacCache,
    avd_path: &str,
    device_name: &str,
    address: &str,
) -> String {
    if address.is_empty() {
        match get_or_create_bluetooth_mac(avd_path, cache) {
            Ok(addr) => {
                if !device_name.is_empty() && device_name != "Unknown" {
                    cache.by_device.insert(device_name.to_string(), addr.clone());
                }
                info!("Assigned persistent MAC {addr} to AVD {avd_path}");
                addr
            }
            Err(error) => {
                warn!(
                    code = err::Code::MacResolveFailed as u32,
                    %error,
                    "Failed to get/create MAC for {avd_path}"
                );
                String::new()
            }
        }
    } else {
        if !is_valid_mac_address(address) {
            warn!(
                code = err::Code::AvdMacInvalid as u32,
                "Refusing to persist invalid MAC address '{address}' for AVD {avd_path}"
            );
            return String::new();
        }
        let normalized = normalize_mac_address(address);
        if let Err(error) = set_bluetooth_mac(avd_path, &normalized) {
            warn!(
                code = err::Code::MacPersistFailed as u32,
                %error,
                "Failed to persist MAC {normalized} for AVD {avd_path}"
            );
            return String::new();
        }
        cache.by_avd_path.insert(avd_path.to_string(), normalized.clone());
        cache.used_macs.insert(normalized.clone());
        if !device_name.is_empty() && device_name != "Unknown" {
            cache.by_device.insert(device_name.to_string(), normalized.clone());
        }
        normalized
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::netsim_logger::isolated_error_stats;

    #[test]
    fn test_read_all_bluetooth_addresses_skips_corrupt_netsim_ini() {
        let dir = tempfile::tempdir().unwrap();
        let good_avd = dir.path().join("good.avd");
        fs::create_dir_all(&good_avd).unwrap();
        fs::write(good_avd.join("netsim.ini"), "bluetooth.address = BB:BB:BB:00:00:02\n").unwrap();

        let bad_avd = dir.path().join("bad.avd");
        fs::create_dir_all(&bad_avd).unwrap();
        fs::write(bad_avd.join("netsim.ini"), "corrupt_line_without_equals\n").unwrap();

        let (table, _guard) = isolated_error_stats();
        let used = read_all_bluetooth_addresses(dir.path()).unwrap();

        assert_eq!(used, HashSet::from(["BB:BB:BB:00:00:02".to_string()]));
        assert_eq!(table.snapshot(), vec![(err::Code::NetsimIniReadFailed as u32, 1)]);
    }

    #[test]
    fn test_get_or_create_bluetooth_mac_corrupt_ini_recovers_with_new_mac() {
        let dir = tempfile::tempdir().unwrap();
        let avd_root = dir.path().join("ini");
        let avds = dir.path().join("avds");
        fs::create_dir_all(&avd_root).unwrap();
        let corrupt_avd = avds.join("corrupt.avd");
        fs::create_dir_all(&corrupt_avd).unwrap();
        fs::write(corrupt_avd.join("netsim.ini"), "corrupt_entry\n").unwrap();
        let corrupt_ini = avd_root.join("corrupt.ini");
        fs::write(&corrupt_ini, format!("path={}\n", corrupt_avd.display())).unwrap();

        let mut cache = BluetoothMacCache::default();
        let (table, _guard) = isolated_error_stats();
        let recovered =
            get_or_create_bluetooth_mac(corrupt_ini.to_str().unwrap(), &mut cache).unwrap();

        assert_eq!(recovered, "BB:BB:BB:00:00:01");
        assert_eq!(
            table.snapshot(),
            vec![
                (err::Code::NetsimIniReadFailed as u32, 1),
                (err::Code::AvdConfigReadFailed as u32, 1),
            ]
        );
    }

    #[test]
    fn test_get_or_create_bluetooth_mac_collision_reassigns_mac() {
        let dir = tempfile::tempdir().unwrap();
        let avd_root = dir.path().join("ini");
        let avds = dir.path().join("avds");
        fs::create_dir_all(&avd_root).unwrap();

        let claimed = "BB:BB:BB:00:00:01";
        let mut cache = BluetoothMacCache::default();
        cache.by_device.insert("mem-dev".to_string(), claimed.to_string());
        cache.used_macs.insert(claimed.to_string());

        let collide_avd = avds.join("collide.avd");
        fs::create_dir_all(&collide_avd).unwrap();
        fs::write(collide_avd.join("netsim.ini"), format!("bluetooth.address = {claimed}\n"))
            .unwrap();
        let collide_ini = avd_root.join("collide.ini");
        fs::write(&collide_ini, format!("path={}\n", collide_avd.display())).unwrap();

        let (table, _guard) = isolated_error_stats();
        let reassigned =
            get_or_create_bluetooth_mac(collide_ini.to_str().unwrap(), &mut cache).unwrap();

        assert_eq!(reassigned, "BB:BB:BB:00:00:02");
        assert_eq!(table.snapshot(), vec![(err::Code::AvdMacCollision as u32, 1)]);
    }

    #[test]
    fn test_resolve_in_memory_bluetooth_mac_invalid_records_error_code() {
        let mut cache = BluetoothMacCache::default();
        let (table, _guard) = isolated_error_stats();

        assert_eq!(resolve_in_memory_bluetooth_mac(&mut cache, "qemu-dev", "not-a-mac"), "");
        assert_eq!(table.snapshot(), vec![(err::Code::InMemoryMacInvalid as u32, 1)]);
    }

    #[test]
    fn test_resolve_in_memory_bluetooth_mac_generates_and_reuses_mac() {
        let mut cache = BluetoothMacCache::default();
        let (table, _guard) = isolated_error_stats();

        let assigned = resolve_in_memory_bluetooth_mac(&mut cache, "qemu-dev", "");
        assert_eq!(assigned, "BB:BB:BB:00:00:01");
        assert_eq!(resolve_in_memory_bluetooth_mac(&mut cache, "qemu-dev", ""), assigned);
        assert!(table.snapshot().is_empty());
    }

    #[test]
    fn test_resolve_bluetooth_mac_blocking_invalid_mac_records_error_code() {
        let dir = tempfile::tempdir().unwrap();
        let valid_avd = dir.path().join("valid.avd");
        fs::create_dir_all(&valid_avd).unwrap();
        let (table, _guard) = isolated_error_stats();

        assert_eq!(
            resolve_bluetooth_mac_blocking(
                &mut BluetoothMacCache::default(),
                valid_avd.to_str().unwrap(),
                "dev-invalid",
                "bad-mac"
            ),
            ""
        );
        assert_eq!(table.snapshot(), vec![(err::Code::AvdMacInvalid as u32, 1)]);
    }

    #[test]
    fn test_resolve_bluetooth_mac_blocking_persist_failure_records_error_code() {
        let dir = tempfile::tempdir().unwrap();
        let missing_ini = dir.path().join("missing.ini");
        let (table, _guard) = isolated_error_stats();

        assert_eq!(
            resolve_bluetooth_mac_blocking(
                &mut BluetoothMacCache::default(),
                missing_ini.to_str().unwrap(),
                "dev-persist",
                "BB:BB:BB:00:00:55"
            ),
            ""
        );
        assert_eq!(table.snapshot(), vec![(err::Code::MacPersistFailed as u32, 1)]);
    }

    #[test]
    fn test_resolve_bluetooth_mac_blocking_missing_avd_records_error_codes() {
        let dir = tempfile::tempdir().unwrap();
        let missing_ini = dir.path().join("missing.ini");
        let (table, _guard) = isolated_error_stats();

        assert_eq!(
            resolve_bluetooth_mac_blocking(
                &mut BluetoothMacCache::default(),
                missing_ini.to_str().unwrap(),
                "dev-resolve",
                ""
            ),
            ""
        );
        assert_eq!(
            table.snapshot(),
            vec![
                (err::Code::AvdConfigReadFailed as u32, 1),
                (err::Code::MacResolveFailed as u32, 1),
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_resolve_bluetooth_mac_for_device_invalid_mac_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        let avd_dir = dir.path().join("valid.avd");
        fs::create_dir_all(&avd_dir).unwrap();

        let mac =
            resolve_bluetooth_mac_for_device(avd_dir.to_str().unwrap(), "test-dev", "not-a-mac")
                .await;
        assert_eq!(mac, "");
    }

    // Scenario: Concurrent duplicate named devices get distinct MACs and reboot reclaims primary
    #[test]
    fn test_allocator_concurrent_duplicate_gets_ephemeral_and_reboot_reclaims() {
        // Given a fresh allocator
        let mut alloc = BluetoothMacAllocator::default();
        // When two concurrent devices share the same name
        let primary = alloc.allocate("Pixel_9", "", &HashSet::new()).unwrap();
        let active = HashSet::from([primary.clone()]);
        let ephemeral = alloc.allocate("Pixel_9", "", &active).unwrap();
        // Then both receive valid distinct MACs
        assert_eq!(primary, "BB:BB:BB:00:00:01");
        assert_eq!(ephemeral, "BB:BB:BB:00:00:02");
        // When the primary disconnects and reconnects while the duplicate stays active
        let after_reboot = alloc.allocate("Pixel_9", "", &HashSet::from([ephemeral])).unwrap();
        // Then the rebooted device reclaims its primary MAC
        assert_eq!(after_reboot, primary);
    }

    // Scenario: Explicit MAC normalizes when idle and allocates an ephemeral MAC when active
    #[test]
    fn test_allocator_explicit_mac_normalizes_and_deduplicates_active_collision() {
        // Given a fresh allocator
        let mut alloc = BluetoothMacAllocator::default();
        // When a device requests a lowercase hyphenated MAC that is not active
        let assigned = alloc.allocate("Pixel_9", "aa-bb-cc-dd-ee-ff", &HashSet::new()).unwrap();
        assert_eq!(assigned, "AA:BB:CC:DD:EE:FF");
        // When a concurrent duplicate requests the same MAC while it is active
        let active = HashSet::from(["aa:bb:cc:dd:ee:ff".to_string()]);
        let dup = alloc.allocate("Pixel_9", "AA:BB:CC:DD:EE:FF", &active).unwrap();
        // Then the duplicate gets an ephemeral non-colliding MAC and primary remains reclaimable
        assert_eq!(dup, "BB:BB:BB:00:00:01");
        assert_eq!(alloc.allocate("Pixel_9", "", &HashSet::from([dup])).unwrap(), assigned);
    }

    // Scenario: Generated MACs skip both live active MACs and offline device reservations
    #[test]
    fn test_allocator_skips_reserved_and_active_macs_on_generation() {
        // Given Device A reserved BB:BB:BB:00:00:01 and an active chip holds BB:BB:BB:00:00:02
        let mut alloc = BluetoothMacAllocator::default();
        assert_eq!(
            alloc.allocate("dev-a", "BB:BB:BB:00:00:01", &HashSet::new()).unwrap(),
            "BB:BB:BB:00:00:01"
        );
        let active = HashSet::from(["bb:bb:bb:00:00:02".to_string()]);
        // When Device B requests a generated MAC while Device A is offline
        let assigned = alloc.allocate("dev-b", "", &active).unwrap();
        // Then both the reserved and active MACs are skipped
        assert_eq!(assigned, "BB:BB:BB:00:00:03");
    }

    // Scenario: Unnamed, websocket-device-*, and hci-server socket-* clients without a MAC return None
    #[test]
    fn test_allocator_unnamed_and_websocket_devices_without_mac_return_none() {
        // Given a fresh allocator
        let mut alloc = BluetoothMacAllocator::default();
        // When unnamed or synthesized ephemeral clients omit an explicit MAC
        let results: Vec<_> =
            ["", "Unknown", "websocket-device-127.0.0.1:45678", "socket-127.0.0.1:45678"]
                .into_iter()
                .map(|name| alloc.allocate(name, "", &HashSet::new()))
                .collect();
        // Then each call returns None so the caller falls back to legacy addressing
        assert_eq!(results, vec![None, None, None, None]);
    }

    // Scenario: Explicit MAC on a synthesized websocket-device-* client creates no reservation
    #[test]
    fn test_allocator_websocket_explicit_mac_skips_by_device_reservation() {
        // Given a fresh allocator
        let mut alloc = BluetoothMacAllocator::default();
        // When an unnamed websocket client supplies an explicit MAC
        let assigned = alloc
            .allocate("websocket-device-127.0.0.1:45678", "bb-bb-bb-00-00-01", &HashSet::new())
            .unwrap();
        // Then the MAC is normalized without reserving BB:BB:BB:00:00:01 in by_device
        assert_eq!(assigned, "BB:BB:BB:00:00:01");
        assert_eq!(
            alloc.allocate("Pixel_9", "", &HashSet::new()).as_deref(),
            Some("BB:BB:BB:00:00:01")
        );
    }

    // Scenario: Invalid explicit MAC returns None and records InMemoryMacInvalid error stat
    #[test]
    fn test_allocator_invalid_explicit_mac_returns_none_and_records_stat() {
        // Given a fresh allocator and isolated error stats
        let mut alloc = BluetoothMacAllocator::default();
        let (table, _guard) = isolated_error_stats();
        // When an invalid explicit MAC is supplied for a named device
        let result = alloc.allocate("Pixel_9", "not-a-mac", &HashSet::new());
        // Then allocation returns None and increments InMemoryMacInvalid
        assert_eq!(result, None);
        assert_eq!(table.snapshot(), vec![(err::Code::InMemoryMacInvalid as u32, 1)]);
    }

    // Scenario: Sequence cursor wraps from 0xFF_FFFF back to 0x00_0001
    #[test]
    fn test_allocator_wraps_sequence_past_max() {
        // Given an allocator whose sequence cursor sits at the maximum generated MAC
        let mut alloc =
            BluetoothMacAllocator { next_seq: *GENERATED_MAC_RANGE.end(), ..Default::default() };
        // When two devices allocate generated MACs back-to-back
        let at_max = alloc.allocate("dev-max", "", &HashSet::new());
        let wrapped = alloc.allocate("dev-wrap", "", &HashSet::new());
        // Then allocation assigns the maximum MAC and wraps cleanly back to 00:00:01
        assert_eq!(at_max.as_deref(), Some("BB:BB:BB:FF:FF:FF"));
        assert_eq!(wrapped.as_deref(), Some("BB:BB:BB:00:00:01"));
    }
}
