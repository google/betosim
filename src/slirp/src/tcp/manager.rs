// Copyright 2023-2025 The Android Open Source Project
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

use std::{
    collections::{
        HashMap, HashSet, VecDeque,
        hash_map::{Entry, Iter},
    },
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4},
    ops::Deref,
    time::Duration,
};

use log::{debug, warn};
use netsim_packets::MacAddr;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{
    congestion::CongestionControl,
    input::INITIAL_RTO,
    state::{RecvSequenceSpace, SendSequenceSpace, State, TcpConnection},
};
#[cfg(test)]
use crate::TcpConnectionInfo;
use crate::{SlirpResponse, timers::TimerManager};

const DEFAULT_BUFFER_SIZE: usize = 2048;
const BUFFER_POOL_CAPACITY: usize = 100;
pub(crate) const MAX_DATA_RETRIES: u32 = 5;
pub(crate) const MAX_SYN_RETRIES: u32 = 5;
pub(super) const EPHEMERAL_PORT_START: u16 = 49152;
const EPHEMERAL_PORT_END: u16 = u16::MAX;

const fn default_gateway_ipv6() -> Ipv6Addr {
    Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 2)
}

pub(crate) struct TcpConnections {
    map: HashMap<u64, TcpConnection>,
    host_v4_counts: HashMap<SocketAddrV4, usize>,
}

impl TcpConnections {
    fn new() -> Self {
        Self { map: HashMap::new(), host_v4_counts: HashMap::new() }
    }

    fn increment_host_v4(&mut self, host_addr: SocketAddr) {
        if let SocketAddr::V4(addr) = host_addr {
            *self.host_v4_counts.entry(addr).or_insert(0) += 1;
        }
    }

    fn decrement_host_v4(&mut self, host_addr: SocketAddr) {
        if let SocketAddr::V4(addr) = host_addr
            && let Entry::Occupied(mut entry) = self.host_v4_counts.entry(addr)
        {
            if *entry.get() > 1 {
                *entry.get_mut() -= 1;
            } else {
                entry.remove();
            }
        }
    }

    pub(super) fn insert(&mut self, conn_id: u64, conn: TcpConnection) -> Option<TcpConnection> {
        self.increment_host_v4(conn.host_addr);
        let prev = self.map.insert(conn_id, conn);
        if let Some(old) = &prev {
            self.decrement_host_v4(old.host_addr);
        }
        prev
    }

    pub(super) fn remove(&mut self, conn_id: &u64) -> Option<TcpConnection> {
        let removed = self.map.remove(conn_id);
        if let Some(old) = &removed {
            self.decrement_host_v4(old.host_addr);
        }
        removed
    }

    /// Mutable connection lookup; callers must not mutate `conn.host_addr`.
    pub(super) fn get_mut(&mut self, conn_id: &u64) -> Option<&mut TcpConnection> {
        self.map.get_mut(conn_id)
    }

    fn contains_host_v4(&self, addr: SocketAddrV4) -> bool {
        self.host_v4_counts.contains_key(&addr)
    }
}

impl Deref for TcpConnections {
    type Target = HashMap<u64, TcpConnection>;
    fn deref(&self) -> &Self::Target {
        &self.map
    }
}

impl<'a> IntoIterator for &'a TcpConnections {
    type Item = (&'a u64, &'a TcpConnection);
    type IntoIter = Iter<'a, u64, TcpConnection>;
    fn into_iter(self) -> Self::IntoIter {
        self.map.iter()
    }
}

impl Serialize for TcpConnections {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.map.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for TcpConnections {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let map: HashMap<u64, TcpConnection> = HashMap::deserialize(deserializer)?;
        let mut conns = Self::new();
        for conn in map.values() {
            conns.increment_host_v4(conn.host_addr);
        }
        conns.map = map;
        Ok(conns)
    }
}

#[derive(Serialize, Deserialize)]
pub struct TcpManager {
    pub(crate) connections: TcpConnections,
    #[serde(skip)]
    pub(crate) buffer_pool: Vec<Vec<u8>>,
    pub(crate) next_conn_id: u64,
    pub(crate) gateway_ip: Ipv4Addr,
    #[serde(skip, default = "default_gateway_ipv6")]
    gateway_ipv6: Ipv6Addr,
    pub(crate) next_virtual_port: u16,
    #[serde(skip)]
    pub(crate) guestfwd: Vec<crate::GuestFwdRule>,
    #[serde(default)]
    pub(super) incoming_connections: HashSet<u64>,
}

#[derive(Debug)]
pub(crate) struct SendTcpPacketArgs<'a> {
    pub(super) conn_id: Option<u64>,
    pub(super) sequence_num: u32,
    pub(super) ack_num: u32,
    pub(super) guest_addr: SocketAddr,
    pub(super) host_addr: SocketAddr,
    pub(super) ack: bool,
    pub(super) fin: bool,
    pub(super) syn: bool,
    pub(super) rst: bool,
    pub(super) payload: &'a [u8],
}

impl SendTcpPacketArgs<'_> {
    pub(super) fn ack(conn_id: u64, conn: &TcpConnection) -> SendTcpPacketArgs<'static> {
        SendTcpPacketArgs {
            conn_id: Some(conn_id),
            sequence_num: conn.send.nxt,
            ack_num: conn.recv.nxt,
            guest_addr: conn.guest_addr,
            host_addr: conn.host_addr,
            ack: true,
            fin: false,
            syn: false,
            rst: false,
            payload: &[],
        }
    }
}

impl TcpManager {
    pub(crate) fn with_gateways(gateway_ip: Ipv4Addr, gateway_ipv6: Ipv6Addr) -> Self {
        let mut buffer_pool = Vec::with_capacity(BUFFER_POOL_CAPACITY);
        for _ in 0..BUFFER_POOL_CAPACITY {
            buffer_pool.push(vec![0; DEFAULT_BUFFER_SIZE]);
        }
        Self {
            connections: TcpConnections::new(),
            buffer_pool,
            next_conn_id: 1,
            gateway_ip,
            gateway_ipv6,
            next_virtual_port: EPHEMERAL_PORT_START,
            guestfwd: Vec::new(),
            incoming_connections: HashSet::new(),
        }
    }

    #[cfg(test)]
    pub fn new(gateway_ip: Ipv4Addr) -> Self {
        Self::with_gateways(gateway_ip, default_gateway_ipv6())
    }

    pub(crate) fn set_gateway_ipv6(&mut self, gateway_ipv6: Ipv6Addr) {
        self.gateway_ipv6 = gateway_ipv6;
    }

    pub(super) fn resolve_destination(&self, dst_addr: SocketAddr) -> SocketAddr {
        crate::resolve_guest_destination(
            &self.guestfwd,
            dst_addr,
            self.gateway_ip,
            self.gateway_ipv6,
        )
        .unwrap_or(dst_addr)
    }

    pub(crate) fn resolve_restore_destination(
        &self,
        conn_id: u64,
        host_addr: SocketAddr,
    ) -> SocketAddr {
        if self.incoming_connections.contains(&conn_id) {
            host_addr
        } else {
            self.resolve_destination(host_addr)
        }
    }

    #[cfg(test)]
    pub fn get_connections(&self) -> impl Iterator<Item = TcpConnectionInfo> + '_ {
        self.connections.values().map(|c| TcpConnectionInfo {
            local_addr: c.guest_addr,
            peer_addr: c.host_addr,
            state: c.state,
        })
    }

    pub(crate) fn get_connection(&self, conn_id: u64) -> Option<&TcpConnection> {
        self.connections.get(&conn_id)
    }

    pub fn find_connection_by_addrs(
        &self,
        src_addr: SocketAddr,
        dst_addr: SocketAddr,
    ) -> Option<u64> {
        self.connections
            .iter()
            .find(|(_, c)| c.guest_addr == src_addr && c.host_addr == dst_addr)
            .map(|(k, _)| *k)
    }

    pub fn close(
        &mut self,
        responses: &mut Vec<SlirpResponse>,
        timers: &mut TimerManager,
        conn_id: u64,
    ) {
        let mut packet_to_send = None;
        let mut macs = None;
        if let Some(conn) = self.connections.get_mut(&conn_id) {
            match conn.state {
                State::Established => {
                    conn.state = State::FinWait1;
                    packet_to_send = Some(SendTcpPacketArgs {
                        conn_id: Some(conn_id),
                        sequence_num: conn.send.nxt,
                        ack_num: conn.recv.nxt,
                        guest_addr: conn.guest_addr,
                        host_addr: conn.host_addr,
                        ack: true,
                        fin: true,
                        syn: false,
                        rst: false,
                        payload: &[],
                    });
                    conn.send.nxt = conn.send.nxt.wrapping_add(1);
                    macs = Some((conn.guest_mac, conn.gateway_mac));
                }
                State::CloseWait => {
                    conn.state = State::LastAck;
                    packet_to_send = Some(SendTcpPacketArgs {
                        conn_id: Some(conn_id),
                        sequence_num: conn.send.nxt,
                        ack_num: conn.recv.nxt,
                        guest_addr: conn.guest_addr,
                        host_addr: conn.host_addr,
                        ack: true,
                        fin: true,
                        syn: false,
                        rst: false,
                        payload: &[],
                    });
                    conn.send.nxt = conn.send.nxt.wrapping_add(1);
                    macs = Some((conn.guest_mac, conn.gateway_mac));
                }
                _ => {}
            }
        }
        if let (Some(args), Some((guest_mac, gateway_mac))) = (packet_to_send, macs) {
            self.send_tcp_packet(responses, timers, guest_mac, gateway_mac, &args);
        }
    }

    pub fn send_data(
        &mut self,
        responses: &mut Vec<SlirpResponse>,
        timers: &mut TimerManager,
        conn_id: u64,
        data: &[u8],
    ) {
        let mut packets_to_send = Vec::new();
        let mut conn_info = None;
        if let Some(conn) = self.connections.get_mut(&conn_id) {
            conn.recv_buffer.extend_from_slice(data);

            loop {
                let available_window = conn.send_window as usize;
                let congestion_window = conn.congestion_control.cwnd as usize;
                let effective_window = std::cmp::min(available_window, congestion_window);
                let mss = conn.mss.unwrap_or(536) as usize;

                let mut send_len = std::cmp::min(conn.recv_buffer.len(), effective_window);
                send_len = std::cmp::min(send_len, mss);

                if send_len == 0 {
                    break;
                }

                let data_to_send = conn.recv_buffer.drain(..send_len).collect::<Vec<_>>();
                conn.unacked.push_back(data_to_send.clone());

                let sequence_num = conn.send.nxt;
                conn.send.nxt = conn.send.nxt.wrapping_add(data_to_send.len() as u32);
                packets_to_send.push((sequence_num, data_to_send));
            }
            if !packets_to_send.is_empty() {
                conn_info = Some((
                    conn.guest_mac,
                    conn.gateway_mac,
                    conn.recv.nxt,
                    conn.guest_addr,
                    conn.host_addr,
                ));
            }
        }

        if let Some((guest_mac, gateway_mac, recv_nxt, guest_addr, host_addr)) = conn_info {
            for (sequence_num, data_to_send) in packets_to_send {
                self.send_tcp_packet(
                    responses,
                    timers,
                    guest_mac,
                    gateway_mac,
                    &SendTcpPacketArgs {
                        conn_id: Some(conn_id),
                        sequence_num,
                        ack_num: recv_nxt,
                        guest_addr,
                        host_addr,
                        ack: true,
                        fin: false,
                        syn: false,
                        rst: false,
                        payload: &data_to_send,
                    },
                );
            }
        }
    }

    pub fn remove_connection(&mut self, conn_id: u64) {
        self.connections.remove(&conn_id);
        self.incoming_connections.remove(&conn_id);
    }

    /// Aborts a connection whose host-side socket failed or was torn down.
    ///
    /// The guest has already completed the handshake (and may have had data
    /// ACKed) for any connection past `SynSent`, so it is told with a TCP RST
    /// (RFC 9293 section 3.10.5, ABORT call) instead of being left on a dead
    /// socket. `SynSent` flows are reported via ICMP by the caller, and
    /// `TimeWait` flows are already closed on the guest side, so neither gets a
    /// RST.
    pub(crate) fn abort_connection(
        &mut self,
        responses: &mut Vec<SlirpResponse>,
        timers: &mut TimerManager,
        conn_id: u64,
    ) {
        let rst = self
            .connections
            .get(&conn_id)
            .filter(|conn| !matches!(conn.state, State::SynSent | State::TimeWait))
            .map(|conn| {
                (
                    conn.guest_mac,
                    conn.gateway_mac,
                    SendTcpPacketArgs {
                        conn_id: None,
                        rst: true,
                        ..SendTcpPacketArgs::ack(conn_id, conn)
                    },
                )
            });
        if let Some((guest_mac, gateway_mac, args)) = rst {
            self.send_tcp_packet(responses, timers, guest_mac, gateway_mac, &args);
        }
        self.remove_connection(conn_id);
    }

    pub fn handle_remote_closed(
        &mut self,
        responses: &mut Vec<SlirpResponse>,
        timers: &mut TimerManager,
        conn_id: u64,
    ) {
        if let Some(conn) = self.connections.get_mut(&conn_id) {
            match conn.state {
                State::Established | State::SynSent => {
                    self.close(responses, timers, conn_id);
                }
                _ => {}
            }
        }
    }

    pub fn handle_timer(
        &mut self,
        responses: &mut Vec<SlirpResponse>,
        timers: &mut TimerManager,
        conn_id: u64,
    ) {
        if let Some(mut conn) = self.connections.remove(&conn_id) {
            match conn.state {
                State::TimeWait => {
                    // Connection is already closed, just remove it.
                    self.incoming_connections.remove(&conn_id);
                    return;
                }
                State::SynSent => {
                    conn.retransmissions += 1;
                    if conn.retransmissions >= MAX_SYN_RETRIES {
                        self.incoming_connections.remove(&conn_id);
                        responses.push(SlirpResponse::CloseConnection {
                            conn_id,
                            guest_addr: conn.guest_addr,
                        });
                        return;
                    }
                }
                _ => {
                    conn.retransmissions += 1;
                    if conn.retransmissions >= MAX_DATA_RETRIES {
                        self.incoming_connections.remove(&conn_id);
                        responses.push(SlirpResponse::CloseConnection {
                            conn_id,
                            guest_addr: conn.guest_addr,
                        });
                        return;
                    }
                }
            }

            // Retransmit
            conn.congestion_control.on_retransmission(conn.mss.unwrap_or(536));
            conn.retransmission_timeout *= 2;

            let retransmit_conn = conn.clone();
            self.connections.insert(conn_id, conn);

            match retransmit_conn.state {
                State::SynSent => {
                    self.send_syn_ack(responses, timers, &retransmit_conn, conn_id);
                }
                _ => {
                    if let Some(segment_to_retransmit) = retransmit_conn.unacked.front() {
                        self.send_tcp_packet(
                            responses,
                            timers,
                            retransmit_conn.guest_mac,
                            retransmit_conn.gateway_mac,
                            &SendTcpPacketArgs {
                                conn_id: Some(conn_id),
                                sequence_num: retransmit_conn.send.una,
                                ack_num: retransmit_conn.recv.nxt,
                                guest_addr: retransmit_conn.guest_addr,
                                host_addr: retransmit_conn.host_addr,
                                ack: true,
                                fin: false,
                                syn: false,
                                rst: false,
                                payload: segment_to_retransmit,
                            },
                        );
                    }
                }
            }
        }
    }

    fn send_syn_ack(
        &mut self,
        responses: &mut Vec<SlirpResponse>,
        timers: &mut TimerManager,
        conn: &TcpConnection,
        conn_id: u64,
    ) {
        self.send_tcp_packet(
            responses,
            timers,
            conn.guest_mac,
            conn.gateway_mac,
            &SendTcpPacketArgs {
                conn_id: Some(conn_id),
                sequence_num: conn.send.iss,
                ack_num: conn.recv.nxt,
                guest_addr: conn.guest_addr,
                host_addr: conn.host_addr,
                ack: true,
                fin: false,
                syn: true,
                rst: false,
                payload: &[],
            },
        );
    }

    pub fn deactivate_fast_path(&mut self, conn_id: u64) {
        if let Some(_conn) = self.connections.get_mut(&conn_id) {
            // Nothing to do here yet, but this is where we would disable the
            // fast path if we were tracking it in the connection
            // struct.
        }
    }

    pub fn accept_incoming(
        &mut self,
        responses: &mut Vec<SlirpResponse>,
        timers: &mut TimerManager,
        conn_id: u64,
        guest_addr: SocketAddr,
        guest_mac: MacAddr,
        gateway_mac: MacAddr,
    ) {
        // 1. Allocate a unique virtual port on the gateway
        let gateway_ip = self.gateway_ip;
        let mut port = self.next_virtual_port;
        let mut port_allocated = false;
        let start_port = port;

        loop {
            self.next_virtual_port = if self.next_virtual_port == EPHEMERAL_PORT_END {
                EPHEMERAL_PORT_START
            } else {
                self.next_virtual_port + 1
            };

            let port_in_use =
                self.connections.contains_host_v4(SocketAddrV4::new(gateway_ip, port));

            if !port_in_use {
                port_allocated = true;
                break;
            }

            if self.next_virtual_port == start_port {
                break; // We looped through all ports!
            }
            port = self.next_virtual_port;
        }

        if !port_allocated {
            warn!("TCP hostfwd: No virtual ports available on gateway!");
            return;
        }

        let virtual_host_addr = SocketAddr::new(IpAddr::V4(gateway_ip), port);
        debug!("TCP hostfwd: Allocated virtual gateway port: {virtual_host_addr}");

        // 2. Initialize connection in SYN_SENT state
        let iss = 1000 + conn_id as u32;
        let mss_val = 1460;
        let mss = Some(mss_val); // Default MSS for local ethernet

        let conn = TcpConnection {
            state: State::SynSent,
            guest_mac,
            gateway_mac,
            guest_addr,
            host_addr: virtual_host_addr,
            send: SendSequenceSpace { iss, una: iss, nxt: iss },
            recv: RecvSequenceSpace {
                nxt: 0, // We don't know guest's seq yet
            },
            unacked: VecDeque::new(),
            retransmission_timeout: INITIAL_RTO,
            retransmissions: 0,
            mss,
            srtt: Duration::from_secs(0),
            rttvar: Duration::from_secs(0),
            sent_packets: VecDeque::new(),
            window_size: 8192,
            send_window: 8192,
            congestion_control: CongestionControl::new(mss_val),
            dup_acks: 0,
            recv_window_scale: None,
            sack_blocks: Vec::new(),
            recv_buffer: Vec::new(),
        };

        self.connections.insert(conn_id, conn);
        self.incoming_connections.insert(conn_id);

        // 3. Send SYN packet to guest
        let args = SendTcpPacketArgs {
            conn_id: Some(conn_id),
            sequence_num: iss,
            ack_num: 0,
            guest_addr,
            host_addr: virtual_host_addr,
            ack: false,
            fin: false,
            syn: true,
            rst: false,
            payload: &[],
        };

        self.send_tcp_packet(responses, timers, guest_mac, gateway_mac, &args);

        // Update send.nxt to iss + 1 (since SYN consumes 1 seq)
        if let Some(c) = self.connections.get_mut(&conn_id) {
            c.send.nxt = c.send.nxt.wrapping_add(1);
        }
    }
}
