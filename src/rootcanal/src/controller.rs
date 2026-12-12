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

//! This module defines the `Controller` struct, which represents a Bluetooth
//! controller.

/// A unique ID for the Controller
pub type Id = u32;

use std::{
    ffi::{c_int, c_void},
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use bytes::{BufMut, Bytes, BytesMut};
use parking_lot::Mutex;
use tracing::warn;

use crate::{
    error::{Error, Result},
    ffi,
    types::{Address, Phy},
};

/// Callbacks for the Bluetooth controller.
pub trait Callbacks: Send + Sync {
    /// Request from rootcanal to send an HCI packet to the host.
    fn send_hci(&self, source_id: Id, h4_packet: Bytes);

    /// Called when the controller is receiving a packet
    fn on_receive_ll(&self, sender_id: Id, packet: &[u8], phy: Phy, rssi: i32);

    /// Called when an invalid packet is received.
    fn invalid_packet_received(&self, source_id: Id, reason: c_int, message: &str, data: &[u8]);
}

/// Trait used by the controller to call the Bluetooth manager.
pub(crate) trait BtOps: Send + Sync {
    /// Controller received a LL packet from rootcanal that needs to be
    /// broadcasted
    fn broadcast_rootcanal_ll_packet(&self, send_id: Id, packet: &[u8], phy: Phy, tx_power: i32);

    /// Controller needs distance to another device by address
    fn estimate_distance(
        &self,
        source_id: u32,
        source_addr: &[u8; 6],
        destination_addr: &[u8; 6],
    ) -> u32;
}

// A wrapper around the raw C++ controller pointer and its owned callback context.
struct FfiController {
    inner: *mut c_void,
    context: *mut CallbackContext,
}

// SAFETY: `inner` is accessed only while holding `ControllerImpl::controller: Mutex`.
// `context` points to a `Weak<ControllerImpl>`, which is `Send + Sync`; synchronous C++
// callbacks borrow it via shared references, and exclusive reclamation via
// `Box::from_raw` happens once in `ControllerImpl::drop` after `ffi_controller_delete`.
unsafe impl Send for FfiController {}

/// The internal state of a Bluetooth controller.
pub(crate) struct ControllerImpl {
    controller: Mutex<FfiController>,
    id: Id,
    address: Address,
    pub(crate) callbacks: Box<dyn Callbacks>,
    bt_ops: Box<dyn BtOps>,
    hci_commands_in: AtomicU64,
    hci_events_out: AtomicU64,
    invalid_packets: AtomicU64,
    ll_packets_in: AtomicU64,
    ll_packets_out: AtomicU64,
    ll_packets_dropped: AtomicU64,
    ll_packets_in_ble: AtomicU64,
    ll_packets_in_classic: AtomicU64,
    ll_packets_out_ble: AtomicU64,
    ll_packets_out_classic: AtomicU64,
    ble_p2p_tx_count: AtomicU64,
    ble_p2p_rx_count: AtomicU64,
    classic_p2p_tx_count: AtomicU64,
    classic_p2p_rx_count: AtomicU64,
}

/// A Bluetooth controller.
pub(crate) type Controller = Arc<ControllerImpl>;

/// A collection of packet statistics.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// The number of HCI packets received from the host.
    pub hci_commands_in: u64,
    /// The number of HCI packets sent to the host.
    pub hci_events_out: u64,
    /// The number of invalid packets received.
    pub invalid_packets: u64,
    /// The number of link layer packets received from the peer.
    pub ll_packets_in: u64,
    /// The number of link layer packets sent to the peer.
    pub ll_packets_out: u64,
    /// The number of link layer packets dropped.
    pub ll_packets_dropped: u64,
    /// The number of BLE link layer packets received.
    pub ll_packets_in_ble: u64,
    /// The number of Classic link layer packets received.
    pub ll_packets_in_classic: u64,
    /// The number of BLE link layer packets sent.
    pub ll_packets_out_ble: u64,
    /// The number of Classic link layer packets sent.
    pub ll_packets_out_classic: u64,
    /// The number of payload-bearing BLE P2P packets sent over the air.
    pub ble_p2p_tx_count: u64,
    /// The number of payload-bearing BLE P2P packets received over the air.
    pub ble_p2p_rx_count: u64,
    /// The number of payload-bearing Classic P2P packets sent over the air.
    pub classic_p2p_tx_count: u64,
    /// The number of payload-bearing Classic P2P packets received over the air.
    pub classic_p2p_rx_count: u64,
}

// The context that is passed to the C++ code.
type CallbackContext = Weak<ControllerImpl>;

impl ControllerImpl {
    pub(crate) fn new(
        id: Id,
        address: Address,
        callbacks: Box<dyn Callbacks>,
        bt_ops: Box<dyn BtOps>,
        properties: Option<&[u8]>,
    ) -> Controller {
        crate::rootcanal::init_rootcanal_logging();
        Arc::new_cyclic(|weak| {
            // Create the context for the C++ side, using a Weak pointer to avoid cycles.
            let context = Box::new(weak.clone());
            let context_ptr = Box::into_raw(context);

            let (proto_ptr, proto_len) = match properties {
                Some(bytes) => (bytes.as_ptr(), bytes.len()),
                None => (std::ptr::null(), 0),
            };

            let hci_address = address.to_le_bytes();

            // Call the FFI to get the real controller pointer.
            // SAFETY: `hci_address` points to a valid 6-byte little-endian HCI
            // address (C++ RootCanal copies it synchronously into its LSB-first
            // address type). `FfiController` retains ownership of `context_ptr`
            // and reclaims it in `ControllerImpl::drop` only after
            // `ffi_controller_delete` destroys the C++ controller and its
            // captured lambdas.
            let controller_ptr = unsafe {
                ffi::ffi_controller_new(
                    hci_address.as_ptr(),
                    Some(send_hci_trampoline),
                    Some(send_ll_trampoline),
                    Some(invalid_packet_trampoline),
                    Some(ranging_estimator_trampoline),
                    context_ptr.cast::<c_void>(),
                    proto_ptr,
                    proto_len,
                )
            };

            ControllerImpl {
                controller: Mutex::new(FfiController {
                    inner: controller_ptr,
                    context: context_ptr,
                }),
                id,
                address,
                callbacks,
                bt_ops,
                hci_commands_in: AtomicU64::new(0),
                hci_events_out: AtomicU64::new(0),
                invalid_packets: AtomicU64::new(0),
                ll_packets_in: AtomicU64::new(0),
                ll_packets_out: AtomicU64::new(0),
                ll_packets_dropped: AtomicU64::new(0),
                ll_packets_in_ble: AtomicU64::new(0),
                ll_packets_in_classic: AtomicU64::new(0),
                ll_packets_out_ble: AtomicU64::new(0),
                ll_packets_out_classic: AtomicU64::new(0),
                ble_p2p_tx_count: AtomicU64::new(0),
                ble_p2p_rx_count: AtomicU64::new(0),
                classic_p2p_tx_count: AtomicU64::new(0),
                classic_p2p_rx_count: AtomicU64::new(0),
            }
        })
    }

    /// Receives an HCI packet from the host.
    pub(crate) fn receive_hci(&self, data: Bytes) {
        self.hci_commands_in.fetch_add(1, Ordering::Relaxed);
        let [first, payload @ ..] = data.as_ref() else {
            return;
        };
        let controller = self.controller.lock();
        let idc = c_int::from(*first);
        // SAFETY: The `controller.inner` pointer is guaranteed to be valid
        // as long as `self` exists. `payload` is a valid slice, and we provide its
        // length to ensure the C++ side does not read out of bounds.
        unsafe {
            ffi::ffi_controller_receive_hci(
                controller.inner,
                idc,
                payload.as_ptr(),
                payload.len() as ffi::size_t,
            );
        }
    }

    /// Receives a link layer packet from a peer.
    pub(crate) fn receive_ll(&self, data: &[u8], phy: Phy, rssi: i32) {
        self.ll_packets_in.fetch_add(1, Ordering::Relaxed);
        let is_p2p = netsim_packets::link_layer::fast_inspect_p2p_payload(data);
        if phy == Phy::LowEnergy {
            self.ll_packets_in_ble.fetch_add(1, Ordering::Relaxed);
            if is_p2p {
                self.ble_p2p_rx_count.fetch_add(1, Ordering::Relaxed);
            }
        } else {
            self.ll_packets_in_classic.fetch_add(1, Ordering::Relaxed);
            if is_p2p {
                self.classic_p2p_rx_count.fetch_add(1, Ordering::Relaxed);
            }
        }
        let controller = self.controller.lock();
        // SAFETY: The `controller.inner` pointer is guaranteed to be valid
        // as long as `self` exists. `data` is a valid slice, and we provide its
        // length to ensure the C++ side does not read out of bounds.
        unsafe {
            ffi::ffi_controller_receive_ll(
                controller.inner,
                data.as_ptr(),
                data.len() as ffi::size_t,
                phy as c_int,
                rssi,
            );
        }
    }

    /// Reconfigures the controller with new properties.
    pub(crate) fn set_properties(&self, properties: &[u8]) -> Result<()> {
        let controller = self.controller.lock();

        // Defensively handle empty slices to avoid passing dangling pointers to FFI
        let (ptr, len) = if properties.is_empty() {
            (std::ptr::null(), 0)
        } else {
            (properties.as_ptr(), properties.len())
        };

        // SAFETY: The `controller.inner` pointer is guaranteed to be valid.
        // `ptr` is either null (with len 0) or points to a valid slice of bytes.
        // The C++ function parses the properties synchronously and does not retain the
        // pointer.
        let success = unsafe {
            ffi::ffi_controller_set_properties(controller.inner, ptr, len as ffi::size_t)
        };
        if success { Ok(()) } else { Err(Error::SetPropertiesFailed) }
    }

    /// Advances the controller's state by one tick.
    pub(crate) fn tick(&self) {
        let controller = self.controller.lock();
        // SAFETY: The `controller.inner` pointer is guaranteed to be valid
        // as long as `self` exists, as its lifetime is tied to the `ControllerImpl`.
        unsafe { ffi::ffi_controller_tick(controller.inner) };
    }

    /// Returns true if the controller has a connection to the given address.
    pub(crate) fn has_le_connection(
        &self,
        source_addr: &[u8; 6],
        destination_addr: &[u8; 6],
    ) -> bool {
        let controller = self.controller.lock();
        // SAFETY: The `controller.inner` pointer is guaranteed to be valid
        // as long as `self` exists, as its lifetime is tied to the `ControllerImpl`.
        // The address slices are also guaranteed to be valid.
        unsafe {
            ffi::ffi_controller_has_le_connection(
                controller.inner,
                source_addr.as_ptr(),
                destination_addr.as_ptr(),
            )
        }
    }

    /// Returns the controller's address.
    pub(crate) fn get_address(&self) -> Address {
        self.address
    }

    /// Returns the controller's unique id.
    pub(crate) fn get_id(&self) -> Id {
        self.id
    }

    /// Returns the current packet statistics.
    pub(crate) fn get_stats(&self) -> Stats {
        Stats {
            hci_commands_in: self.hci_commands_in.load(Ordering::Relaxed),
            hci_events_out: self.hci_events_out.load(Ordering::Relaxed),
            invalid_packets: self.invalid_packets.load(Ordering::Relaxed),
            ll_packets_in: self.ll_packets_in.load(Ordering::Relaxed),
            ll_packets_out: self.ll_packets_out.load(Ordering::Relaxed),
            ll_packets_dropped: self.ll_packets_dropped.load(Ordering::Relaxed),
            ll_packets_in_ble: self.ll_packets_in_ble.load(Ordering::Relaxed),
            ll_packets_in_classic: self.ll_packets_in_classic.load(Ordering::Relaxed),
            ll_packets_out_ble: self.ll_packets_out_ble.load(Ordering::Relaxed),
            ll_packets_out_classic: self.ll_packets_out_classic.load(Ordering::Relaxed),
            ble_p2p_tx_count: self.ble_p2p_tx_count.load(Ordering::Relaxed),
            ble_p2p_rx_count: self.ble_p2p_rx_count.load(Ordering::Relaxed),
            classic_p2p_tx_count: self.classic_p2p_tx_count.load(Ordering::Relaxed),
            classic_p2p_rx_count: self.classic_p2p_rx_count.load(Ordering::Relaxed),
        }
    }

    /// Increments the number of link layer packets dropped.
    pub(crate) fn increment_ll_packets_dropped(&self) {
        self.ll_packets_dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Clears the packet statistics.
    pub(crate) fn clear_stats(&self) {
        self.hci_commands_in.store(0, Ordering::Relaxed);
        self.hci_events_out.store(0, Ordering::Relaxed);
        self.invalid_packets.store(0, Ordering::Relaxed);
        self.ll_packets_in.store(0, Ordering::Relaxed);
        self.ll_packets_out.store(0, Ordering::Relaxed);
        self.ll_packets_dropped.store(0, Ordering::Relaxed);
        self.ll_packets_in_ble.store(0, Ordering::Relaxed);
        self.ll_packets_in_classic.store(0, Ordering::Relaxed);
        self.ll_packets_out_ble.store(0, Ordering::Relaxed);
        self.ll_packets_out_classic.store(0, Ordering::Relaxed);
        self.ble_p2p_tx_count.store(0, Ordering::Relaxed);
        self.ble_p2p_rx_count.store(0, Ordering::Relaxed);
        self.classic_p2p_tx_count.store(0, Ordering::Relaxed);
        self.classic_p2p_rx_count.store(0, Ordering::Relaxed);
    }
}

impl Drop for ControllerImpl {
    fn drop(&mut self) {
        let controller = self.controller.get_mut();
        // SAFETY: `Drop` runs once when the last `Arc<ControllerImpl>` drops. Deleting the
        // C++ controller first ensures no C++ callback retains or reads `controller.context`
        // before `Box::from_raw` frees the `Weak<ControllerImpl>`.
        unsafe { ffi::ffi_controller_delete(controller.inner) };
        // SAFETY: `controller.context` came from `Box::into_raw` in `ControllerImpl::new`,
        // is reclaimed once here, and `ffi_controller_delete` has already destroyed the
        // C++ controller so no callbacks can access it afterwards.
        let context = unsafe { Box::from_raw(controller.context) };
        drop(context);
    }
}

/// Converts a non-null FFI cookie pointer into a shared [`CallbackContext`] reference.
///
/// # Safety
/// `cookie` must be non-null and point to a valid, properly aligned `CallbackContext`
/// that remains alive and unmutated for `'a`.
unsafe fn context_from_cookie<'a>(cookie: *mut c_void) -> &'a CallbackContext {
    // SAFETY: Caller guarantees `cookie` is non-null, aligned, and points to a live
    // `CallbackContext` for `'a` with no mutable aliases.
    unsafe { &*(cookie.cast::<CallbackContext>()) }
}

/// Converts a raw C++ byte pointer and length into a byte slice.
///
/// Treats `len == 0` as `&[]` even when `data` is null (as `std::vector::data()` on an
/// empty vector may return null), and returns `None` when `len > 0` with a null pointer
/// or `len > isize::MAX`.
///
/// # Safety
/// When `0 < len <= isize::MAX as usize` and `data` is non-null, `data` must point to a
/// single readable allocated object of at least `len` initialized bytes that is not mutated
/// for `'a`.
unsafe fn ffi_bytes<'a>(data: *const u8, len: ffi::size_t) -> Option<&'a [u8]> {
    if len == 0 {
        return Some(&[]);
    }
    if data.is_null() || isize::try_from(len).is_err() {
        return None;
    }
    // SAFETY: `len` is in `1..=isize::MAX as usize`, `data` is non-null, `u8` has alignment
    // 1, and caller guarantees `data` points to a single initialized, unmutated allocation of
    // `len` bytes for `'a`.
    Some(unsafe { std::slice::from_raw_parts(data, len) })
}

/// FFI callback invoked by C++ rootcanal to forward an HCI packet to the host.
///
/// # Safety
/// When non-null, `cookie` must point to a live `CallbackContext` for the duration of the
/// call. When `data` is non-null and `0 < data_len <= isize::MAX as usize`, `data` must
/// point to a single readable allocated object of at least `data_len` initialized bytes that
/// is not mutated for the duration of the call.
unsafe extern "C" fn send_hci_trampoline(
    cookie: *mut c_void,
    idc: c_int,
    data: *const u8,
    data_len: ffi::size_t,
) {
    if cookie.is_null() {
        return;
    }
    // SAFETY: `cookie` is non-null and caller guarantees it points to a valid
    // `CallbackContext` for the duration of this call.
    let Some(controller) = (unsafe { context_from_cookie(cookie) }).upgrade() else {
        return;
    };
    // SAFETY: Caller guarantees `data` points to a single initialized, unmutated allocation of
    // `data_len` readable bytes when `data` is non-null and `0 < data_len <= isize::MAX as usize`.
    let Some(data_slice) = (unsafe { ffi_bytes(data, data_len) }) else {
        warn!("dropping HCI event with invalid FFI buffer");
        return;
    };
    controller.hci_events_out.fetch_add(1, Ordering::Relaxed);
    let mut h4_buffer = BytesMut::with_capacity(data_slice.len() + 1);
    h4_buffer.put_u8(idc as u8);
    h4_buffer.extend_from_slice(data_slice);
    controller.callbacks.send_hci(controller.get_id(), h4_buffer.into());
}

/// FFI callback invoked by C++ rootcanal when an invalid packet is received.
///
/// # Safety
/// When non-null, `cookie` must point to a live `CallbackContext`, `message` when
/// non-null must point to a valid NUL-terminated C string, and `data` when non-null and
/// `0 < data_len <= isize::MAX as usize` must point to a single readable allocated object
/// of at least `data_len` initialized bytes that is not mutated for the duration of the
/// call.
unsafe extern "C" fn invalid_packet_trampoline(
    cookie: *mut c_void,
    reason: c_int,
    message: *const std::os::raw::c_char,
    data: *const u8,
    data_len: ffi::size_t,
) {
    warn!("invalid packet received");
    if cookie.is_null() {
        return;
    }
    // SAFETY: `cookie` is non-null and caller guarantees it points to a valid
    // `CallbackContext` for the duration of this call.
    let Some(controller) = (unsafe { context_from_cookie(cookie) }).upgrade() else {
        return;
    };
    // SAFETY: Caller guarantees `data` points to a single initialized, unmutated allocation of
    // `data_len` readable bytes when `data` is non-null and `0 < data_len <= isize::MAX as usize`.
    let Some(data_slice) = (unsafe { ffi_bytes(data, data_len) }) else {
        warn!("dropping invalid-packet notification with invalid FFI buffer");
        return;
    };
    controller.invalid_packets.fetch_add(1, Ordering::Relaxed);
    let message_str = if message.is_null() {
        ""
    } else {
        // SAFETY: `message` is non-null and caller guarantees a valid NUL-terminated C
        // string for the duration of this call.
        unsafe { std::ffi::CStr::from_ptr(message) }.to_str().unwrap_or("")
    };
    controller.callbacks.invalid_packet_received(
        controller.get_id(),
        reason,
        message_str,
        data_slice,
    );
}

/// FFI callback invoked by C++ rootcanal to broadcast a link-layer packet to peers.
///
/// # Safety
/// When non-null, `cookie` must point to a live `CallbackContext` for the duration of the
/// call. When `data` is non-null and `0 < data_len <= isize::MAX as usize`, `data` must
/// point to a single readable allocated object of at least `data_len` initialized bytes that
/// is not mutated for the duration of the call.
unsafe extern "C" fn send_ll_trampoline(
    cookie: *mut c_void,
    data: *const u8,
    data_len: ffi::size_t,
    phy: c_int,
    tx_power: c_int,
) {
    if cookie.is_null() {
        return;
    }
    // SAFETY: `cookie` is non-null and caller guarantees it points to a valid
    // `CallbackContext` for the duration of this call.
    let Some(controller) = (unsafe { context_from_cookie(cookie) }).upgrade() else {
        return;
    };
    let phy = match Phy::try_from(phy) {
        Ok(phy) => phy,
        Err(error) => {
            warn!(
                code = crate::err::Code::UnknownPhy as u32,
                %error,
                "Unknown PHY"
            );
            return;
        }
    };
    // SAFETY: Caller guarantees `data` points to a single initialized, unmutated allocation of
    // `data_len` readable bytes when `data` is non-null and `0 < data_len <= isize::MAX as usize`.
    let Some(data_slice) = (unsafe { ffi_bytes(data, data_len) }) else {
        warn!("dropping LL packet with invalid FFI buffer");
        return;
    };
    controller.ll_packets_out.fetch_add(1, Ordering::Relaxed);
    let is_p2p = netsim_packets::link_layer::fast_inspect_p2p_payload(data_slice);
    if phy == Phy::LowEnergy {
        controller.ll_packets_out_ble.fetch_add(1, Ordering::Relaxed);
        if is_p2p {
            controller.ble_p2p_tx_count.fetch_add(1, Ordering::Relaxed);
        }
    } else {
        controller.ll_packets_out_classic.fetch_add(1, Ordering::Relaxed);
        if is_p2p {
            controller.classic_p2p_tx_count.fetch_add(1, Ordering::Relaxed);
        }
    }
    // rootcanal request to send ll through bluetooth medium
    controller.bt_ops.broadcast_rootcanal_ll_packet(controller.get_id(), data_slice, phy, tx_power);
}

const FALLBACK_RANGING_DISTANCE: u32 = 100;

/// FFI callback invoked by C++ rootcanal to estimate distance between peers.
///
/// # Safety
/// For the duration of the call, when non-null: `cookie` must point to a live
/// `CallbackContext`, `source_addr` must point to a readable 6-byte Bluetooth address, and
/// `destination_addr` must point to a readable 6-byte Bluetooth address.
unsafe extern "C" fn ranging_estimator_trampoline(
    cookie: *mut c_void,
    source_addr: *const u8,
    destination_addr: *const u8,
) -> u32 {
    if cookie.is_null() || source_addr.is_null() || destination_addr.is_null() {
        return FALLBACK_RANGING_DISTANCE;
    }

    // SAFETY: `cookie` is non-null and caller guarantees it points to a valid
    // `CallbackContext` for the duration of this call.
    let Some(controller) = (unsafe { context_from_cookie(cookie) }).upgrade() else {
        return FALLBACK_RANGING_DISTANCE;
    };
    let source_id = controller.get_id();

    // SAFETY: `source_addr` is non-null and caller guarantees it points to a readable
    // 6-byte MAC address (`[u8; 6]` has alignment 1).
    let source = unsafe { &*(source_addr.cast::<[u8; 6]>()) };
    // SAFETY: `destination_addr` is non-null and caller guarantees it points to a readable
    // 6-byte MAC address (`[u8; 6]` has alignment 1).
    let destination = unsafe { &*(destination_addr.cast::<[u8; 6]>()) };

    controller.bt_ops.estimate_distance(source_id, source, destination)
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use pdl_runtime::Packet;

    use super::*;
    use crate::controller::Id as ControllerId;
    struct MockControllerCallbacks;
    impl Callbacks for MockControllerCallbacks {
        fn send_hci(&self, _source_id: Id, _data: Bytes) {}
        fn on_receive_ll(&self, _sender_id: Id, _packet: &[u8], _phy: Phy, _rssi: i32) {}
        fn invalid_packet_received(
            &self,
            _source_id: Id,
            _reason: c_int,
            _message: &str,
            _data: &[u8],
        ) {
        }
    }

    struct MockBtOps;
    impl BtOps for MockBtOps {
        fn broadcast_rootcanal_ll_packet(
            &self,
            _sender_id: ControllerId,
            _packet: &[u8],
            _phy: Phy,
            _tx_power: i32,
        ) {
        }

        fn estimate_distance(
            &self,
            _source_id: u32,
            _source_addr: &[u8; 6],
            _destination_addr: &[u8; 6],
        ) -> u32 {
            0
        }
    }

    #[test]
    fn test_controller_stats() {
        let address = Address::from_str("01:02:03:04:05:06").unwrap();
        let controller = ControllerImpl::new(
            1,
            address,
            Box::new(MockControllerCallbacks),
            Box::new(MockBtOps),
            None,
        );

        // Check initial stats.
        assert_eq!(controller.get_stats(), Stats::default());

        // Modify some stats.
        controller.hci_commands_in.fetch_add(1, Ordering::Relaxed);
        controller.ll_packets_out.fetch_add(5, Ordering::Relaxed);

        let stats = controller.get_stats();
        assert_eq!(stats.hci_commands_in, 1);
        assert_eq!(stats.ll_packets_out, 5);
        assert_eq!(stats.hci_events_out, 0);

        // Clear stats.
        controller.clear_stats();
        assert_eq!(controller.get_stats(), Stats::default());
    }

    #[test]
    fn test_receive_hci_increments_counter() {
        let address = Address::from_str("01:02:03:04:05:06").unwrap();
        let controller = ControllerImpl::new(
            1,
            address,
            Box::new(MockControllerCallbacks),
            Box::new(MockBtOps),
            None,
        );

        assert_eq!(controller.get_stats().hci_commands_in, 0);
        controller.receive_hci(Bytes::from_static(&[1, 1, 2, 3]));
        assert_eq!(controller.get_stats().hci_commands_in, 1);
    }

    #[test]
    fn test_receive_ll_increments_counter() {
        let address = Address::from_str("01:02:03:04:05:06").unwrap();
        let controller = ControllerImpl::new(
            1,
            address,
            Box::new(MockControllerCallbacks),
            Box::new(MockBtOps),
            None,
        );

        assert_eq!(controller.get_stats().ll_packets_in, 0);
        controller.receive_ll(&[1, 2, 3], Phy::LowEnergy, -80);
        assert_eq!(controller.get_stats().ll_packets_in, 1);
    }

    #[test]
    fn test_receive_ll_p2p_counter() {
        let address = Address::from_str("01:02:03:04:05:06").unwrap();
        let controller = ControllerImpl::new(
            1,
            address,
            Box::new(MockControllerCallbacks),
            Box::new(MockBtOps),
            None,
        );

        use netsim_packets::link_layer::{Acl, Address as LlAddress};

        let src = LlAddress::try_from(1).unwrap();
        let dest = LlAddress::try_from(2).unwrap();

        assert_eq!(controller.get_stats().ble_p2p_rx_count, 0);
        assert_eq!(controller.get_stats().classic_p2p_rx_count, 0);

        // Payload-bearing empty PDU (ACL empty)
        let acl_empty = Acl {
            source_address: src,
            destination_address: dest,
            packet_boundary_flag: 0,
            broadcast_flag: 0,
            data: vec![],
        };
        let mut acl_empty_bytes = Vec::new();
        acl_empty.encode(&mut acl_empty_bytes).unwrap();

        controller.receive_ll(&acl_empty_bytes, Phy::LowEnergy, -80);
        assert_eq!(controller.get_stats().ble_p2p_rx_count, 0);
        assert_eq!(controller.get_stats().classic_p2p_rx_count, 0);

        // Payload-bearing PDU (ACL payload) - BLE
        let acl_payload = Acl {
            source_address: src,
            destination_address: dest,
            packet_boundary_flag: 0,
            broadcast_flag: 0,
            data: vec![1, 2, 3],
        };
        let mut acl_payload_bytes = Vec::new();
        acl_payload.encode(&mut acl_payload_bytes).unwrap();

        controller.receive_ll(&acl_payload_bytes, Phy::LowEnergy, -80);
        assert_eq!(controller.get_stats().ble_p2p_rx_count, 1);
        assert_eq!(controller.get_stats().classic_p2p_rx_count, 0);

        // Payload-bearing PDU (ACL payload) - Classic
        controller.receive_ll(&acl_payload_bytes, Phy::BrEdr, -80);
        assert_eq!(controller.get_stats().ble_p2p_rx_count, 1);
        assert_eq!(controller.get_stats().classic_p2p_rx_count, 1);
    }

    const TEST_CONTROLLER_ID: Id = 1;
    const TEST_ADDRESS: &str = "01:02:03:04:05:06";
    const UNKNOWN_PHY_TYPE: c_int = 999;
    const DEFAULT_TX_POWER: c_int = 0;
    const INVALID_PACKET_REASON: c_int = 0;

    fn new_test_controller() -> Controller {
        let address = Address::from_str(TEST_ADDRESS).unwrap();
        ControllerImpl::new(
            TEST_CONTROLLER_ID,
            address,
            Box::new(MockControllerCallbacks),
            Box::new(MockBtOps),
            None,
        )
    }

    #[test]
    fn test_send_ll_trampoline_unknown_phy_records_error_stat() {
        let controller = new_test_controller();
        let mut weak = Arc::downgrade(&controller);

        let (stats, _guard) = common::util::netsim_logger::isolated_error_stats();
        // SAFETY: `weak` is live for this call; zero-length `data` requires no dereference.
        unsafe {
            send_ll_trampoline(
                (&raw mut weak).cast::<c_void>(),
                [].as_ptr(),
                0,
                UNKNOWN_PHY_TYPE,
                DEFAULT_TX_POWER,
            );
        }

        assert_eq!(stats.snapshot(), vec![(crate::err::Code::UnknownPhy as u32, 1)]);
    }

    #[test]
    fn test_invalid_packet_trampoline_records_no_error_stats() {
        let controller = new_test_controller();
        let mut weak = Arc::downgrade(&controller);

        let (stats, _guard) = common::util::netsim_logger::isolated_error_stats();
        // SAFETY: `weak` and `c"bad"` are live for this call; zero-length `data` is safe.
        unsafe {
            invalid_packet_trampoline(
                (&raw mut weak).cast::<c_void>(),
                INVALID_PACKET_REASON,
                c"bad".as_ptr(),
                [].as_ptr(),
                0,
            );
        }

        assert_eq!(stats.snapshot(), vec![]);
    }

    #[derive(Debug, PartialEq, Eq)]
    struct RecordedInvalidPacket {
        source_id: Id,
        reason: c_int,
        message: String,
        data: Vec<u8>,
    }

    #[derive(Default)]
    struct RecordedCallbacks {
        hci_packets: Mutex<Vec<(Id, Bytes)>>,
        invalid_packets: Mutex<Vec<RecordedInvalidPacket>>,
    }

    struct RecordingCallbacks {
        recorded: Arc<RecordedCallbacks>,
    }

    impl Callbacks for RecordingCallbacks {
        fn send_hci(&self, source_id: Id, h4_packet: Bytes) {
            self.recorded.hci_packets.lock().push((source_id, h4_packet));
        }

        fn on_receive_ll(&self, _sender_id: Id, _packet: &[u8], _phy: Phy, _rssi: i32) {}

        fn invalid_packet_received(
            &self,
            source_id: Id,
            reason: c_int,
            message: &str,
            data: &[u8],
        ) {
            self.recorded.invalid_packets.lock().push(RecordedInvalidPacket {
                source_id,
                reason,
                message: message.to_owned(),
                data: data.to_vec(),
            });
        }
    }

    #[derive(Debug, PartialEq)]
    struct RecordedLlBroadcast {
        send_id: ControllerId,
        packet: Vec<u8>,
        phy: Phy,
        tx_power: i32,
    }

    #[derive(Debug, PartialEq, Eq)]
    struct RecordedEstimateCall {
        source_id: u32,
        source_addr: [u8; 6],
        destination_addr: [u8; 6],
    }

    #[derive(Default)]
    struct RecordedBtOps {
        ll_broadcasts: Mutex<Vec<RecordedLlBroadcast>>,
        estimate_calls: Mutex<Vec<RecordedEstimateCall>>,
    }

    struct RecordingBtOps {
        recorded: Arc<RecordedBtOps>,
    }

    impl BtOps for RecordingBtOps {
        fn broadcast_rootcanal_ll_packet(
            &self,
            send_id: ControllerId,
            packet: &[u8],
            phy: Phy,
            tx_power: i32,
        ) {
            self.recorded.ll_broadcasts.lock().push(RecordedLlBroadcast {
                send_id,
                packet: packet.to_vec(),
                phy,
                tx_power,
            });
        }

        fn estimate_distance(
            &self,
            source_id: u32,
            source_addr: &[u8; 6],
            destination_addr: &[u8; 6],
        ) -> u32 {
            self.recorded.estimate_calls.lock().push(RecordedEstimateCall {
                source_id,
                source_addr: *source_addr,
                destination_addr: *destination_addr,
            });
            42
        }
    }

    fn new_recording_controller_with_address(
        address: &str,
    ) -> (Controller, Arc<RecordedCallbacks>, Arc<RecordedBtOps>) {
        let recorded_cbs = Arc::new(RecordedCallbacks::default());
        let recorded_ops = Arc::new(RecordedBtOps::default());
        let address = Address::from_str(address).unwrap();
        let controller = ControllerImpl::new(
            TEST_CONTROLLER_ID,
            address,
            Box::new(RecordingCallbacks { recorded: Arc::clone(&recorded_cbs) }),
            Box::new(RecordingBtOps { recorded: Arc::clone(&recorded_ops) }),
            None,
        );
        (controller, recorded_cbs, recorded_ops)
    }

    fn new_recording_controller() -> (Controller, Arc<RecordedCallbacks>, Arc<RecordedBtOps>) {
        new_recording_controller_with_address(TEST_ADDRESS)
    }

    const TEST_HCI_IDC_EVT: c_int = 0x04;
    const TEST_INVALID_REASON: c_int = 7;
    const TEST_TX_POWER: c_int = -12;
    const TEST_INVALID_NONZERO_LEN: usize = 4;
    const HCI_COMMAND_PACKET: u8 = 0x01;
    const HCI_EVENT_PACKET: u8 = 0x04;
    const HCI_COMMAND_COMPLETE_EVENT: u8 = 0x0E;
    const READ_BD_ADDR_OPCODE_LO: u8 = 0x09;
    const READ_BD_ADDR_OPCODE_HI: u8 = 0x10;
    const READ_BD_ADDR_PARAM_LEN: u8 = 0x0A;
    const HCI_NUM_COMMAND_PACKETS: u8 = 0x01;
    const HCI_STATUS_SUCCESS: u8 = 0x00;
    const ASYMMETRIC_TEST_ADDRESS: &str = "BB:AA:99:12:34:01";

    #[test]
    fn test_read_bd_addr_returns_hci_le_wire_order() {
        let (controller, recorded_cbs, _ops) =
            new_recording_controller_with_address(ASYMMETRIC_TEST_ADDRESS);

        controller.receive_hci(Bytes::from_static(&[
            HCI_COMMAND_PACKET,
            READ_BD_ADDR_OPCODE_LO,
            READ_BD_ADDR_OPCODE_HI,
            0x00,
        ]));

        // Bluetooth Core Spec HCI Read_BD_ADDR returns BD_ADDR LSB-first.
        const EXPECTED_EVENT: [u8; 13] = [
            HCI_EVENT_PACKET,
            HCI_COMMAND_COMPLETE_EVENT,
            READ_BD_ADDR_PARAM_LEN,
            HCI_NUM_COMMAND_PACKETS,
            READ_BD_ADDR_OPCODE_LO,
            READ_BD_ADDR_OPCODE_HI,
            HCI_STATUS_SUCCESS,
            0x01,
            0x34,
            0x12,
            0x99,
            0xAA,
            0xBB,
        ];
        assert_eq!(
            *recorded_cbs.hci_packets.lock(),
            vec![(TEST_CONTROLLER_ID, Bytes::from_static(&EXPECTED_EVENT))]
        );
    }

    #[test]
    fn test_ffi_bytes_rejects_len_above_isize_max() {
        // SAFETY: `len` is outside `0 < len <= isize::MAX as usize`, so `ffi_bytes` returns
        // `None` before dereferencing `data`.
        let slice = unsafe {
            ffi_bytes(std::ptr::NonNull::<u8>::dangling().as_ptr(), isize::MAX as usize + 1)
        };
        assert!(slice.is_none());
    }

    #[test]
    fn test_send_hci_trampoline_null_cookie_ignores_packet() {
        let payload = [0x01u8, 0x02];
        // SAFETY: Null cookie is explicitly guarded before dereferencing.
        unsafe {
            send_hci_trampoline(
                std::ptr::null_mut(),
                TEST_HCI_IDC_EVT,
                payload.as_ptr(),
                payload.len(),
            );
        }
    }

    #[test]
    fn test_send_hci_trampoline_dropped_controller_ignores_packet() {
        let (controller, cbs, _ops) = new_recording_controller();
        let weak = Arc::downgrade(&controller);
        drop(controller);
        let payload = [0x01u8, 0x02];
        // SAFETY: `weak` is a live `Weak<ControllerImpl>` whose strong count is 0.
        unsafe {
            send_hci_trampoline(
                (&raw const weak).cast::<c_void>().cast_mut(),
                TEST_HCI_IDC_EVT,
                payload.as_ptr(),
                payload.len(),
            );
        }
        assert!(cbs.hci_packets.lock().is_empty());
    }

    #[test]
    fn test_send_hci_trampoline_null_data_zero_len_forwards_idc_only() {
        let (controller, cbs, _ops) = new_recording_controller();
        let weak = Arc::downgrade(&controller);
        // SAFETY: `weak` is live for this call; null `data` with `len == 0` yields `&[]`.
        unsafe {
            send_hci_trampoline(
                (&raw const weak).cast::<c_void>().cast_mut(),
                TEST_HCI_IDC_EVT,
                std::ptr::null(),
                0,
            );
        }
        assert_eq!(controller.get_stats().hci_events_out, 1);
        assert_eq!(
            *cbs.hci_packets.lock(),
            vec![(TEST_CONTROLLER_ID, Bytes::from_static(&[0x04]))]
        );
    }

    #[test]
    fn test_send_hci_trampoline_null_data_nonzero_len_drops_packet() {
        let (controller, cbs, _ops) = new_recording_controller();
        let weak = Arc::downgrade(&controller);
        // SAFETY: `weak` is live; null `data` with non-zero length is rejected before reading.
        unsafe {
            send_hci_trampoline(
                (&raw const weak).cast::<c_void>().cast_mut(),
                TEST_HCI_IDC_EVT,
                std::ptr::null(),
                TEST_INVALID_NONZERO_LEN,
            );
        }
        assert_eq!(controller.get_stats().hci_events_out, 0);
        assert!(cbs.hci_packets.lock().is_empty());
    }

    #[test]
    fn test_send_hci_trampoline_valid_payload_prepends_idc() {
        let (controller, cbs, _ops) = new_recording_controller();
        let weak = Arc::downgrade(&controller);
        let payload = [0x0eu8, 0x04, 0x01, 0x03];
        // SAFETY: `weak` and `payload` remain live and unmutated for this call.
        unsafe {
            send_hci_trampoline(
                (&raw const weak).cast::<c_void>().cast_mut(),
                TEST_HCI_IDC_EVT,
                payload.as_ptr(),
                payload.len(),
            );
        }
        assert_eq!(controller.get_stats().hci_events_out, 1);
        assert_eq!(
            *cbs.hci_packets.lock(),
            vec![(TEST_CONTROLLER_ID, Bytes::from_static(&[0x04, 0x0e, 0x04, 0x01, 0x03]))]
        );
    }

    #[test]
    fn test_send_ll_trampoline_null_cookie_ignores_packet() {
        let payload = [0x0au8, 0x0b];
        // SAFETY: Null cookie is explicitly guarded before dereferencing.
        unsafe {
            send_ll_trampoline(
                std::ptr::null_mut(),
                payload.as_ptr(),
                payload.len(),
                Phy::LowEnergy as c_int,
                TEST_TX_POWER,
            );
        }
    }

    #[test]
    fn test_send_ll_trampoline_null_data_zero_len_broadcasts_empty_packet() {
        let (controller, _cbs, ops) = new_recording_controller();
        let weak = Arc::downgrade(&controller);
        // SAFETY: `weak` is live for this call; null `data` with `len == 0` yields `&[]`.
        unsafe {
            send_ll_trampoline(
                (&raw const weak).cast::<c_void>().cast_mut(),
                std::ptr::null(),
                0,
                Phy::BrEdr as c_int,
                TEST_TX_POWER,
            );
        }
        assert_eq!(controller.get_stats().ll_packets_out, 1);
        assert_eq!(
            *ops.ll_broadcasts.lock(),
            vec![RecordedLlBroadcast {
                send_id: TEST_CONTROLLER_ID,
                packet: Vec::new(),
                phy: Phy::BrEdr,
                tx_power: TEST_TX_POWER,
            }]
        );
    }

    #[test]
    fn test_send_ll_trampoline_null_data_nonzero_len_drops_packet() {
        let (controller, _cbs, ops) = new_recording_controller();
        let weak = Arc::downgrade(&controller);
        // SAFETY: `weak` is live; null `data` with non-zero length is rejected before reading.
        unsafe {
            send_ll_trampoline(
                (&raw const weak).cast::<c_void>().cast_mut(),
                std::ptr::null(),
                TEST_INVALID_NONZERO_LEN,
                Phy::LowEnergy as c_int,
                TEST_TX_POWER,
            );
        }
        assert_eq!(controller.get_stats().ll_packets_out, 0);
        assert!(ops.ll_broadcasts.lock().is_empty());
    }

    #[test]
    fn test_send_ll_trampoline_valid_payload_broadcasts_packet() {
        let (controller, _cbs, ops) = new_recording_controller();
        let weak = Arc::downgrade(&controller);
        let payload = [0x01u8, 0x02, 0x03];
        // SAFETY: `weak` and `payload` remain live and unmutated for this call.
        unsafe {
            send_ll_trampoline(
                (&raw const weak).cast::<c_void>().cast_mut(),
                payload.as_ptr(),
                payload.len(),
                Phy::LowEnergy as c_int,
                TEST_TX_POWER,
            );
        }
        assert_eq!(controller.get_stats().ll_packets_out, 1);
        assert_eq!(controller.get_stats().ll_packets_out_ble, 1);
        assert_eq!(
            *ops.ll_broadcasts.lock(),
            vec![RecordedLlBroadcast {
                send_id: TEST_CONTROLLER_ID,
                packet: payload.to_vec(),
                phy: Phy::LowEnergy,
                tx_power: TEST_TX_POWER,
            }]
        );
    }

    #[test]
    fn test_invalid_packet_trampoline_null_cookie_ignores_packet() {
        let payload = [0x01u8];
        // SAFETY: Null cookie is explicitly guarded before dereferencing.
        unsafe {
            invalid_packet_trampoline(
                std::ptr::null_mut(),
                TEST_INVALID_REASON,
                c"bad".as_ptr(),
                payload.as_ptr(),
                payload.len(),
            );
        }
    }

    #[test]
    fn test_invalid_packet_trampoline_null_message_reports_empty_str() {
        let (controller, cbs, _ops) = new_recording_controller();
        let weak = Arc::downgrade(&controller);
        let payload = [0x11u8, 0x22];
        // SAFETY: `weak` and `payload` are live; null `message` maps to `""`.
        unsafe {
            invalid_packet_trampoline(
                (&raw const weak).cast::<c_void>().cast_mut(),
                TEST_INVALID_REASON,
                std::ptr::null(),
                payload.as_ptr(),
                payload.len(),
            );
        }
        assert_eq!(controller.get_stats().invalid_packets, 1);
        assert_eq!(
            *cbs.invalid_packets.lock(),
            vec![RecordedInvalidPacket {
                source_id: TEST_CONTROLLER_ID,
                reason: TEST_INVALID_REASON,
                message: String::new(),
                data: payload.to_vec(),
            }]
        );
    }

    #[test]
    fn test_invalid_packet_trampoline_null_data_zero_len_reports_empty_slice() {
        let (controller, cbs, _ops) = new_recording_controller();
        let weak = Arc::downgrade(&controller);
        // SAFETY: `weak` and `c"bad"` are live; zero-len null `data` maps to `&[]`.
        unsafe {
            invalid_packet_trampoline(
                (&raw const weak).cast::<c_void>().cast_mut(),
                TEST_INVALID_REASON,
                c"bad".as_ptr(),
                std::ptr::null(),
                0,
            );
        }
        assert_eq!(controller.get_stats().invalid_packets, 1);
        assert_eq!(
            *cbs.invalid_packets.lock(),
            vec![RecordedInvalidPacket {
                source_id: TEST_CONTROLLER_ID,
                reason: TEST_INVALID_REASON,
                message: "bad".to_owned(),
                data: Vec::new(),
            }]
        );
    }

    #[test]
    fn test_invalid_packet_trampoline_null_data_nonzero_len_drops_packet() {
        let (controller, cbs, _ops) = new_recording_controller();
        let weak = Arc::downgrade(&controller);
        // SAFETY: `weak` is live; null `data` with non-zero length is rejected before reading.
        unsafe {
            invalid_packet_trampoline(
                (&raw const weak).cast::<c_void>().cast_mut(),
                TEST_INVALID_REASON,
                c"bad".as_ptr(),
                std::ptr::null(),
                TEST_INVALID_NONZERO_LEN,
            );
        }
        assert_eq!(controller.get_stats().invalid_packets, 0);
        assert!(cbs.invalid_packets.lock().is_empty());
    }

    #[test]
    fn test_ranging_estimator_trampoline_null_source_addr_returns_fallback() {
        let (controller, _cbs, ops) = new_recording_controller();
        let weak = Arc::downgrade(&controller);
        let dest = [1u8, 2, 3, 4, 5, 6];
        // SAFETY: `weak` is live; null `source_addr` triggers the null-pointer fallback guard.
        let distance = unsafe {
            ranging_estimator_trampoline(
                (&raw const weak).cast::<c_void>().cast_mut(),
                std::ptr::null(),
                dest.as_ptr(),
            )
        };
        assert_eq!(distance, FALLBACK_RANGING_DISTANCE);
        assert!(ops.estimate_calls.lock().is_empty());
    }

    #[test]
    fn test_ranging_estimator_trampoline_null_destination_addr_returns_fallback() {
        let (controller, _cbs, ops) = new_recording_controller();
        let weak = Arc::downgrade(&controller);
        let source = [1u8, 2, 3, 4, 5, 6];
        // SAFETY: `weak` is live; null `destination_addr` triggers the null-pointer fallback.
        let distance = unsafe {
            ranging_estimator_trampoline(
                (&raw const weak).cast::<c_void>().cast_mut(),
                source.as_ptr(),
                std::ptr::null(),
            )
        };
        assert_eq!(distance, FALLBACK_RANGING_DISTANCE);
        assert!(ops.estimate_calls.lock().is_empty());
    }

    #[test]
    fn test_ranging_estimator_trampoline_valid_addresses_forwards_args_and_distance() {
        let (controller, _cbs, ops) = new_recording_controller();
        let weak = Arc::downgrade(&controller);
        let source = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66];
        let dest = [0xaau8, 0xbb, 0xcc, 0xdd, 0xee, 0xff];
        // SAFETY: `weak`, `source`, and `dest` are valid and live for this call.
        let distance = unsafe {
            ranging_estimator_trampoline(
                (&raw const weak).cast::<c_void>().cast_mut(),
                source.as_ptr(),
                dest.as_ptr(),
            )
        };
        assert_eq!(distance, 42);
        assert_eq!(
            *ops.estimate_calls.lock(),
            vec![RecordedEstimateCall {
                source_id: TEST_CONTROLLER_ID,
                source_addr: source,
                destination_addr: dest,
            }]
        );
    }
}
