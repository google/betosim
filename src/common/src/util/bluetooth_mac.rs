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
    fs::{self, OpenOptions},
    io::{self, Read as _, Write as _},
    ops::RangeInclusive,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::{
    sync::{Mutex, Semaphore},
    task::JoinHandle,
    time::Instant,
};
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

// Bound worst-case sibling scans on cluttered AVD roots (~256 .ini/.avd pairs or 2,048 raw
// entries); remaining siblings still rely on active and in-memory MAC deduplication.
const MAX_AVD_SCAN_ENTRIES: usize = 512;
const MAX_AVD_RAW_SCAN_MULTIPLIER: usize = 4;
/// Bounds AVD scan and validation waits against startup budgets; timeouts
/// degrade to in-memory allocation without disk writes.
pub const AVD_SCAN_TIMEOUT: Duration = Duration::from_secs(5);
// Cap concurrent blocking AVD validation and scan tasks (8 vs Tokio's 512
// default blocking threads; persist_netsim_mac_excluding stays separate) so 8
// stalled syscalls on unauthenticated inputs cannot exhaust the pool and later
// loads degrade to ephemeral MACs.
const MAX_CONCURRENT_AVD_BLOCKING_TASKS: usize = 8;
static AVD_BLOCKING_SEMAPHORE: Semaphore = Semaphore::const_new(MAX_CONCURRENT_AVD_BLOCKING_TASKS);
static PERSIST_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn list_avd_ini_files_bounded(
    root: &Path,
    max: usize,
    stop: &AtomicBool,
) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let mut ini_files = Vec::new();
    if !root.exists() {
        return Ok(ini_files);
    }
    let raw_cap = max.saturating_mul(MAX_AVD_RAW_SCAN_MULTIPLIER);
    for (seen, entry) in fs::read_dir(root)?.enumerate() {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if ini_files.len() >= max || seen >= raw_cap {
            let matched = ini_files.len();
            warn!("AVD scan cap ({matched}/{max}, raw {seen}/{raw_cap}) in {}", root.display());
            break;
        }
        let path = entry?.path();
        if (path.is_file() && path.extension().is_some_and(|ext| ext == "ini"))
            || (path.is_dir()
                && (path.extension().and_then(|ext| ext.to_str()) == Some("avd")
                    || path.join("netsim.ini").exists()))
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
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;

        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(format!("INI path is not a regular file: {}", path.display()).into());
    }
    if metadata.len() > MAX_INI_FILE_BYTES {
        return Err(format!("INI file exceeds maximum size: {}", path.display()).into());
    }
    let mut content = String::new();
    file.take(MAX_INI_FILE_BYTES + 1).read_to_string(&mut content)?;
    if content.len() as u64 > MAX_INI_FILE_BYTES {
        return Err(format!("INI file exceeds maximum size: {}", path.display()).into());
    }
    Ok(content)
}

/// Reads a bounded `.ini` file without following final symlinks or blocking on
/// FIFOs (on Unix) and returns its trimmed `path=` target.
pub fn read_avd_ini_target_path(ini_path: &Path) -> Option<PathBuf> {
    let content = read_ini_file_bounded(ini_path).ok()?;
    get_path_from_avd_ini(&content).ok()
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

fn has_avd_extension(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("avd"))
}

fn canonicalize_avd_parent(path: &Path) -> Option<PathBuf> {
    let trimmed = path.components().as_path();
    let file_name = trimmed.file_name()?;
    let parent = trimmed.parent()?;
    let normalized = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
    Some(fs::canonicalize(normalized).ok()?.join(file_name))
}

/// Canonicalizes `path` while rejecting a final-component symlink.
///
/// Ancestor symlinks (such as `/var` -> `/private/var` on macOS) are preserved,
/// and canonicalization runs after the symlink check so case-insensitive
/// filesystems still normalize final-component casing.
pub fn resolve_non_symlink_path(path: &Path) -> io::Result<PathBuf> {
    let Some(candidate) = canonicalize_avd_parent(path) else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("AVD path not found: {}", path.display()),
        ));
    };
    if fs::symlink_metadata(&candidate)?.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Refusing symlinked AVD path: {}", candidate.display()),
        ));
    }
    let canonical = fs::canonicalize(&candidate)?;
    if canonical.parent() != candidate.parent()
        || fs::symlink_metadata(&candidate)?.file_type().is_symlink()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Refusing symlinked AVD path: {}", candidate.display()),
        ));
    }
    Ok(canonical)
}

#[cfg(unix)]
fn check_avd_dir_mode(stat: &nix::sys::stat::FileStat) -> io::Result<()> {
    use nix::sys::stat::Mode;

    if Mode::from_bits_truncate(stat.st_mode).contains(Mode::S_IWOTH) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Refusing to use world-writable AVD directory",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn check_avd_dir_owner(
    stat: &nix::sys::stat::FileStat,
    expected_uid: nix::unistd::Uid,
) -> io::Result<()> {
    if stat.st_uid != expected_uid.as_raw() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Refusing to use AVD directory owned by another user",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn is_regular_file(stat: &nix::sys::stat::FileStat) -> bool {
    use nix::sys::stat::SFlag;

    (SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT) == SFlag::S_IFREG
}

#[cfg(unix)]
fn is_owned_regular_file(stat: &nix::sys::stat::FileStat, expected_uid: nix::unistd::Uid) -> bool {
    is_regular_file(stat) && stat.st_uid == expected_uid.as_raw()
}

/// Returns true when `ini_path` is a regular (non-symlink) file and, on Unix,
/// resides in a non-world-writable directory and is owned by the effective
/// user.
pub fn is_trusted_avd_ini(ini_path: &Path) -> bool {
    is_trusted_avd_ini_with_uid(
        ini_path,
        #[cfg(unix)]
        nix::unistd::geteuid,
    )
}

fn is_trusted_avd_ini_with_uid(
    ini_path: &Path,
    #[cfg(unix)] expected_uid: impl FnOnce() -> nix::unistd::Uid,
) -> bool {
    let path = ini_path.components().as_path();
    let Some(parent) = path.parent() else {
        return false;
    };
    let parent = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
    #[cfg(unix)]
    {
        use nix::sys::stat::{lstat, stat};

        let Ok(parent_stat) = stat(parent) else {
            return false;
        };
        if check_avd_dir_mode(&parent_stat).is_err() {
            return false;
        }
        let Ok(ini_stat) = lstat(path) else {
            return false;
        };
        if !is_regular_file(&ini_stat) {
            return false;
        }
        is_owned_regular_file(&ini_stat, expected_uid())
    }
    #[cfg(not(unix))]
    {
        let _ = parent;
        fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
    }
}

/// Returns true when `path` is a real (non-symlink) AVD directory, not
/// netsimd's discovery directory, and (on Unix) owned by the effective user
/// and not world-writable.
pub fn is_avd_directory(path: &Path) -> bool {
    is_avd_directory_excluding(path, &super::os_utils::discovery_directory_path())
}

fn is_avd_directory_excluding(path: &Path, discovery_dir: &Path) -> bool {
    is_avd_directory_with_uid(
        path,
        discovery_dir,
        #[cfg(unix)]
        nix::unistd::geteuid,
    )
}

fn is_avd_directory_with_uid(
    path: &Path,
    discovery_dir: &Path,
    #[cfg(unix)] expected_uid: impl FnOnce() -> nix::unistd::Uid,
) -> bool {
    let path = path.components().as_path();
    #[cfg(unix)]
    let dir_stat = {
        use nix::sys::stat::{SFlag, lstat};

        let Ok(stat) = lstat(path) else {
            return false;
        };
        if (SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT) != SFlag::S_IFDIR
            || check_avd_dir_mode(&stat).is_err()
        {
            return false;
        }
        stat
    };
    #[cfg(not(unix))]
    {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return false;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return false;
        }
    }
    let Ok(canon_path) = fs::canonicalize(path) else {
        return false;
    };
    match fs::canonicalize(discovery_dir) {
        Ok(canon_disc) if canon_path == canon_disc => return false,
        Ok(_) => {}
        Err(err)
            if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {}
        Err(_) => return false,
    }
    #[cfg(unix)]
    {
        let config_stat = if has_avd_extension(path) {
            None
        } else {
            let Ok(stat) = nix::sys::stat::lstat(&path.join("config.ini")) else {
                return false;
            };
            if !is_regular_file(&stat) {
                return false;
            }
            Some(stat)
        };
        // Defer `geteuid()` until path markers pass so non-AVD inputs never
        // invoke it inside stricter sandboxes.
        let uid = expected_uid();
        check_avd_dir_owner(&dir_stat, uid).is_ok()
            && config_stat.is_none_or(|stat| is_owned_regular_file(&stat, uid))
    }
    #[cfg(not(unix))]
    {
        has_avd_extension(path)
            || fs::symlink_metadata(path.join("config.ini")).is_ok_and(|m| m.is_file())
    }
}

fn write_netsim_ini_atomic(avd_dir: &Path, config: &NetsimConfig) -> io::Result<()> {
    let seq = PERSIST_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = avd_dir.join(format!(".netsim.ini.tmp.{}.{seq}", std::process::id()));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    let write_res = file.write_all(serialize_ini(config).as_bytes());
    // Close before rename so replacing an existing netsim.ini succeeds on Windows.
    drop(file);
    write_res.and_then(|()| fs::rename(&tmp, avd_dir.join("netsim.ini"))).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

#[cfg(unix)]
fn write_netsim_ini_pinned(
    avd_dir: &Path,
    discovery_dir: &Path,
    config: &NetsimConfig,
) -> io::Result<()> {
    write_netsim_ini_pinned_for_uid(avd_dir, discovery_dir, config, nix::unistd::geteuid)
}

#[cfg(unix)]
fn write_netsim_ini_pinned_for_uid(
    avd_dir: &Path,
    discovery_dir: &Path,
    config: &NetsimConfig,
    expected_uid: impl FnOnce() -> nix::unistd::Uid,
) -> io::Result<()> {
    use nix::{
        errno::Errno,
        fcntl::{AtFlags, OFlag, open, openat, renameat},
        sys::stat::{Mode, fstat, fstatat, stat},
        unistd::{UnlinkatFlags, unlinkat},
    };

    let path = avd_dir.components().as_path();
    let dir_fd = open(
        path,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    let dir_stat = fstat(&dir_fd)?;
    check_avd_dir_mode(&dir_stat)?;
    match stat(discovery_dir) {
        Ok(disc_stat)
            if (dir_stat.st_dev, dir_stat.st_ino) == (disc_stat.st_dev, disc_stat.st_ino) =>
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Refusing to persist netsim.ini into discovery directory",
            ));
        }
        Ok(_) | Err(Errno::ENOENT | Errno::ENOTDIR) => {}
        Err(error) => return Err(error.into()),
    }
    let config_stat = if has_avd_extension(path) {
        None
    } else {
        let st = fstatat(&dir_fd, "config.ini", AtFlags::AT_SYMLINK_NOFOLLOW)
            .ok()
            .filter(is_regular_file)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Refusing to persist netsim.ini outside an AVD directory",
                )
            })?;
        Some(st)
    };
    let uid = expected_uid();
    check_avd_dir_owner(&dir_stat, uid)?;
    if config_stat.is_some_and(|st| !is_owned_regular_file(&st, uid)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Refusing to persist netsim.ini outside an AVD directory",
        ));
    }
    let seq = PERSIST_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".netsim.ini.tmp.{}.{seq}", std::process::id());
    let mode = Mode::S_IRUSR | Mode::S_IWUSR | Mode::S_IRGRP | Mode::S_IROTH;
    let tmp_fd = openat(
        &dir_fd,
        tmp_name.as_str(),
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        mode,
    )?;
    let write_res = fs::File::from(tmp_fd).write_all(serialize_ini(config).as_bytes());
    write_res
        .and_then(|()| {
            renameat(&dir_fd, tmp_name.as_str(), &dir_fd, "netsim.ini").map_err(io::Error::from)
        })
        .inspect_err(|_| {
            let _ = unlinkat(&dir_fd, tmp_name.as_str(), UnlinkatFlags::NoRemoveDir);
        })
}

#[cfg(not(unix))]
fn write_netsim_ini_pinned(
    avd_dir: &Path,
    discovery_dir: &Path,
    config: &NetsimConfig,
) -> io::Result<()> {
    if !is_avd_directory_excluding(avd_dir, discovery_dir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Refusing to persist netsim.ini in {}", avd_dir.display()),
        ));
    }
    write_netsim_ini_atomic(avd_dir, config)
}

fn write_netsim_config_for_avd(
    avd_ini_path: &Path,
    config: &NetsimConfig,
) -> Result<(), Box<dyn Error>> {
    let avd_dir_path = get_avd_data_path(avd_ini_path)?;
    if !avd_dir_path.exists() {
        fs::create_dir_all(&avd_dir_path)?;
    }
    write_netsim_ini_atomic(&avd_dir_path, config)?;
    Ok(())
}

fn read_all_bluetooth_addresses(avd_root: &Path) -> Result<HashSet<String>, Box<dyn Error>> {
    read_all_bluetooth_addresses_bounded(avd_root, usize::MAX, &AtomicBool::new(false))
}

fn read_all_bluetooth_addresses_bounded(
    root: &Path,
    max: usize,
    stop: &AtomicBool,
) -> Result<HashSet<String>, Box<dyn Error>> {
    let mut used_addresses = HashSet::new();
    let ini_files = list_avd_ini_files_bounded(root, max, stop)?;
    for ini_path in ini_files {
        if stop.load(Ordering::Relaxed) {
            break;
        }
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

/// Pre-loaded disk state for an AVD's Bluetooth MAC configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AvdMacContext {
    pub avd_dir: PathBuf,
    pub persisted_mac: Option<String>,
    pub sibling_macs: HashSet<String>,
}

/// Result of synchronous Bluetooth MAC allocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacAllocation {
    pub address: String,
    pub persist: Option<PathBuf>,
}

impl MacAllocation {
    fn ephemeral(address: String) -> Self {
        Self { address, persist: None }
    }
}

struct CancelOnDrop<'a>(&'a AtomicBool);

impl Drop for CancelOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

async fn await_scan_with_timeout(
    task: JoinHandle<Option<AvdMacContext>>,
    stop: &AtomicBool,
    path: &str,
    timeout: Duration,
) -> Option<AvdMacContext> {
    let _guard = CancelOnDrop(stop);
    match tokio::time::timeout(timeout, task).await {
        Ok(Ok(ctx)) => ctx,
        Ok(Err(error)) => {
            warn!(code = err::Code::BtMacResolveJoinFailed as u32, %error, "Join AVD scan failed");
            None
        }
        Err(_) => {
            warn!(code = err::Code::MacResolveFailed as u32, "Timed out scanning {path}");
            None
        }
    }
}

fn scan_root_for(path: &Path) -> Option<PathBuf> {
    path.file_name()?;
    let parent = path.parent()?;
    let normalized = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
    Some(fs::canonicalize(normalized).unwrap_or_else(|_| normalized.to_path_buf()))
}

async fn acquire_avd_blocking_permit(
    semaphore: &'static Semaphore,
    deadline: Instant,
) -> Option<tokio::sync::SemaphorePermit<'static>> {
    if Instant::now() >= deadline {
        return None;
    }
    let permit = tokio::time::timeout_at(deadline, semaphore.acquire()).await.ok()?.ok()?;
    (Instant::now() < deadline).then_some(permit)
}

/// Runs `op` on Tokio's blocking pool before `deadline`, capped by a shared
/// concurrency semaphore so stalled filesystem calls cannot exhaust worker
/// threads. The permit stays held until `op` returns even after a timeout.
pub async fn run_avd_blocking_bounded<T, F>(avd_path: &str, deadline: Instant, op: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> Option<T> + Send + 'static,
{
    run_blocking_with_semaphore(&AVD_BLOCKING_SEMAPHORE, avd_path, deadline, op).await
}

async fn run_blocking_with_semaphore<T, F>(
    semaphore: &'static Semaphore,
    avd_path: &str,
    deadline: Instant,
    op: F,
) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> Option<T> + Send + 'static,
{
    let Some(permit) = acquire_avd_blocking_permit(semaphore, deadline).await else {
        warn!("Timed out waiting for AVD path validation: {avd_path}");
        return None;
    };
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        op()
    });
    match tokio::time::timeout_at(deadline, task).await {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => {
            warn!(%error, "AVD path validation task failed: {avd_path}");
            None
        }
        Err(_elapsed) => {
            warn!("Timed out validating AVD path: {avd_path}");
            None
        }
    }
}

/// Loads persisted and sibling AVD Bluetooth MACs on a blocking thread with
/// scan and timeout caps. Returns `None` if `avd_path` is empty, a
/// final-component symlink, missing/not a trusted AVD directory, an untrusted
/// `.ini` redirect, or scanning times out.
pub async fn load_avd_mac_context(avd_path: &str) -> Option<AvdMacContext> {
    load_avd_mac_context_until(avd_path, Instant::now() + AVD_SCAN_TIMEOUT).await
}

/// Same as [`load_avd_mac_context`], bounded by an existing caller deadline
/// and the shared blocking-task semaphore.
pub async fn load_avd_mac_context_until(
    avd_path: &str,
    deadline: Instant,
) -> Option<AvdMacContext> {
    if avd_path.is_empty() {
        return None;
    }
    let Some(permit) = acquire_avd_blocking_permit(&AVD_BLOCKING_SEMAPHORE, deadline).await else {
        warn!(code = err::Code::MacResolveFailed as u32, "Timed out scanning {avd_path}");
        return None;
    };
    let (path_buf, cancel) = (PathBuf::from(avd_path), Arc::new(AtomicBool::new(false)));
    let (cancel_bg, dispatch) =
        (Arc::clone(&cancel), tracing::dispatcher::get_default(Clone::clone));
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        tracing::dispatcher::with_default(&dispatch, || {
            let log_err = |error: &dyn std::fmt::Display| {
                let code = err::Code::AvdConfigReadFailed as u32;
                warn!(code, %error, "Error reading {}", path_buf.display());
            };
            let input_path =
                resolve_non_symlink_path(&path_buf).inspect_err(|e| log_err(e)).ok()?;
            let avd_dir = get_avd_data_path(&input_path).inspect_err(|e| log_err(e)).ok()?;
            let avd_dir = resolve_non_symlink_path(&avd_dir).inspect_err(|e| log_err(e)).ok()?;
            if !fs::symlink_metadata(&avd_dir).is_ok_and(|m| m.is_dir()) {
                let code = err::Code::AvdConfigReadFailed as u32;
                warn!(code, "AVD data path is not a directory: {}", avd_dir.display());
                return None;
            }
            if !is_avd_directory(&avd_dir)
                || (input_path != avd_dir && !is_trusted_avd_ini(&input_path))
            {
                warn!("Ignoring untrusted or non-AVD path: {}", path_buf.display());
                return None;
            }
            let persisted_mac = read_netsim_config_for_avd(&avd_dir)
                .inspect_err(|e| log_err(e))
                .ok()
                .and_then(|c| c.bluetooth_address)
                .filter(|a| is_valid_mac_address(a))
                .map(|a| normalize_mac_address(&a));
            let input_root = scan_root_for(&input_path);
            let avd_root = scan_root_for(&avd_dir).filter(|root| input_root.as_ref() != Some(root));
            let mut sibling_macs = HashSet::new();
            for root in input_root.into_iter().chain(avd_root) {
                if cancel_bg.load(Ordering::Relaxed) {
                    break;
                }
                match read_all_bluetooth_addresses_bounded(&root, MAX_AVD_SCAN_ENTRIES, &cancel_bg)
                {
                    Ok(macs) => sibling_macs.extend(macs),
                    Err(e) => warn!(%e, "Sibling AVD scan failed in {}", root.display()),
                }
            }
            Some(AvdMacContext { avd_dir, persisted_mac, sibling_macs })
        })
    });
    let remaining = deadline.saturating_duration_since(Instant::now());
    await_scan_with_timeout(task, &cancel, avd_path, remaining).await
}

/// Validates and atomically writes a Bluetooth MAC into `avd_dir/netsim.ini` in a single blocking
/// operation.
///
/// Rejects final-component symlinks, netsimd's discovery directory, and
/// directories that neither end in `.avd` nor contain a regular (non-symlink)
/// `config.ini`. On Unix, pins the target directory with
/// `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`, verifies directory
/// ownership (`st_uid == geteuid()`), rejects world-writable directories
/// (`S_IWOTH`), checks the discovery directory via `stat` `(st_dev, st_ino)`
/// (failing closed on unexpected errors) and, for non-`.avd` directories,
/// verifies `config.ini` ownership via `fstatat` with `AT_SYMLINK_NOFOLLOW`,
/// then writes via `openat` and `renameat` on that descriptor. On non-Unix,
/// runs path-based validation in the same blocking call before
/// `write_netsim_ini_atomic`.
///
/// # Errors
/// Returns `Err` if `address` is invalid, `avd_dir` fails validation or cannot be opened,
/// writing or renaming the temp file fails, or the blocking task fails to join.
pub async fn persist_netsim_mac(avd_dir: PathBuf, address: String) -> Result<(), String> {
    persist_netsim_mac_excluding(avd_dir, address, super::os_utils::discovery_directory_path())
        .await
}

async fn persist_netsim_mac_excluding(
    avd_dir: PathBuf,
    address: String,
    discovery_dir: PathBuf,
) -> Result<(), String> {
    let (dir, addr) = (avd_dir.clone(), address.clone());
    let res = tokio::task::spawn_blocking(move || {
        if !is_valid_mac_address(&address) {
            return Err(format!("Invalid Bluetooth MAC address: '{address}'"));
        }
        let norm = normalize_mac_address(&address);
        let cfg = NetsimConfig { bluetooth_address: Some(norm.clone()) };
        write_netsim_ini_pinned(&avd_dir, &discovery_dir, &cfg).map_err(|e| e.to_string())?;
        Ok(norm)
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    match res {
        Ok(norm) => {
            info!("Persisted Bluetooth MAC {norm} to {}", dir.display());
            Ok(())
        }
        Err(error) => {
            let code = err::Code::MacPersistFailed as u32;
            warn!(code, %error, path = %dir.display(), "Failed to persist MAC {addr}");
            Err(error)
        }
    }
}

/// Synchronous Bluetooth MAC allocator for collision-free device and AVD assignment.
#[derive(Debug, Clone)]
pub struct BluetoothMacAllocator {
    by_device: HashMap<String, String>,
    by_avd: HashMap<PathBuf, String>,
    avd_fallbacks: HashMap<PathBuf, String>,
    known_disk_macs: HashSet<String>,
    next_seq: u32,
}

impl Default for BluetoothMacAllocator {
    fn default() -> Self {
        Self {
            by_device: HashMap::new(),
            by_avd: HashMap::new(),
            avd_fallbacks: HashMap::new(),
            known_disk_macs: HashSet::new(),
            next_seq: *GENERATED_MAC_RANGE.start(),
        }
    }
}

impl BluetoothMacAllocator {
    fn next_available_mac(&mut self, active: &HashSet<String>) -> Option<String> {
        let start_offset = self.next_seq - *GENERATED_MAC_RANGE.start();
        for offset in 0..GENERATED_MAC_COUNT {
            let seq = ((start_offset + offset) % GENERATED_MAC_COUNT) + 1;
            let mac = format_generated_mac(seq);
            if !active.contains(&mac)
                && !self.known_disk_macs.contains(&mac)
                && !self.by_device.values().any(|reserved| reserved == &mac)
                && !self.avd_fallbacks.values().any(|reserved| reserved == &mac)
            {
                self.next_seq = (seq % GENERATED_MAC_COUNT) + 1;
                return Some(mac);
            }
        }
        None
    }

    fn allocate_generated(
        &mut self,
        device_key: &str,
        active: &HashSet<String>,
        code: err::Code,
    ) -> Option<String> {
        self.next_available_mac(active).or_else(|| {
            warn!(code = code as u32, "Failed to generate MAC for device '{device_key}'");
            None
        })
    }

    fn allocate_collision_fallback(
        &mut self,
        device_key: &str,
        busy: &str,
        active: &HashSet<String>,
    ) -> Option<MacAllocation> {
        let code = err::Code::AvdMacCollision as u32;
        warn!(code, "MAC {busy} for '{device_key}' is already active; allocating ephemeral MAC");
        self.allocate_generated(device_key, active, err::Code::InMemoryMacGenerateFailed)
            .map(MacAllocation::ephemeral)
    }

    fn commit_disk(
        &mut self,
        avd_dir: &Path,
        device_key: &str,
        mac: String,
        persisted_on_disk: Option<&str>,
    ) -> MacAllocation {
        self.avd_fallbacks.remove(avd_dir);
        self.by_avd.insert(avd_dir.to_path_buf(), mac.clone());
        self.known_disk_macs.insert(mac.clone());
        if is_named_device(device_key) {
            self.by_device.insert(device_key.to_string(), mac.clone());
        }
        let persist = (persisted_on_disk != Some(mac.as_str())).then(|| avd_dir.to_path_buf());
        MacAllocation { address: mac, persist }
    }

    fn allocate_for_avd(
        &mut self,
        ctx: &AvdMacContext,
        device_key: &str,
        persisted: Option<&str>,
        active: &HashSet<String>,
    ) -> Option<MacAllocation> {
        if let Some(candidate) =
            persisted.or_else(|| self.by_avd.get(&ctx.avd_dir).map(String::as_str))
        {
            let candidate = candidate.to_string();
            self.known_disk_macs.insert(candidate.clone());
            if active.contains(&candidate) {
                let owned_by_other_avd =
                    self.by_avd.iter().any(|(dir, mac)| dir != &ctx.avd_dir && mac == &candidate);
                if owned_by_other_avd {
                    let code = err::Code::AvdMacCollision as u32;
                    warn!(
                        code,
                        "MAC {candidate} for '{}' is active on another AVD; persisting new MAC",
                        ctx.avd_dir.display()
                    );
                    let fresh =
                        self.allocate_generated(device_key, active, err::Code::MacResolveFailed)?;
                    return Some(self.commit_disk(&ctx.avd_dir, device_key, fresh, None));
                }
                if self.by_device.iter().any(|(key, mac)| key != device_key && mac == &candidate) {
                    if let Some(cached) = self.avd_fallbacks.get(&ctx.avd_dir).cloned() {
                        let claimed = self.known_disk_macs.contains(&cached)
                            || self.by_device.values().any(|reserved| reserved == &cached);
                        if claimed {
                            self.avd_fallbacks.remove(&ctx.avd_dir);
                        } else if !active.contains(&cached) {
                            return Some(MacAllocation::ephemeral(cached));
                        }
                    }
                    let fallback =
                        self.allocate_collision_fallback(device_key, &candidate, active)?;
                    self.avd_fallbacks
                        .entry(ctx.avd_dir.clone())
                        .or_insert_with(|| fallback.address.clone());
                    return Some(fallback);
                }
                return self.allocate_collision_fallback(device_key, &candidate, active);
            }
            return Some(self.commit_disk(&ctx.avd_dir, device_key, candidate, persisted));
        }
        let mac = self.allocate_generated(device_key, active, err::Code::MacResolveFailed)?;
        info!("Generated MAC {mac} for AVD {}", ctx.avd_dir.display());
        Some(self.commit_disk(&ctx.avd_dir, device_key, mac, None))
    }

    /// Allocates a non-colliding Bluetooth MAC address without performing disk I/O.
    ///
    /// When `avd` is `Some`, reuses the AVD's persisted or in-memory MAC and skips known offline
    /// sibling MACs. An active collision with a different AVD allocates and persists a new MAC, an
    /// active collision with another named device reuses a stable in-memory fallback MAC
    /// (`persist: None`) across reconnects without modifying `netsim.ini` (replacing it if claimed
    /// on disk or by a named device), and same-name or unowned collisions return an ephemeral MAC
    /// with `persist: None`. Returns `None` for an invalid `provided` MAC, an unnamed device
    /// without `avd` or `provided`, or an exhausted generated pool.
    pub fn allocate(
        &mut self,
        device_key: &str,
        provided: &str,
        active_macs: &HashSet<String>,
        avd: Option<&AvdMacContext>,
    ) -> Option<MacAllocation> {
        if !provided.is_empty() && !is_valid_mac_address(provided) {
            let code = if avd.is_some() {
                err::Code::AvdMacInvalid
            } else {
                err::Code::InMemoryMacInvalid
            };
            warn!(code = code as u32, "Refusing invalid MAC '{provided}' for '{device_key}'");
            return None;
        }
        let active: HashSet<String> =
            active_macs.iter().map(|a| normalize_mac_address(a)).collect();
        let persisted_norm = avd.and_then(|ctx| {
            self.known_disk_macs.extend(
                ctx.sibling_macs
                    .iter()
                    .filter(|a| is_valid_mac_address(a))
                    .map(|a| normalize_mac_address(a)),
            );
            ctx.persisted_mac
                .as_deref()
                .filter(|a| is_valid_mac_address(a))
                .map(normalize_mac_address)
        });
        if !provided.is_empty() {
            let norm = normalize_mac_address(provided);
            if active.contains(&norm) {
                return self.allocate_collision_fallback(device_key, &norm, &active);
            }
            if let Some(ctx) = avd {
                return Some(self.commit_disk(
                    &ctx.avd_dir,
                    device_key,
                    norm,
                    persisted_norm.as_deref(),
                ));
            }
            if is_named_device(device_key) {
                self.by_device.insert(device_key.to_string(), norm.clone());
            }
            return Some(MacAllocation::ephemeral(norm));
        }
        if let Some(ctx) = avd {
            return self.allocate_for_avd(ctx, device_key, persisted_norm.as_deref(), &active);
        }
        if !is_named_device(device_key) {
            return None;
        }

        let existing = self.by_device.get(device_key).filter(|m| is_valid_mac_address(m));
        if let Some(reused) = existing.filter(|m| !active.contains(m.as_str())).cloned() {
            info!("Reusing persistent in-memory MAC {reused} for device {device_key}");
            return Some(MacAllocation::ephemeral(reused));
        }
        let has_existing = existing.is_some();
        let new_mac =
            self.allocate_generated(device_key, &active, err::Code::InMemoryMacGenerateFailed)?;
        if !has_existing {
            self.by_device.insert(device_key.to_string(), new_mac.clone());
        }
        info!(
            "Assigned {} in-memory MAC {new_mac} to device {device_key}",
            if has_existing { "ephemeral" } else { "persistent" }
        );
        Some(MacAllocation::ephemeral(new_mac))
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

    fn alloc_mem(
        alloc: &mut BluetoothMacAllocator,
        device_key: &str,
        provided: &str,
        active: &HashSet<String>,
    ) -> Option<String> {
        alloc.allocate(device_key, provided, active, None).map(|res| {
            assert!(res.persist.is_none(), "in-memory allocation must not request persist");
            res.address
        })
    }

    // Scenario: Concurrent duplicate named devices get distinct MACs and reboot reclaims primary
    #[test]
    fn test_allocator_concurrent_duplicate_gets_ephemeral_and_reboot_reclaims() {
        // Given a fresh allocator
        let mut alloc = BluetoothMacAllocator::default();
        // When two concurrent devices share the same name
        let primary = alloc_mem(&mut alloc, "Pixel_9", "", &HashSet::new()).unwrap();
        let active = HashSet::from([primary.clone()]);
        let ephemeral = alloc_mem(&mut alloc, "Pixel_9", "", &active).unwrap();
        // Then both receive valid distinct MACs
        assert_eq!(primary, "BB:BB:BB:00:00:01");
        assert_eq!(ephemeral, "BB:BB:BB:00:00:02");
        // When the primary disconnects and reconnects while the duplicate stays active
        let after_reboot =
            alloc_mem(&mut alloc, "Pixel_9", "", &HashSet::from([ephemeral])).unwrap();
        // Then the rebooted device reclaims its primary MAC
        assert_eq!(after_reboot, primary);
    }

    // Scenario: Explicit MAC normalizes when idle and allocates an ephemeral MAC when active
    #[test]
    fn test_allocator_explicit_mac_normalizes_and_deduplicates_active_collision() {
        // Given a fresh allocator
        let mut alloc = BluetoothMacAllocator::default();
        // When a device requests a lowercase hyphenated MAC that is not active
        let assigned =
            alloc_mem(&mut alloc, "Pixel_9", "aa-bb-cc-dd-ee-ff", &HashSet::new()).unwrap();
        assert_eq!(assigned, "AA:BB:CC:DD:EE:FF");
        // When a concurrent duplicate requests the same MAC while it is active
        let active = HashSet::from(["aa:bb:cc:dd:ee:ff".to_string()]);
        let dup = alloc_mem(&mut alloc, "Pixel_9", "AA:BB:CC:DD:EE:FF", &active).unwrap();
        // Then the duplicate gets an ephemeral non-colliding MAC and primary remains reclaimable
        assert_eq!(dup, "BB:BB:BB:00:00:01");
        assert_eq!(alloc_mem(&mut alloc, "Pixel_9", "", &HashSet::from([dup])).unwrap(), assigned);
    }

    // Scenario: Generated MACs skip both live active MACs and offline device reservations
    #[test]
    fn test_allocator_skips_reserved_and_active_macs_on_generation() {
        // Given Device A reserved BB:BB:BB:00:00:01 and an active chip holds BB:BB:BB:00:00:02
        let mut alloc = BluetoothMacAllocator::default();
        assert_eq!(
            alloc_mem(&mut alloc, "dev-a", "BB:BB:BB:00:00:01", &HashSet::new()).unwrap(),
            "BB:BB:BB:00:00:01"
        );
        let active = HashSet::from(["bb:bb:bb:00:00:02".to_string()]);
        // When Device B requests a generated MAC while Device A is offline
        let assigned = alloc_mem(&mut alloc, "dev-b", "", &active).unwrap();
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
                .map(|name| alloc_mem(&mut alloc, name, "", &HashSet::new()))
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
        let assigned = alloc_mem(
            &mut alloc,
            "websocket-device-127.0.0.1:45678",
            "bb-bb-bb-00-00-01",
            &HashSet::new(),
        )
        .unwrap();
        // Then the MAC is normalized without reserving BB:BB:BB:00:00:01 in by_device
        assert_eq!(assigned, "BB:BB:BB:00:00:01");
        assert_eq!(
            alloc_mem(&mut alloc, "Pixel_9", "", &HashSet::new()).as_deref(),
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
        let result = alloc_mem(&mut alloc, "Pixel_9", "not-a-mac", &HashSet::new());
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
        let at_max = alloc_mem(&mut alloc, "dev-max", "", &HashSet::new());
        let wrapped = alloc_mem(&mut alloc, "dev-wrap", "", &HashSet::new());
        // Then allocation assigns the maximum MAC and wraps cleanly back to 00:00:01
        assert_eq!(at_max.as_deref(), Some("BB:BB:BB:FF:FF:FF"));
        assert_eq!(wrapped.as_deref(), Some("BB:BB:BB:00:00:01"));
    }

    fn write_sample_avd_root(count: usize) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for i in 1..=count {
            let avd = dir.path().join(format!("avd_{i}.avd"));
            fs::create_dir_all(&avd).unwrap();
            fs::write(avd.join("netsim.ini"), format!("bluetooth.address = BB:BB:BB:00:00:0{i}\n"))
                .unwrap();
        }
        dir
    }

    #[test]
    fn test_read_all_bluetooth_addresses_respects_entry_cap() {
        let dir = write_sample_avd_root(4);
        assert_eq!(
            read_all_bluetooth_addresses_bounded(dir.path(), 2, &AtomicBool::new(false))
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn test_read_all_bluetooth_addresses_respects_cancel_flag() {
        let dir = write_sample_avd_root(4);
        assert!(
            read_all_bluetooth_addresses_bounded(dir.path(), 10, &AtomicBool::new(true))
                .unwrap()
                .is_empty()
        );
    }

    fn spawn_stalled_scan(
        notify: Option<std::sync::mpsc::Sender<()>>,
    ) -> (Arc<AtomicBool>, JoinHandle<Option<AvdMacContext>>) {
        let cancel = Arc::new(AtomicBool::new(false));
        let bg = Arc::clone(&cancel);
        let task = tokio::task::spawn_blocking(move || {
            while !bg.load(Ordering::Relaxed) {
                std::thread::yield_now();
            }
            if let Some(tx) = notify {
                let _ = tx.send(());
            }
            None
        });
        (cancel, task)
    }

    #[tokio::test]
    async fn test_await_scan_timeout_cancels_and_records_error_code() {
        let (table, _guard) = isolated_error_stats();
        let (cancel, stalled) = spawn_stalled_scan(None);
        assert_eq!(
            await_scan_with_timeout(stalled, &cancel, "a.avd", Duration::from_millis(20)).await,
            None
        );
        assert!(cancel.load(Ordering::Relaxed));
        assert_eq!(table.snapshot(), vec![(err::Code::MacResolveFailed as u32, 1)]);
    }

    #[tokio::test]
    async fn test_await_scan_drop_cancels_blocking_scan() {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (drop_cancel, stalled_drop) = spawn_stalled_scan(Some(done_tx));
        let pending =
            await_scan_with_timeout(stalled_drop, &drop_cancel, "a.avd", Duration::from_secs(60));
        tokio::select! {
            biased;
            _ = pending => {}
            () = std::future::ready(()) => {}
        }
        assert!(drop_cancel.load(Ordering::Relaxed));
        done_rx.recv_timeout(Duration::from_secs(1)).expect("dropped scan should cancel thread");
    }

    #[tokio::test]
    async fn test_persist_netsim_mac_writes_atomically_and_loads_avd_and_ini() {
        let dir = tempfile::tempdir().unwrap();
        let avd = dir.path().join("atomic.avd");
        fs::create_dir_all(&avd).unwrap();
        let ini = dir.path().join("atomic.ini");
        fs::write(&ini, format!("path={}\n", avd.display())).unwrap();

        persist_netsim_mac(avd.clone(), "aa-bb-cc-00-00-01".into()).await.unwrap();
        let expected = Some(AvdMacContext {
            avd_dir: fs::canonicalize(&avd).unwrap(),
            persisted_mac: Some("AA:BB:CC:00:00:01".into()),
            sibling_macs: HashSet::from(["AA:BB:CC:00:00:01".into()]),
        });
        assert_eq!(load_avd_mac_context(avd.to_str().unwrap()).await, expected);
        assert_eq!(load_avd_mac_context(ini.to_str().unwrap()).await, expected);
        assert!(
            fs::read_dir(&avd)
                .unwrap()
                .filter_map(Result::ok)
                .all(|e| !e.file_name().to_string_lossy().contains(".tmp."))
        );
    }

    #[tokio::test]
    async fn test_load_avd_mac_context_empty_path_returns_none() {
        let (table, _guard) = isolated_error_stats();
        assert_eq!(load_avd_mac_context("").await, None);
        assert!(table.snapshot().is_empty());
    }

    #[tokio::test]
    async fn test_load_avd_mac_context_missing_path_records_error_code() {
        let dir = tempfile::tempdir().unwrap();
        let (table, _guard) = isolated_error_stats();
        assert_eq!(
            load_avd_mac_context(dir.path().join("missing.ini").to_str().unwrap()).await,
            None
        );
        assert_eq!(table.snapshot(), vec![(err::Code::AvdConfigReadFailed as u32, 1)]);
    }

    #[tokio::test]
    async fn test_persist_netsim_mac_missing_dir_records_error_code() {
        let dir = tempfile::tempdir().unwrap();
        let (table, _guard) = isolated_error_stats();
        assert!(
            persist_netsim_mac(dir.path().join("no_avd"), "BB:BB:BB:00:00:55".into())
                .await
                .is_err()
        );
        assert_eq!(table.snapshot(), vec![(err::Code::MacPersistFailed as u32, 1)]);
    }

    #[tokio::test]
    async fn test_load_avd_mac_context_corrupt_ini_recovers_and_records_error_codes() {
        let (table, _guard) = isolated_error_stats();
        let corrupt_root = tempfile::tempdir().unwrap();
        let corrupt = corrupt_root.path().join("corrupt.avd");
        fs::create_dir_all(&corrupt).unwrap();
        fs::write(corrupt.join("netsim.ini"), "corrupt_entry\n").unwrap();
        assert_eq!(
            load_avd_mac_context(corrupt.to_str().unwrap()).await,
            Some(AvdMacContext {
                avd_dir: fs::canonicalize(&corrupt).unwrap(),
                persisted_mac: None,
                sibling_macs: HashSet::new(),
            })
        );
        assert_eq!(
            table.snapshot(),
            vec![
                (err::Code::NetsimIniReadFailed as u32, 1),
                (err::Code::AvdConfigReadFailed as u32, 1),
            ]
        );
    }

    #[test]
    fn test_allocator_disk_skips_siblings_filters_invalid_and_retries_persist() {
        let mut alloc = BluetoothMacAllocator::default();
        let tablet = PathBuf::from("Tablet.avd");
        let ctx = AvdMacContext {
            avd_dir: tablet.clone(),
            persisted_mac: Some("not-a-mac".into()),
            sibling_macs: HashSet::from(["bb-bb-bb-00-00-01".into(), "bogus".into()]),
        };
        let first = alloc.allocate("Tablet", "", &HashSet::new(), Some(&ctx)).unwrap();
        assert_eq!(first.address, "BB:BB:BB:00:00:02");
        assert_eq!(first.persist, Some(tablet));

        // Prior write not yet on disk: reconnect retries persist with the same MAC.
        let retry = alloc.allocate("Tablet", "", &HashSet::new(), Some(&ctx)).unwrap();
        assert_eq!(retry, first);

        // Once on disk, reconnect omits redundant persist.
        let saved = AvdMacContext { persisted_mac: Some(first.address.clone()), ..ctx };
        assert_eq!(
            alloc.allocate("Tablet", "", &HashSet::new(), Some(&saved)).unwrap(),
            MacAllocation::ephemeral(first.address)
        );
    }

    #[test]
    fn test_allocator_disk_prefers_updated_persisted_mac_over_cached_avd() {
        let mut alloc = BluetoothMacAllocator::default();
        let avd_dir = PathBuf::from("Phone.avd");
        let initial = AvdMacContext { avd_dir: avd_dir.clone(), ..Default::default() };
        let first = alloc.allocate("Phone", "", &HashSet::new(), Some(&initial)).unwrap();
        assert_eq!(first.persist, Some(avd_dir.clone()));

        let edited = AvdMacContext {
            avd_dir,
            persisted_mac: Some("AA:BB:CC:00:00:77".into()),
            sibling_macs: HashSet::new(),
        };
        let next = alloc.allocate("Phone", "", &HashSet::new(), Some(&edited)).unwrap();
        assert_eq!(next, MacAllocation::ephemeral("AA:BB:CC:00:00:77".into()));
    }

    #[test]
    fn test_allocator_persisted_avd_collision_returns_ephemeral_without_polluting_by_avd() {
        let (table, _guard) = isolated_error_stats();
        let mut alloc = BluetoothMacAllocator::default();
        let dir = PathBuf::from("colliding.avd");
        let claimed = "BB:BB:BB:00:10:01";
        let ctx = AvdMacContext {
            avd_dir: dir.clone(),
            persisted_mac: Some(claimed.into()),
            sibling_macs: HashSet::new(),
        };
        let active = HashSet::from([claimed.to_string()]);
        let hit = alloc.allocate("dev", "", &active, Some(&ctx)).unwrap();
        assert_ne!(hit.address, claimed);
        assert!(hit.persist.is_none());
        assert_eq!(table.snapshot(), vec![(err::Code::AvdMacCollision as u32, 1)]);
        assert!(!alloc.by_avd.contains_key(&dir));

        let unpersisted = AvdMacContext { avd_dir: dir.clone(), ..Default::default() };
        let reconnect = alloc.allocate("dev", "", &HashSet::new(), Some(&unpersisted)).unwrap();
        assert_ne!(reconnect.address, hit.address);
        assert_eq!(reconnect.persist, Some(dir));
    }

    #[test]
    fn test_allocator_explicit_avd_collision_returns_ephemeral_without_polluting_by_avd() {
        let (table, _guard) = isolated_error_stats();
        let mut alloc = BluetoothMacAllocator::default();
        let dir = PathBuf::from("colliding.avd");
        let claimed = "BB:BB:BB:00:10:01";
        let ctx = AvdMacContext {
            avd_dir: dir.clone(),
            persisted_mac: Some(claimed.into()),
            sibling_macs: HashSet::new(),
        };
        let active = HashSet::from([claimed.to_string()]);
        let hit = alloc.allocate("dev", claimed, &active, Some(&ctx)).unwrap();
        assert_ne!(hit.address, claimed);
        assert!(hit.persist.is_none());
        assert_eq!(table.snapshot(), vec![(err::Code::AvdMacCollision as u32, 1)]);
        assert!(!alloc.by_avd.contains_key(&dir));
    }

    #[test]
    fn test_allocator_explicit_inactive_mac_for_avd_persists_only_when_changed() {
        let dir = PathBuf::from("Pixel_9.avd");
        for (saved, provided, expected_mac, expected_persist) in [
            (Some("AA:BB:CC:00:10:01"), "aa-bb-cc-00-10-02", "AA:BB:CC:00:10:02", Some(&dir)),
            (Some("AA:BB:CC:00:10:01"), "aa-bb-cc-00-10-01", "AA:BB:CC:00:10:01", None),
            (None, "aa-bb-cc-00-10-03", "AA:BB:CC:00:10:03", Some(&dir)),
        ] {
            let mut alloc = BluetoothMacAllocator::default();
            let ctx = AvdMacContext {
                avd_dir: dir.clone(),
                persisted_mac: saved.map(str::to_string),
                sibling_macs: HashSet::new(),
            };
            let assigned = alloc.allocate("Pixel_9", provided, &HashSet::new(), Some(&ctx));
            assert_eq!(
                assigned,
                Some(MacAllocation {
                    address: expected_mac.to_string(),
                    persist: expected_persist.cloned(),
                })
            );
            assert_eq!(alloc.by_avd.get(&dir).map(String::as_str), Some(expected_mac));
        }
    }

    #[test]
    fn test_allocator_cloned_avd_collision_persists_new_mac() {
        let (table, _guard) = isolated_error_stats();
        let mut alloc = BluetoothMacAllocator::default();
        let shared_mac = "AA:BB:CC:00:20:01";
        let orig = AvdMacContext {
            avd_dir: PathBuf::from("Phone_orig.avd"),
            persisted_mac: Some(shared_mac.into()),
            sibling_macs: HashSet::from([shared_mac.into()]),
        };
        let cloned = AvdMacContext {
            avd_dir: PathBuf::from("Phone_clone.avd"),
            persisted_mac: Some(shared_mac.into()),
            sibling_macs: HashSet::from([shared_mac.into()]),
        };
        let first = alloc.allocate("Phone_orig", "", &HashSet::new(), Some(&orig)).unwrap();
        assert_eq!(first, MacAllocation::ephemeral(shared_mac.into()));

        let active = HashSet::from([shared_mac.to_string()]);
        let second = alloc.allocate("Phone_clone", "", &active, Some(&cloned)).unwrap();
        assert_ne!(second.address, shared_mac);
        assert_eq!(second.persist, Some(PathBuf::from("Phone_clone.avd")));
        assert_eq!(table.snapshot(), vec![(err::Code::AvdMacCollision as u32, 1)]);
    }

    #[test]
    fn test_allocator_unnamed_device_with_avd_persists_without_by_device_entry() {
        let mut alloc = BluetoothMacAllocator::default();
        let ctx = AvdMacContext { avd_dir: PathBuf::from("Ws.avd"), ..Default::default() };
        let assigned =
            alloc.allocate("websocket-device-127.0.0.1:45678", "", &HashSet::new(), Some(&ctx));
        let assigned = assigned.unwrap();
        assert_eq!(assigned.persist, Some(PathBuf::from("Ws.avd")));
        assert!(!alloc.by_device.contains_key("websocket-device-127.0.0.1:45678"));
    }

    #[tokio::test]
    async fn test_allocator_reverse_order_restart_preserves_macs() {
        let root = tempfile::tempdir().unwrap();
        let avd_a = root.path().join("Phone.avd");
        let avd_b = root.path().join("Watch.avd");
        let ini_b = root.path().join("Watch.ini");
        fs::create_dir_all(&avd_a).unwrap();
        fs::create_dir_all(&avd_b).unwrap();
        fs::write(&ini_b, format!("path={}\n", avd_b.display())).unwrap();
        let (path_a, path_b) = (avd_a.to_str().unwrap(), ini_b.to_str().unwrap());

        let mut a1 = BluetoothMacAllocator::default();
        let ctx_a1 = load_avd_mac_context(path_a).await;
        let alloc_a = a1.allocate("Phone", "", &HashSet::new(), ctx_a1.as_ref()).unwrap();
        let ctx_b1 = load_avd_mac_context(path_b).await;
        let alloc_b = a1
            .allocate("Watch", "", &HashSet::from([alloc_a.address.clone()]), ctx_b1.as_ref())
            .unwrap();
        assert_ne!(alloc_a.address, alloc_b.address);
        let dir_a = alloc_a.persist.unwrap();
        let dir_b = alloc_b.persist.unwrap();
        persist_netsim_mac(dir_a, alloc_a.address.clone()).await.unwrap();
        persist_netsim_mac(dir_b, alloc_b.address.clone()).await.unwrap();

        let mut a2 = BluetoothMacAllocator::default();
        let ctx_b2 = load_avd_mac_context(path_b).await;
        let re_b = a2.allocate("Watch", "", &HashSet::new(), ctx_b2.as_ref()).unwrap();
        let ctx_a2 = load_avd_mac_context(path_a).await;
        let re_a = a2
            .allocate("Phone", "", &HashSet::from([re_b.address.clone()]), ctx_a2.as_ref())
            .unwrap();
        assert_eq!((re_b.address, re_b.persist), (alloc_b.address, None));
        assert_eq!((re_a.address, re_a.persist), (alloc_a.address, None));
    }

    #[tokio::test]
    async fn test_load_avd_mac_context_canonicalizes_and_scans_separated_roots() {
        let root = tempfile::tempdir().unwrap();
        let ini_root = root.path().join("ini_root");
        let avd_root = root.path().join("avd_root");
        let watch_avd = avd_root.join("Watch.avd");
        let ini_sibling = ini_root.join("IniSibling.avd");
        let avd_sibling = avd_root.join("AvdSibling.avd");
        for dir in [&watch_avd, &ini_sibling, &avd_sibling] {
            fs::create_dir_all(dir).unwrap();
        }
        let ini_mac = "AA:BB:CC:00:01:01";
        let avd_mac = "AA:BB:CC:00:01:02";
        fs::write(ini_sibling.join("netsim.ini"), format!("bluetooth.address = {ini_mac}\n"))
            .unwrap();
        fs::write(avd_sibling.join("netsim.ini"), format!("bluetooth.address = {avd_mac}\n"))
            .unwrap();
        let watch_avd_noncanon = avd_root.join(".").join("..").join("avd_root").join("Watch.avd");
        fs::write(ini_root.join("Watch.ini"), format!("path={}\n", watch_avd_noncanon.display()))
            .unwrap();

        let non_canonical = ini_root.join(".").join("..").join("ini_root").join("Watch.ini");
        let ctx = load_avd_mac_context(non_canonical.to_str().unwrap()).await.unwrap();
        assert_eq!(ctx.avd_dir, fs::canonicalize(&watch_avd).unwrap());
        assert_eq!(ctx.sibling_macs, HashSet::from([ini_mac.to_string(), avd_mac.to_string()]));
    }

    #[test]
    fn test_scan_root_for_normalizes_bare_relative_and_skips_dot_segments() {
        assert_eq!(scan_root_for(Path::new("Phone.avd")), Some(fs::canonicalize(".").unwrap()));
        for dot_path in [".", "..", "sub/.."] {
            assert_eq!(scan_root_for(Path::new(dot_path)), None, "path={dot_path}");
        }
    }

    fn avd_ctx(name: &str, mac: &str) -> AvdMacContext {
        AvdMacContext {
            avd_dir: PathBuf::from(name),
            persisted_mac: Some(mac.to_string()),
            sibling_macs: HashSet::new(),
        }
    }

    fn setup_non_avd_collision() -> (BluetoothMacAllocator, String, AvdMacContext, String) {
        let mut alloc = BluetoothMacAllocator::default();
        let holder = alloc.allocate("cvd", "", &HashSet::new(), None).unwrap().address;
        let phone = avd_ctx("Phone.avd", &holder);
        let first =
            alloc.allocate("Phone", "", &HashSet::from([holder.clone()]), Some(&phone)).unwrap();
        assert_ne!(first.address, holder);
        assert!(first.persist.is_none());
        (alloc, holder, phone, first.address)
    }

    #[test]
    fn test_allocator_non_avd_holder_keeps_stable_fallback_and_reclaims() {
        let (table, _guard) = isolated_error_stats();
        let (mut alloc, holder, phone, first) = setup_non_avd_collision();
        let active_holder = HashSet::from([holder.clone()]);
        assert!(!alloc.by_avd.contains_key(&phone.avd_dir));
        assert_eq!(table.snapshot(), vec![(err::Code::AvdMacCollision as u32, 1)]);

        for _ in 0..2 {
            assert_eq!(
                alloc.allocate("Phone", "", &active_holder, Some(&phone)),
                Some(MacAllocation::ephemeral(first.clone()))
            );
        }
        assert_eq!(table.snapshot(), vec![(err::Code::AvdMacCollision as u32, 1)]);

        let reclaimed = alloc.allocate("Phone", "", &HashSet::new(), Some(&phone));
        assert_eq!(reclaimed, Some(MacAllocation::ephemeral(holder.clone())));
        assert_eq!(alloc.by_avd.get(&phone.avd_dir), Some(&holder));
        assert!(!alloc.avd_fallbacks.contains_key(&phone.avd_dir));
    }

    #[test]
    fn test_allocator_non_avd_holder_return_after_reclaim_keeps_stable_fallback() {
        let (mut alloc, holder, phone, _) = setup_non_avd_collision();
        let reclaimed = alloc.allocate("Phone", "", &HashSet::new(), Some(&phone)).unwrap();
        assert_eq!(reclaimed.address, holder);
        let returned = alloc.allocate("cvd", "", &HashSet::new(), None).unwrap();
        assert_eq!(returned.address, holder);

        let active_holder = HashSet::from([holder.clone()]);
        let fallback = alloc.allocate("Phone", "", &active_holder, Some(&phone)).unwrap();
        assert_ne!(fallback.address, holder);
        assert!(fallback.persist.is_none());
        assert_eq!(
            alloc.allocate("Phone", "", &active_holder, Some(&phone)),
            Some(MacAllocation::ephemeral(fallback.address))
        );
    }

    #[test]
    fn test_allocator_concurrent_avd_launch_preserves_cached_fallback() {
        let (mut alloc, holder, phone, first) = setup_non_avd_collision();
        let active_both = HashSet::from([holder.clone(), first.clone()]);
        let concurrent = alloc.allocate("Phone", "", &active_both, Some(&phone)).unwrap();
        assert!(!active_both.contains(&concurrent.address));
        assert!(concurrent.persist.is_none());

        assert_eq!(
            alloc.allocate("Phone", "", &HashSet::from([holder]), Some(&phone)),
            Some(MacAllocation::ephemeral(first))
        );
    }

    #[test]
    fn test_allocator_evicts_avd_fallback_when_claimed_by_disk() {
        let (mut alloc, holder, phone, first) = setup_non_avd_collision();
        let watch = avd_ctx("Watch.avd", &first);
        let watch_active = HashSet::from([holder.clone(), first.clone()]);
        let watch_tmp = alloc.allocate("Watch", "", &watch_active, Some(&watch)).unwrap();
        assert_ne!(watch_tmp.address, first);
        assert!(watch_tmp.persist.is_none());

        let active_with_watch = HashSet::from([holder.clone(), watch_tmp.address]);
        let second = alloc.allocate("Phone", "", &active_with_watch, Some(&phone)).unwrap();
        assert!(!active_with_watch.contains(&second.address));
        assert_ne!(second.address, first);
        assert!(second.persist.is_none());
        assert_eq!(
            alloc.allocate("Phone", "", &active_with_watch, Some(&phone)),
            Some(MacAllocation::ephemeral(second.address.clone()))
        );
        assert_eq!(
            alloc.allocate("Watch", "", &HashSet::from([holder, second.address]), Some(&watch)),
            Some(MacAllocation::ephemeral(first))
        );
    }

    #[test]
    fn test_allocator_evicts_avd_fallback_when_claimed_by_named_device() {
        let (mut alloc, holder, phone, first) = setup_non_avd_collision();
        let active_holder = HashSet::from([holder.clone()]);
        assert_eq!(alloc.allocate("cvd2", &first, &active_holder, None).unwrap().address, first);

        let second = alloc.allocate("Phone", "", &active_holder, Some(&phone)).unwrap();
        assert_ne!(second.address, holder);
        assert_ne!(second.address, first);
        assert!(second.persist.is_none());
        assert_eq!(
            alloc.allocate("Phone", "", &active_holder, Some(&phone)),
            Some(MacAllocation::ephemeral(second.address))
        );
    }

    fn make_persist_fixture() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let disc = root.path().join("disc.avd");
        fs::create_dir_all(&disc).unwrap();
        fs::write(disc.join("netsim.ini"), "grpc.port=8554\n").unwrap();
        (root, disc)
    }

    #[tokio::test]
    async fn test_persist_netsim_mac_rejects_discovery_directory() {
        let (_root, disc) = make_persist_fixture();
        let mac = "AA:BB:CC:00:40:01".to_string();
        assert!(persist_netsim_mac_excluding(disc.clone(), mac, disc.clone()).await.is_err());
        assert_eq!(fs::read_to_string(disc.join("netsim.ini")).unwrap(), "grpc.port=8554\n");
    }

    #[tokio::test]
    async fn test_persist_netsim_mac_rejects_non_avd_directory() {
        let (root, disc) = make_persist_fixture();
        let plain = root.path().join("plain");
        fs::create_dir_all(&plain).unwrap();
        assert!(
            persist_netsim_mac_excluding(plain.clone(), "AA:BB:CC:00:40:01".into(), disc)
                .await
                .is_err()
        );
        assert!(!plain.join("netsim.ini").exists());
    }

    #[tokio::test]
    async fn test_persist_netsim_mac_allows_config_ini_overlay() {
        let (root, disc) = make_persist_fixture();
        let overlay = root.path().join("android-emu-ro1");
        fs::create_dir_all(&overlay).unwrap();
        fs::write(overlay.join("config.ini"), "avd.name=Phone\n").unwrap();
        persist_netsim_mac_excluding(overlay.clone(), "AA:BB:CC:00:40:01".into(), disc)
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(overlay.join("netsim.ini")).unwrap(),
            "bluetooth.address = AA:BB:CC:00:40:01\n"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_persist_netsim_mac_rejects_symlink_and_trailing_slash() {
        let (root, disc) = make_persist_fixture();
        let real_avd = root.path().join("real.avd");
        fs::create_dir_all(&real_avd).unwrap();
        let link = root.path().join("link.avd");
        std::os::unix::fs::symlink(&real_avd, &link).unwrap();
        let mac = "AA:BB:CC:00:40:01";
        assert!(
            persist_netsim_mac_excluding(link.clone(), mac.into(), disc.clone()).await.is_err()
        );
        assert!(persist_netsim_mac_excluding(link.join(""), mac.into(), disc).await.is_err());
        assert!(!real_avd.join("netsim.ini").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_persist_netsim_mac_rejects_symlinked_discovery_directory() {
        let (root, disc) = make_persist_fixture();
        let disc_link = root.path().join("disc_link");
        std::os::unix::fs::symlink(&disc, &disc_link).unwrap();
        let mac = "AA:BB:CC:00:40:01".to_string();
        assert!(persist_netsim_mac_excluding(disc.clone(), mac, disc_link).await.is_err());
        assert_eq!(fs::read_to_string(disc.join("netsim.ini")).unwrap(), "grpc.port=8554\n");
    }

    #[test]
    fn test_is_avd_directory_rejects_matching_discovery_directory() {
        let dir = tempfile::tempdir().unwrap();
        let discovery = dir.path().join("discovery.avd");
        fs::create_dir_all(&discovery).unwrap();
        fs::write(discovery.join("config.ini"), "hw.device.name=pixel\n").unwrap();
        let alias = dir
            .path()
            .join(".")
            .join("..")
            .join(dir.path().file_name().unwrap())
            .join("discovery.avd");
        assert!(!is_avd_directory_excluding(&discovery, &discovery));
        assert!(!is_avd_directory_excluding(&alias, &discovery));
    }

    #[test]
    fn test_is_avd_directory_accepts_non_avd_dir_with_config_ini() {
        let dir = tempfile::tempdir().unwrap();
        let overlay = dir.path().join("android-emu-ro123");
        fs::create_dir_all(&overlay).unwrap();
        fs::write(overlay.join("config.ini"), "hw.device.name=pixel\n").unwrap();
        let discovery = dir.path().join("discovery");
        fs::create_dir_all(&discovery).unwrap();
        assert!(is_avd_directory_excluding(&overlay, &discovery));
    }

    #[tokio::test]
    async fn test_persist_netsim_mac_allows_missing_discovery_directory() {
        let root = tempfile::tempdir().unwrap();
        let avd = root.path().join("Phone.avd");
        fs::create_dir_all(&avd).unwrap();
        let missing_disc = root.path().join("no_such_disc");
        assert!(is_avd_directory_excluding(&avd, &missing_disc));
        persist_netsim_mac_excluding(avd.clone(), "AA:BB:CC:00:40:01".into(), missing_disc)
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(avd.join("netsim.ini")).unwrap(),
            "bluetooth.address = AA:BB:CC:00:40:01\n"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_persist_netsim_mac_rejects_discovery_symlink_loop() {
        let root = tempfile::tempdir().unwrap();
        let avd = root.path().join("Phone.avd");
        fs::create_dir_all(&avd).unwrap();
        let loop_a = root.path().join("loop_a");
        let loop_b = root.path().join("loop_b");
        std::os::unix::fs::symlink(&loop_b, &loop_a).unwrap();
        std::os::unix::fs::symlink(&loop_a, &loop_b).unwrap();
        assert!(!is_avd_directory_excluding(&avd, &loop_a));
        assert!(
            persist_netsim_mac_excluding(avd.clone(), "AA:BB:CC:00:40:01".into(), loop_a)
                .await
                .is_err()
        );
        assert!(!avd.join("netsim.ini").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_persist_netsim_mac_rejects_symlinked_config_ini() {
        let (root, disc) = make_persist_fixture();
        let target = root.path().join("target.ini");
        fs::write(&target, "avd.name=Phone\n").unwrap();
        let spoof = root.path().join("spoof");
        fs::create_dir_all(&spoof).unwrap();
        std::os::unix::fs::symlink(&target, spoof.join("config.ini")).unwrap();
        assert!(!is_avd_directory_excluding(&spoof, &disc));
        assert!(
            persist_netsim_mac_excluding(spoof.clone(), "AA:BB:CC:00:40:01".into(), disc)
                .await
                .is_err()
        );
        assert!(!spoof.join("netsim.ini").exists());
    }

    #[cfg(unix)]
    fn other_uid() -> nix::unistd::Uid {
        nix::unistd::Uid::from_raw(nix::unistd::geteuid().as_raw().wrapping_add(1))
    }

    #[cfg(unix)]
    #[test]
    fn test_is_avd_directory_rejects_world_writable_directory() {
        use std::os::unix::fs::PermissionsExt as _;

        let (root, disc) = make_persist_fixture();
        let avd = root.path().join("World.avd");
        fs::create_dir_all(&avd).unwrap();
        fs::set_permissions(&avd, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(!is_avd_directory_excluding(&avd, &disc));
    }

    #[cfg(unix)]
    #[test]
    fn test_is_avd_directory_accepts_group_writable_directory() {
        use std::os::unix::fs::PermissionsExt as _;

        let (root, disc) = make_persist_fixture();
        let avd = root.path().join("Group.avd");
        fs::create_dir_all(&avd).unwrap();
        fs::set_permissions(&avd, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(is_avd_directory_excluding(&avd, &disc));
    }

    #[cfg(unix)]
    fn set_world_writable(path: &Path) {
        use std::os::unix::fs::PermissionsExt as _;

        fs::set_permissions(path, fs::Permissions::from_mode(0o777)).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_persist_netsim_mac_rejects_world_writable_directory() {
        let (root, disc) = make_persist_fixture();
        let overlay = root.path().join("shared_overlay");
        fs::create_dir_all(&overlay).unwrap();
        fs::write(overlay.join("config.ini"), "avd.name=Phone\n").unwrap();
        set_world_writable(&overlay);
        let err = persist_netsim_mac_excluding(overlay.clone(), "AA:BB:CC:00:40:01".into(), disc)
            .await
            .unwrap_err();
        assert!(err.contains("world-writable"), "unexpected error: {err}");
        assert!(!overlay.join("netsim.ini").exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_is_avd_directory_rejects_directory_owned_by_other_uid() {
        let (root, disc) = make_persist_fixture();
        let avd = root.path().join("Foreign.avd");
        fs::create_dir_all(&avd).unwrap();
        assert!(!is_avd_directory_with_uid(&avd, &disc, other_uid));
    }

    #[cfg(unix)]
    #[test]
    fn test_write_netsim_ini_pinned_rejects_directory_owned_by_other_uid() {
        let (root, disc) = make_persist_fixture();
        let avd = root.path().join("Foreign.avd");
        fs::create_dir_all(&avd).unwrap();
        let cfg = NetsimConfig { bluetooth_address: Some("AA:BB:CC:00:40:01".into()) };
        let err = write_netsim_ini_pinned_for_uid(&avd, &disc, &cfg, other_uid).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(!avd.join("netsim.ini").exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_is_owned_regular_file_rejects_other_uid() {
        let root = tempfile::tempdir().unwrap();
        let config_ini = root.path().join("config.ini");
        fs::write(&config_ini, "avd.name=Phone\n").unwrap();
        let stat = nix::sys::stat::lstat(&config_ini).unwrap();
        assert!(is_owned_regular_file(&stat, nix::unistd::geteuid()));
        assert!(!is_owned_regular_file(&stat, other_uid()));
    }

    #[cfg(unix)]
    #[test]
    fn test_read_ini_file_bounded_rejects_fifo_without_blocking() {
        use nix::{fcntl::OFlag, sys::stat::Mode, unistd::mkfifo};

        let root = tempfile::tempdir().unwrap();
        let fifo = root.path().join("hang.ini");
        mkfifo(&fifo, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
        let fifo_bg = fifo.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(read_ini_file_bounded(&fifo_bg).map_err(|e| e.to_string()));
        });
        let result = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(res) => res,
            Err(err) => {
                // Unblock a reader stuck in open(O_RDONLY) on regression.
                let _ = nix::fcntl::open(&fifo, OFlag::O_WRONLY | OFlag::O_NONBLOCK, Mode::empty());
                let _ = handle.join();
                panic!("reading a FIFO should not block: {err}");
            }
        };
        let _ = handle.join();
        let err = result.unwrap_err();
        assert!(err.contains("not a regular file"), "unexpected error: {err}");
    }

    #[cfg(unix)]
    #[test]
    fn test_read_ini_file_bounded_rejects_symlink() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real.ini");
        fs::write(&real, "path=/tmp\n").unwrap();
        let link = root.path().join("link.ini");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let err = read_ini_file_bounded(&link).unwrap_err();
        let os_err = err.downcast_ref::<io::Error>().and_then(io::Error::raw_os_error);
        assert_eq!(os_err, Some(libc::ELOOP));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_load_avd_mac_context_rejects_symlinked_avd_dir() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("Real.avd");
        let link = root.path().join("Link.avd");
        fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(load_avd_mac_context(link.to_str().unwrap()).await.is_none());
        assert!(load_avd_mac_context(link.join("").to_str().unwrap()).await.is_none());
        assert!(load_avd_mac_context(link.join(".").to_str().unwrap()).await.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_load_avd_mac_context_rejects_ini_pointing_to_symlink() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("Real.avd");
        let link = root.path().join("Link.avd");
        fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let ini = root.path().join("Real.ini");
        fs::write(&ini, format!("path={}\n", link.display())).unwrap();
        assert!(load_avd_mac_context(ini.to_str().unwrap()).await.is_none());
        fs::write(&ini, format!("path={}/\n", link.display())).unwrap();
        assert!(load_avd_mac_context(ini.to_str().unwrap()).await.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn test_is_avd_directory_skips_uid_lookup_for_non_avd_paths() {
        use std::os::unix::fs::PermissionsExt as _;

        let (root, disc) = make_persist_fixture();
        let plain = root.path().join("not_an_avd");
        let world = root.path().join("World.avd");
        let real = root.path().join("Real.avd");
        let link = root.path().join("Link.avd");
        let spoof = root.path().join("spoof_config");
        let missing = root.path().join("Missing.avd");
        fs::create_dir_all(&plain).unwrap();
        fs::create_dir_all(&world).unwrap();
        fs::create_dir_all(&real).unwrap();
        fs::create_dir_all(&spoof).unwrap();
        fs::set_permissions(&world, fs::Permissions::from_mode(0o777)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let target = root.path().join("target.ini");
        fs::write(&target, "").unwrap();
        std::os::unix::fs::symlink(&target, spoof.join("config.ini")).unwrap();
        let cfg = NetsimConfig { bluetooth_address: Some("AA:BB:CC:00:40:01".into()) };
        for path in [&plain, &world, &disc, &link, &spoof, &missing] {
            let never = || panic!("uid lookup should not run for {}", path.display());
            assert!(
                !is_avd_directory_with_uid(path, &disc, never),
                "expected is_avd_directory_with_uid to reject {}",
                path.display()
            );
            assert!(
                write_netsim_ini_pinned_for_uid(path, &disc, &cfg, never).is_err(),
                "expected write_netsim_ini_pinned_for_uid to reject {}",
                path.display()
            );
        }
    }

    #[tokio::test]
    async fn test_run_blocking_with_semaphore_bounds_concurrency() {
        static SEM: Semaphore = Semaphore::const_new(1);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let first = tokio::spawn(run_blocking_with_semaphore(
            &SEM,
            "first.avd",
            Instant::now() + Duration::from_millis(100),
            move || {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                let _ = done_tx.send(());
                Some(1_u8)
            },
        ));
        tokio::time::timeout(Duration::from_secs(2), entered_rx).await.unwrap().unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), first).await.unwrap().unwrap(),
            None
        );
        assert_eq!(SEM.available_permits(), 0);
        let ran = Arc::new(AtomicBool::new(false));
        let ran_bg = Arc::clone(&ran);
        let second = tokio::time::timeout(
            Duration::from_secs(2),
            run_blocking_with_semaphore(
                &SEM,
                "second.avd",
                Instant::now() + Duration::from_millis(20),
                move || {
                    ran_bg.store(true, Ordering::SeqCst);
                    Some(2_u8)
                },
            ),
        )
        .await
        .unwrap();
        assert_eq!(second, None);
        assert!(!ran.load(Ordering::SeqCst));
        let _ = release_tx.send(());
        done_rx.recv_timeout(Duration::from_secs(1)).expect("blocking thread should exit");
        let third = run_blocking_with_semaphore(
            &SEM,
            "third.avd",
            Instant::now() + Duration::from_secs(1),
            || Some(3_u8),
        )
        .await;
        assert_eq!(third, Some(3_u8));
    }

    #[tokio::test]
    async fn test_run_blocking_with_semaphore_skips_spawn_when_deadline_expired() {
        static SEM: Semaphore = Semaphore::const_new(1);
        let ran = Arc::new(AtomicBool::new(false));
        let ran_bg = Arc::clone(&ran);
        let result = run_blocking_with_semaphore(&SEM, "expired.avd", Instant::now(), move || {
            ran_bg.store(true, Ordering::SeqCst);
            Some(1_u8)
        })
        .await;
        assert_eq!(result, None);
        assert!(SEM.try_acquire().is_ok());
        assert!(!ran.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn test_load_avd_mac_context_until_expired_deadline_records_error_code() {
        let (table, _guard) = isolated_error_stats();
        let root = tempfile::tempdir().unwrap();
        let avd = root.path().join("Pixel.avd");
        fs::create_dir_all(&avd).unwrap();
        let res = load_avd_mac_context_until(avd.to_str().unwrap(), Instant::now()).await;
        assert_eq!(res, None);
        assert_eq!(table.snapshot(), vec![(err::Code::MacResolveFailed as u32, 1)]);
    }

    #[cfg(unix)]
    #[test]
    fn test_is_trusted_avd_ini_rejects_world_writable_parent_without_uid_lookup() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        let shared = root.path().join("shared");
        fs::create_dir_all(&shared).unwrap();
        let evil_ini = shared.join("evil.ini");
        fs::write(&evil_ini, "path=/tmp/Real.avd\n").unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o777)).unwrap();
        let never = || panic!("uid lookup should not run for world-writable parent");
        assert!(!is_trusted_avd_ini_with_uid(&evil_ini, never));
    }

    #[cfg(unix)]
    #[test]
    fn test_is_trusted_avd_ini_accepts_group_writable_parent() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        let group = root.path().join("group");
        fs::create_dir_all(&group).unwrap();
        let ok_ini = group.join("ok.ini");
        fs::write(&ok_ini, "path=/tmp/Real.avd\n").unwrap();
        fs::set_permissions(&group, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(is_trusted_avd_ini_with_uid(&ok_ini, nix::unistd::geteuid));
    }

    #[cfg(unix)]
    #[test]
    fn test_is_trusted_avd_ini_rejects_other_uid() {
        let root = tempfile::tempdir().unwrap();
        let ini = root.path().join("Pixel.ini");
        fs::write(&ini, "path=/tmp/Real.avd\n").unwrap();
        assert!(!is_trusted_avd_ini_with_uid(&ini, other_uid));
    }

    #[cfg(unix)]
    #[test]
    fn test_is_trusted_avd_ini_rejects_symlink_without_uid_lookup() {
        let root = tempfile::tempdir().unwrap();
        let ini = root.path().join("Pixel.ini");
        let link = root.path().join("Link.ini");
        fs::write(&ini, "path=/tmp/Real.avd\n").unwrap();
        std::os::unix::fs::symlink(&ini, &link).unwrap();
        let never = || panic!("uid lookup should not run for symlinked ini");
        assert!(!is_trusted_avd_ini_with_uid(&link, never));
    }

    #[tokio::test]
    async fn test_load_avd_mac_context_rejects_non_avd_dir() {
        let root = tempfile::tempdir().unwrap();
        let plain = root.path().join("not_an_avd");
        fs::create_dir_all(&plain).unwrap();
        assert_eq!(load_avd_mac_context(plain.to_str().unwrap()).await, None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_load_avd_mac_context_rejects_world_writable_ini_parent() {
        let root = tempfile::tempdir().unwrap();
        let avd = root.path().join("Real.avd");
        let shared = root.path().join("shared");
        fs::create_dir_all(&avd).unwrap();
        fs::create_dir_all(&shared).unwrap();
        let evil_ini = shared.join("evil.ini");
        fs::write(&evil_ini, format!("path={}\n", avd.display())).unwrap();
        set_world_writable(&shared);
        assert_eq!(load_avd_mac_context(evil_ini.to_str().unwrap()).await, None);
    }
}
