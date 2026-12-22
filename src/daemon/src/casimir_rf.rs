// Copyright 2026 The Android Open Source Project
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

//! Temporary compatibility Unix domain socket listener bridging raw
//! length-prefixed Casimir `RfPacket` streams into the in-process NFC scene.

use std::{
    fs, io,
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
        net::SocketAddr,
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use nfc_actor::NfcClient;
use tokio::{
    net::{UnixListener, UnixStream},
    task::{JoinHandle, JoinSet},
};
use tracing::{debug, info, warn};

const SOCKET_MODE: u32 = 0o600;
const STAGING_DIR_MODE: u32 = 0o700;
const MAX_STAGING_DIR_ATTEMPTS: usize = 64;
// OS symlink traversal limits (`MAXSYMLINKS`).
#[cfg(target_os = "macos")]
const MAX_SYMLINK_HOPS: usize = 32;
#[cfg(not(target_os = "macos"))]
const MAX_SYMLINK_HOPS: usize = 40;
const MAX_CONCURRENT_CONNECTIONS: usize = nfc_actor::casimir::MAX_DEVICES;
// Matches `rootcanal-server`'s accept-error backoff (`Duration::from_millis(100)`).
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(100);
static STAGING_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn path_io_error(action: &str, path: &Path, error: &io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("failed to {action} Casimir RF socket {}: {error}", path.display()),
    )
}

fn socket_parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

fn warn_cleanup_error(res: io::Result<()>, path: &Path, what: &str) {
    if let Err(error) = res
        && error.kind() != io::ErrorKind::NotFound
    {
        warn!(%error, path = %path.display(), "Failed to remove {what}");
    }
}

fn resolve_socket_path(path: &Path) -> Option<PathBuf> {
    let mut cur = path.to_path_buf();
    for _ in 0..=MAX_SYMLINK_HOPS {
        if let Ok(canon) = fs::canonicalize(&cur) {
            return Some(canon);
        }
        let Ok(target) = fs::read_link(&cur) else {
            return Some(fs::canonicalize(socket_parent_dir(&cur)).ok()?.join(cur.file_name()?));
        };
        cur = if target.is_absolute() { target } else { socket_parent_dir(&cur).join(target) };
    }
    None
}

/// Returns whether two Unix socket paths resolve to the same entry (lexical,
/// `..`, relative/cwd, parent or leaf symlinks including dangling links, and
/// existing hard-link aliases).
pub fn paths_refer_to_same_socket(a: impl AsRef<Path>, b: impl AsRef<Path>) -> bool {
    let (a, b) = (a.as_ref(), b.as_ref());
    let same_inode = matches!(
        (fs::metadata(a), fs::metadata(b)),
        (Ok(ma), Ok(mb)) if (ma.dev(), ma.ino()) == (mb.dev(), mb.ino())
    );
    a == b
        || same_inode
        || resolve_socket_path(a).is_some_and(|ra| resolve_socket_path(b) == Some(ra))
}

fn inspect_existing_entry(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => Ok(true),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("refusing to remove non-socket entry at {}", path.display()),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(path_io_error("inspect", path, &error)),
    }
}

// Removes any pre-existing socket entry without probing; `netsim.ini.lock` is
// per-instance, so callers must pass a distinct path per instance and not
// share it with standalone Casimir.
fn remove_existing_socket(path: &Path) -> io::Result<()> {
    if !inspect_existing_entry(path)? {
        return Ok(());
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(path_io_error("remove existing", path, &error)),
    }
}

// Holds a private (`0700`) staging dir (`<parent>/.r<pid><seq>/s`, adding ~10B
// over `<parent>/`, so short filenames near `sun_path` limits need headroom)
// where the socket is bound at `0600` before `hard_link` publishes it.
struct StagingDirGuard {
    dir_path: PathBuf,
    socket_path: PathBuf,
}

impl StagingDirGuard {
    fn try_new(parent: &Path, target_path: &Path) -> io::Result<Self> {
        let pid = std::process::id() & 0xffff;
        let mut builder = fs::DirBuilder::new();
        builder.mode(STAGING_DIR_MODE);
        for _ in 0..MAX_STAGING_DIR_ATTEMPTS {
            let seq = STAGING_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir_path = parent.join(format!(".r{pid:04x}{seq:x}"));
            match builder.create(&dir_path) {
                Ok(()) => return Ok(Self { socket_path: dir_path.join("s"), dir_path }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(path_io_error("stage", target_path, &error)),
            }
        }
        Err(path_io_error("stage", target_path, &io::ErrorKind::AlreadyExists.into()))
    }
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        warn_cleanup_error(fs::remove_file(&self.socket_path), &self.socket_path, "staged socket");
        warn_cleanup_error(fs::remove_dir(&self.dir_path), &self.dir_path, "staging dir");
    }
}

#[derive(Debug)]
struct SocketFileGuard {
    path: PathBuf,
    identity: (u64, u64),
}

impl SocketFileGuard {
    fn matches_on_disk(&self) -> bool {
        fs::symlink_metadata(&self.path).is_ok_and(|metadata| {
            metadata.file_type().is_socket() && (metadata.dev(), metadata.ino()) == self.identity
        })
    }
}

impl Drop for SocketFileGuard {
    fn drop(&mut self) {
        if self.matches_on_disk() {
            warn_cleanup_error(fs::remove_file(&self.path), &self.path, "Casimir RF socket");
        }
    }
}

/// Bound Unix domain socket listener waiting to be spawned against an [`NfcClient`].
#[derive(Debug)]
pub struct CasimirRfListener {
    listener: UnixListener,
    guard: SocketFileGuard,
    owner_uid: u32,
}

impl CasimirRfListener {
    /// Binds a `0600` Unix socket via a `0700` staging dir and `hard_link`,
    /// replacing only a pre-existing socket entry without touching other types.
    pub fn try_new(path: PathBuf) -> io::Result<Self> {
        if path.as_os_str().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "empty Casimir RF socket path",
            ));
        }
        let p = path.as_path();
        let err = |action| move |error| path_io_error(action, p, &error);
        SocketAddr::from_pathname(&path).map_err(err("validate"))?;
        inspect_existing_entry(&path)?;
        let staging = StagingDirGuard::try_new(socket_parent_dir(&path), &path)?;
        let listener = UnixListener::bind(&staging.socket_path).map_err(err("bind"))?;
        fs::set_permissions(&staging.socket_path, fs::Permissions::from_mode(SOCKET_MODE))
            .map_err(err("set permissions on"))?;
        let metadata = fs::symlink_metadata(&staging.socket_path).map_err(err("stat"))?;
        let (identity, owner_uid) = ((metadata.dev(), metadata.ino()), metadata.uid());
        remove_existing_socket(&path)?;
        fs::hard_link(&staging.socket_path, &path).map_err(err("publish"))?;
        drop(staging);
        Ok(Self { listener, guard: SocketFileGuard { path, identity }, owner_uid })
    }

    /// Spawns the accept loop bridging same-UID peers to `nfc_client`.
    pub fn spawn(self, nfc_client: NfcClient) -> CasimirRfServer {
        self.spawn_with_cap(nfc_client, MAX_CONCURRENT_CONNECTIONS)
    }

    fn spawn_with_cap(self, nfc_client: NfcClient, max_connections: usize) -> CasimirRfServer {
        info!(path = %self.guard.path.display(), "Casimir RF compatibility socket listening");
        let task =
            tokio::spawn(Self::run(self.listener, nfc_client, self.owner_uid, max_connections));
        CasimirRfServer { task, _guard: self.guard }
    }

    async fn run(
        listener: UnixListener,
        nfc_client: NfcClient,
        owner_uid: u32,
        max_connections: usize,
    ) {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                Some(res) = connections.join_next(), if !connections.is_empty() => {
                    if let Err(error) = res
                        && !error.is_cancelled()
                    {
                        warn!(%error, "Casimir RF socket bridge task failed");
                    }
                }
                accept_result = listener.accept(), if connections.len() < max_connections => {
                    match accept_result {
                        Ok((stream, _addr)) => {
                            connections.spawn(Self::bridge_connection(
                                stream,
                                nfc_client.clone(),
                                owner_uid,
                            ));
                        }
                        Err(error) => {
                            warn!(%error, "Failed to accept Casimir RF socket connection");
                            tokio::time::sleep(ACCEPT_ERROR_BACKOFF).await;
                        }
                    }
                }
            }
        }
    }

    async fn bridge_connection(stream: UnixStream, nfc_client: NfcClient, owner_uid: u32) {
        match stream.peer_cred() {
            Ok(cred) if cred.uid() == owner_uid => {}
            Ok(cred) => {
                warn!(peer_uid = cred.uid(), owner_uid, "Rejecting Casimir RF peer UID");
                return;
            }
            Err(error) => {
                warn!(%error, "Failed to verify Casimir RF peer credentials");
                return;
            }
        }
        let (channel, device_id) = match nfc_client.create_control_channel().await {
            Ok(channel) => channel,
            Err(error) => {
                warn!(%error, "Failed to attach Casimir RF socket connection");
                return;
            }
        };
        debug!(device_id, "Accepted Casimir RF socket connection");
        let (mut socket_rx, mut socket_tx) = stream.into_split();
        let (mut channel_rx, mut channel_tx) = tokio::io::split(channel);
        // `NetsimScene` drops `DeviceConnection` on EOF or `handle_rf_bytes`
        // error, so stopping once either copy ends closes the peer socket.
        let result = tokio::select! {
            res = tokio::io::copy(&mut socket_rx, &mut channel_tx) => res,
            res = tokio::io::copy(&mut channel_rx, &mut socket_tx) => res,
        };
        match result {
            Ok(_) => debug!(device_id, "Casimir RF connection closed"),
            Err(error) => debug!(device_id, %error, "Casimir RF connection closed with error"),
        }
    }
}

/// Owns the running Casimir RF accept task and its bound socket path; dropping
/// aborts the accept and bridge tasks and unlinks the matching socket inode.
#[derive(Debug)]
pub struct CasimirRfServer {
    task: JoinHandle<()>,
    _guard: SocketFileGuard,
}

impl Drop for CasimirRfServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(any(test, feature = "testing"))]
#[allow(
    clippy::panic,
    clippy::unwrap_used,
    reason = "Test-only helpers; Bazel applies test_clippy_lint_config to daemon:testing"
)]
pub mod testing {
    use std::{path::Path, time::Duration};

    use nfc_actor::{RfReader, RfWriter, casimir::packets::rf};
    use tokio::{
        io::{ReadHalf, WriteHalf},
        net::UnixStream,
        time::timeout,
    };

    pub const BROADCAST_RECEIVER: u16 = u16::MAX;
    pub const IO_TIMEOUT: Duration = Duration::from_secs(5);
    const RF_HEADER_LEN: usize = 9;
    const RF_POWER_LEVEL_UNKNOWN: u8 = 0xFF;
    const SYNC_RETRY_INTERVAL: Duration = Duration::from_millis(20);
    pub const SYNC_SENDER: u16 = 0x1234;
    pub const SYNC_PAYLOAD: &[u8] = b"sync";

    #[derive(Debug, PartialEq, Eq)]
    pub struct RfFrame {
        pub sender: u16,
        pub receiver: u16,
        pub technology: u8,
        pub protocol: u8,
        pub packet_type: u8,
        pub bitrate: u8,
        pub power_level: u8,
        pub payload: Vec<u8>,
    }

    impl RfFrame {
        pub fn data(sender: u16, receiver: u16, payload: Vec<u8>) -> Self {
            Self {
                sender,
                receiver,
                technology: u8::from(rf::Technology::NfcA),
                protocol: u8::from(rf::Protocol::IsoDep),
                packet_type: u8::from(rf::RfPacketType::Data),
                bitrate: u8::from(rf::BitRate::BitRate106KbitS),
                power_level: RF_POWER_LEVEL_UNKNOWN,
                payload,
            }
        }

        #[cfg(test)]
        pub fn assert_rf_link_loss(&self, expected_sender: u16) {
            assert_eq!(self.packet_type, u8::from(rf::RfPacketType::DeactivateNotification));
            assert_eq!(self.sender, expected_sender);
            let expected = [
                u8::from(rf::DeactivateType::Discovery),
                u8::from(rf::DeactivateReason::RfLinkLoss),
            ];
            assert_eq!(self.payload, expected);
        }

        fn encode(&self) -> Vec<u8> {
            [
                self.sender.to_le_bytes().as_slice(),
                &self.receiver.to_le_bytes(),
                &[self.technology, self.protocol, self.packet_type, self.bitrate, self.power_level],
                &self.payload,
            ]
            .concat()
        }

        pub fn parse(bytes: &[u8]) -> Self {
            let Some((header, payload)) = bytes.split_first_chunk::<RF_HEADER_LEN>() else {
                panic!("RF frame shorter than {RF_HEADER_LEN}-byte header: {bytes:?}");
            };
            let &[s0, s1, r0, r1, technology, protocol, packet_type, bitrate, power_level] = header;
            Self {
                sender: u16::from_le_bytes([s0, s1]),
                receiver: u16::from_le_bytes([r0, r1]),
                technology,
                protocol,
                packet_type,
                bitrate,
                power_level,
                payload: payload.to_vec(),
            }
        }
    }

    pub struct RfPeer {
        reader: RfReader<ReadHalf<UnixStream>>,
        writer: RfWriter<WriteHalf<UnixStream>>,
    }

    impl RfPeer {
        pub async fn connect(path: &Path) -> Self {
            let (reader, writer) = tokio::io::split(UnixStream::connect(path).await.unwrap());
            Self { reader: RfReader::new(reader), writer: RfWriter::new(writer) }
        }

        pub async fn send(&mut self, frame: &RfFrame) {
            timeout(IO_TIMEOUT, self.writer.write(&frame.encode())).await.unwrap().unwrap();
        }

        #[cfg(test)]
        pub async fn send_raw(&mut self, bytes: &[u8]) {
            timeout(IO_TIMEOUT, self.writer.write(bytes)).await.unwrap().unwrap();
        }

        #[cfg(test)]
        pub async fn recv(&mut self) -> RfFrame {
            RfFrame::parse(&timeout(IO_TIMEOUT, self.reader.read()).await.unwrap().unwrap())
        }

        pub async fn recv_non_sync(&mut self) -> RfFrame {
            timeout(IO_TIMEOUT, async {
                loop {
                    let frame = RfFrame::parse(&self.reader.read().await.unwrap());
                    if frame.packet_type != u8::from(rf::RfPacketType::Data)
                        || frame.payload != SYNC_PAYLOAD
                    {
                        return frame;
                    }
                }
            })
            .await
            .unwrap()
        }

        #[cfg(test)]
        pub async fn recv_eof(&mut self) {
            let err = timeout(IO_TIMEOUT, self.reader.read()).await.unwrap().unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof, "expected EOF, got {err:?}");
        }

        /// Waits until `self` and `receiver` attach to Casimir, returning `self`'s ID.
        /// Keeps `RfReader::read` pinned across retries so it never cancels mid-frame.
        pub async fn wait_until_attached(&mut self, receiver: &mut Self) -> u16 {
            let sync = RfFrame::data(SYNC_SENDER, BROADCAST_RECEIVER, SYNC_PAYLOAD.to_vec());
            self.send(&sync).await;
            let mut read_fut = std::pin::pin!(receiver.reader.read());
            timeout(IO_TIMEOUT, async {
                loop {
                    tokio::select! {
                        res = &mut read_fut => {
                            let frame = RfFrame::parse(&res.unwrap());
                            assert_eq!(frame.payload, SYNC_PAYLOAD);
                            return frame.sender;
                        }
                        () = tokio::time::sleep(SYNC_RETRY_INTERVAL) => self.send(&sync).await,
                    }
                }
            })
            .await
            .expect("peers did not attach to Casimir scene in time")
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs::File,
        os::unix::{fs::symlink, net::UnixListener as StdUnixListener},
    };

    use nfc_actor::{NfcActor, RfReader, casimir::packets::rf};
    use tokio::{io::DuplexStream, time::timeout};

    use super::{testing::*, *};

    // Larger than `NfcActor`'s 1024-byte `tokio::io::duplex` buffer.
    const LARGE_PAYLOAD_LEN: usize = 2048;

    struct ControlObserver {
        id: u16,
        reader: RfReader<DuplexStream>,
    }

    impl ControlObserver {
        async fn recv(&mut self) -> RfFrame {
            RfFrame::parse(&timeout(IO_TIMEOUT, self.reader.read()).await.unwrap().unwrap())
        }

        async fn wait_for_peer(&mut self, peer: &mut RfPeer) -> u16 {
            peer.send(&RfFrame::data(SYNC_SENDER, self.id, SYNC_PAYLOAD.to_vec())).await;
            let frame = self.recv().await;
            assert_eq!((frame.receiver, frame.payload.as_slice()), (self.id, SYNC_PAYLOAD));
            frame.sender
        }
    }

    struct TestServer {
        _dir: tempfile::TempDir,
        path: PathBuf,
        nfc_client: NfcClient,
        server: Option<CasimirRfServer>,
        actor_task: JoinHandle<()>,
    }

    impl TestServer {
        fn start() -> Self {
            Self::start_with(MAX_CONCURRENT_CONNECTIONS, |_| {})
        }

        fn start_with(max_conns: usize, configure: impl FnOnce(&mut CasimirRfListener)) -> Self {
            let dir = short_temp_dir("rf.sock");
            let path = dir.path().join("rf.sock");
            let (_device_runner, device_client) = device_actor::new();
            let (nfc_runner, nfc_client) = nfc_actor::new();
            let actor_task = tokio::spawn(
                nfc_runner.run(NfcActor::new(device_client, nfc_client.stats.clone())),
            );
            let mut listener = CasimirRfListener::try_new(path.clone()).unwrap();
            configure(&mut listener);
            let server = if max_conns == MAX_CONCURRENT_CONNECTIONS {
                listener.spawn(nfc_client.clone())
            } else {
                listener.spawn_with_cap(nfc_client.clone(), max_conns)
            };
            Self { _dir: dir, path, nfc_client, server: Some(server), actor_task }
        }

        async fn attach_observer(&self) -> ControlObserver {
            let (stream, id) = self.nfc_client.create_control_channel().await.unwrap();
            ControlObserver { id, reader: RfReader::new(stream) }
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            drop(self.server.take());
            self.actor_task.abort();
        }
    }

    // Leaves headroom below macOS (104-byte) and Linux (108-byte) `sun_path` limits.
    fn short_temp_dir(suffix: &str) -> tempfile::TempDir {
        let fits = |d: &tempfile::TempDir| {
            [suffix, ".rffff000/s"].iter().all(|s| d.path().join(s).as_os_str().len() < 100)
        };
        let make = |p| tempfile::Builder::new().prefix("crf_").tempdir_in(p);
        make(std::env::temp_dir().as_path())
            .ok()
            .filter(fits)
            .unwrap_or_else(|| make(Path::new("/tmp")).unwrap())
    }

    #[tokio::test]
    async fn test_try_new_rejects_invalid_and_non_socket_paths() {
        let dir = short_temp_dir("missing/rf.sock");
        let regular_file = dir.path().join("regular");
        fs::write(&regular_file, b"keep").unwrap();
        let subdir = dir.path().join("subdir");
        fs::create_dir(&subdir).unwrap();
        let target_sock = dir.path().join("target.sock");
        let _target_listener = StdUnixListener::bind(&target_sock).unwrap();
        let file_link = dir.path().join("link_to_file");
        let sock_link = dir.path().join("link_to_sock");
        let dangling_link = dir.path().join("dangling_link");
        symlink(&regular_file, &file_link).unwrap();
        symlink(&target_sock, &sock_link).unwrap();
        symlink(dir.path().join("nonexistent.sock"), &dangling_link).unwrap();

        let cases = [
            ("empty path", PathBuf::new(), io::ErrorKind::InvalidInput),
            ("over sun_path", dir.path().join("a".repeat(110)), io::ErrorKind::InvalidInput),
            ("missing parent", dir.path().join("missing").join("rf.sock"), io::ErrorKind::NotFound),
            ("regular file", regular_file.clone(), io::ErrorKind::AlreadyExists),
            ("directory", subdir.clone(), io::ErrorKind::AlreadyExists),
            ("symlink to file", file_link.clone(), io::ErrorKind::AlreadyExists),
            ("symlink to socket", sock_link.clone(), io::ErrorKind::AlreadyExists),
            ("dangling symlink", dangling_link.clone(), io::ErrorKind::AlreadyExists),
        ];
        for (label, path, kind) in cases {
            assert_eq!(CasimirRfListener::try_new(path).expect_err(label).kind(), kind, "{label}");
        }
        assert_eq!(fs::read(&regular_file).unwrap(), b"keep");
        assert!(subdir.is_dir());
        assert!(fs::symlink_metadata(&target_sock).unwrap().file_type().is_socket());
        for link in [&file_link, &sock_link, &dangling_link] {
            assert!(fs::symlink_metadata(link).unwrap().file_type().is_symlink());
        }
    }

    #[test]
    fn test_staging_dir_guard_sets_mode_0700_and_cleans_up_on_drop() {
        let dir = short_temp_dir("rf.sock");
        let staging = StagingDirGuard::try_new(dir.path(), &dir.path().join("rf.sock")).unwrap();
        let _listener = StdUnixListener::bind(&staging.socket_path).unwrap();
        let staged_dir = staging.dir_path.clone();
        assert_eq!(fs::symlink_metadata(&staged_dir).unwrap().permissions().mode() & 0o777, 0o700);
        drop(staging);
        assert_eq!(fs::symlink_metadata(&staged_dir).unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn test_try_new_replaces_stale_socket_and_sets_mode_0600() {
        let dir = short_temp_dir("rf.sock");
        let path = dir.path().join("rf.sock");
        drop(StdUnixListener::bind(&path).unwrap());
        assert_eq!(
            UnixStream::connect(&path).await.unwrap_err().kind(),
            io::ErrorKind::ConnectionRefused
        );

        let _listener = CasimirRfListener::try_new(path.clone()).unwrap();
        let metadata = fs::symlink_metadata(&path).unwrap();
        assert!(metadata.file_type().is_socket());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        let entries: Vec<_> =
            fs::read_dir(dir.path()).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(entries, vec![std::ffi::OsStr::new("rf.sock")]);
        let _connected = UnixStream::connect(&path).await.unwrap();
    }

    #[tokio::test]
    async fn test_drop_unspawned_listener_removes_socket() {
        let dir = short_temp_dir("rf.sock");
        let path = dir.path().join("rf.sock");
        drop(CasimirRfListener::try_new(path.clone()).unwrap());
        assert_eq!(fs::symlink_metadata(&path).unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn test_drop_listener_preserves_replaced_socket() {
        let dir = short_temp_dir("rf.sock");
        let path = dir.path().join("rf.sock");
        let listener = CasimirRfListener::try_new(path.clone()).unwrap();
        fs::remove_file(&path).unwrap();
        let _replacement_socket = StdUnixListener::bind(&path).unwrap();
        let replacement_ino = fs::symlink_metadata(&path).unwrap().ino();
        drop(listener);
        let after = fs::symlink_metadata(&path).unwrap();
        assert_eq!((after.file_type().is_socket(), after.ino()), (true, replacement_ino));
    }

    #[test]
    fn test_drop_guard_preserves_regular_file_with_matching_inode() {
        let dir = short_temp_dir("regular");
        let path = dir.path().join("regular");
        File::create(&path).unwrap();
        let before = fs::symlink_metadata(&path).unwrap();
        drop(SocketFileGuard { path: path.clone(), identity: (before.dev(), before.ino()) });
        let after = fs::symlink_metadata(&path).unwrap();
        assert!(after.file_type().is_file());
        assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
    }

    #[tokio::test]
    async fn test_drop_server_removes_socket_and_closes_active_peer() {
        let mut env = TestServer::start();
        let mut observer = env.attach_observer().await;
        let mut active_peer = RfPeer::connect(&env.path).await;
        observer.wait_for_peer(&mut active_peer).await;
        drop(env.server.take());
        assert_eq!(fs::symlink_metadata(&env.path).unwrap_err().kind(), io::ErrorKind::NotFound);
        active_peer.recv_eof().await;
    }

    #[tokio::test]
    async fn test_bridge_forwards_rf_packets_and_large_payload() {
        let env = TestServer::start();
        let mut observer = env.attach_observer().await;
        let mut peer1 = RfPeer::connect(&env.path).await;
        let mut peer2 = RfPeer::connect(&env.path).await;
        observer.wait_for_peer(&mut peer2).await;

        let outbound = RfFrame {
            sender: 0x2468,
            receiver: BROADCAST_RECEIVER,
            technology: u8::from(rf::Technology::NfcB),
            protocol: u8::from(rf::Protocol::IsoDep),
            packet_type: u8::from(rf::RfPacketType::Data),
            bitrate: u8::from(rf::BitRate::BitRate424KbitS),
            power_level: 7,
            payload: b"hello".to_vec(),
        };
        peer1.send(&outbound).await;
        let received = peer2.recv().await;
        assert_ne!(received.sender, outbound.sender);
        assert_eq!(received, RfFrame { sender: received.sender, ..outbound });
        let peer1_id = received.sender;
        let large_payload: Vec<u8> = (0..LARGE_PAYLOAD_LEN).map(|i| (i % 251) as u8).collect();
        peer2.send(&RfFrame::data(0x5678, peer1_id, large_payload.clone())).await;
        // FIFO scene delivery also confirms `hello` was not echoed to `peer1`.
        let reply = peer1.recv().await;
        assert_ne!(reply.sender, 0x5678);
        assert_ne!(reply.sender, peer1_id);
        assert_eq!((reply.receiver, reply.payload), (peer1_id, large_payload));
    }

    #[tokio::test]
    async fn test_bridge_notifies_rf_link_loss_on_peer_disconnect() {
        let env = TestServer::start();
        let mut observer = env.attach_observer().await;
        let mut peer1 = RfPeer::connect(&env.path).await;
        let mut peer2 = RfPeer::connect(&env.path).await;
        let peer1_id = observer.wait_for_peer(&mut peer1).await;
        observer.wait_for_peer(&mut peer2).await;
        drop(peer1);
        peer2.recv().await.assert_rf_link_loss(peer1_id);
    }

    #[tokio::test]
    async fn test_bridge_isolates_malformed_frame_and_keeps_accepting() {
        let env = TestServer::start();
        let mut observer = env.attach_observer().await;
        let mut bad_peer = RfPeer::connect(&env.path).await;
        let mut peer2 = RfPeer::connect(&env.path).await;
        observer.wait_for_peer(&mut peer2).await;
        let bad_peer_id = observer.wait_for_peer(&mut bad_peer).await;
        // 1-byte frame (< 2-byte sender) with write half kept open forces scene teardown.
        bad_peer.send_raw(&[0xAA]).await;
        bad_peer.recv_eof().await;
        peer2.recv().await.assert_rf_link_loss(bad_peer_id);
        let mut peer3 = RfPeer::connect(&env.path).await;
        peer3.send(&RfFrame::data(0x9ABC, BROADCAST_RECEIVER, b"recovered".to_vec())).await;
        let recovered = peer2.recv().await;
        assert_eq!(recovered.payload, b"recovered");
        assert_ne!(recovered.sender, bad_peer_id);
    }

    #[tokio::test]
    async fn test_bridge_closes_connection_when_scene_is_full() {
        let env = TestServer::start();
        let mut held = Vec::with_capacity(nfc_actor::casimir::MAX_DEVICES);
        for _ in 0..nfc_actor::casimir::MAX_DEVICES {
            held.push(env.nfc_client.create_control_channel().await.unwrap());
        }
        for _ in 0..2 {
            RfPeer::connect(&env.path).await.recv_eof().await;
        }
    }

    #[tokio::test]
    async fn test_bridge_limits_concurrent_connections_and_reaps_closed() {
        let env = TestServer::start_with(1, |_| {});
        let mut observer = env.attach_observer().await;
        let mut peer1 = RfPeer::connect(&env.path).await;
        let peer1_id = observer.wait_for_peer(&mut peer1).await;

        let mut peer2 = RfPeer::connect(&env.path).await;
        peer2.send(&RfFrame::data(SYNC_SENDER, observer.id, b"queued".to_vec())).await;
        let first = {
            let mut obs_read = std::pin::pin!(observer.reader.read());
            assert!(timeout(Duration::from_millis(50), &mut obs_read).await.is_err());
            drop(peer1);
            RfFrame::parse(&timeout(IO_TIMEOUT, &mut obs_read).await.unwrap().unwrap())
        };
        let queued = if first.packet_type == u8::from(rf::RfPacketType::DeactivateNotification) {
            first.assert_rf_link_loss(peer1_id);
            observer.recv().await
        } else {
            first
        };
        assert_eq!(queued.receiver, observer.id);
        assert_eq!(queued.payload, b"queued");
        assert_ne!(queued.sender, peer1_id);
    }

    #[tokio::test]
    async fn test_bridge_rejects_connection_from_mismatched_uid() {
        let env = TestServer::start_with(MAX_CONCURRENT_CONNECTIONS, |l| l.owner_uid ^= 1);
        RfPeer::connect(&env.path).await.recv_eof().await;
    }

    #[test]
    fn test_paths_refer_to_same_socket_detects_aliases() {
        let (dir, link_parent) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let subdir = dir.path().join("sub");
        fs::create_dir(&subdir).unwrap();
        let dir_link = link_parent.path().join("dir_link");
        symlink(dir.path(), &dir_link).unwrap();
        let canonical = dir.path().join("rf.sock");
        assert!(paths_refer_to_same_socket(&canonical, dir.path().join("./rf.sock")));
        assert!(paths_refer_to_same_socket(&canonical, subdir.join("../rf.sock")));
        assert!(paths_refer_to_same_socket(&canonical, dir_link.join("rf.sock")));
        assert!(paths_refer_to_same_socket(&canonical, dir_link.join("sub/../rf.sock")));
        let cwd_sock = std::env::current_dir().unwrap().join("rf.sock");
        assert!(paths_refer_to_same_socket("rf.sock", &cwd_sock));
        assert!(!paths_refer_to_same_socket(&canonical, dir.path().join("grpc.sock")));
        let leaf_link = link_parent.path().join("leaf.sock");
        symlink(&canonical, &leaf_link).unwrap();
        assert!(paths_refer_to_same_socket(&canonical, &leaf_link));
        assert!(paths_refer_to_same_socket(&leaf_link, &canonical));
        let rel_dangling = subdir.join("rel_dangling.sock");
        symlink("../rf.sock", &rel_dangling).unwrap();
        assert!(paths_refer_to_same_socket(&canonical, &rel_dangling));
        let mut hop = canonical.clone();
        let expected_hops = if cfg!(target_os = "macos") { 32 } else { 40 };
        for i in 0..expected_hops {
            let next = link_parent.path().join(format!("hop{i}.sock"));
            symlink(&hop, &next).unwrap();
            hop = next;
        }
        assert!(paths_refer_to_same_socket(&canonical, &hop));
        let (cycle_a, cycle_b) = (link_parent.path().join("ca"), link_parent.path().join("cb"));
        symlink(&cycle_b, &cycle_a).unwrap();
        symlink(&cycle_a, &cycle_b).unwrap();
        assert!(!paths_refer_to_same_socket(&canonical, &cycle_a));
        assert!(!paths_refer_to_same_socket(&cycle_a, &cycle_b));
        File::create(&canonical).unwrap();
        assert!(paths_refer_to_same_socket(&canonical, &leaf_link));
        let hard_alias = dir.path().join("hard.sock");
        fs::hard_link(&canonical, &hard_alias).unwrap();
        assert!(paths_refer_to_same_socket(&canonical, &hard_alias));
    }
}
