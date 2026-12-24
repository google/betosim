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

//! Minimal BOOTP/DHCPv4 server (RFC 2131) managing guest IPv4 leases.

use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, SocketAddrV4},
    time::Duration,
};

use bytes::Bytes;
use netsim_packets::{
    BOOTP_CHADDR_LEN, BootpHeader, BootpOp, DHCP_CLIENT_PORT, DHCP_FLAG_BROADCAST,
    DHCP_MAGIC_COOKIE, DHCP_SERVER_PORT, DhcpMessageType, DhcpOption, DhcpOptions, IPV4_ADDR_LEN,
    MacAddr, arp_hardware,
};
use zerocopy::FromBytes;

use crate::{
    config::{DhcpConfig, Ipv4Config},
    link::frame::FrameBuilder,
    stats::DropReason,
};

// Minimum 300-byte BOOTP length for legacy clients (RFC 1542 section 2.1).
const DHCP_MIN_REPLY_LEN: usize = 300;
// 24-hour IPv4 lease matching C libslirp's `LEASE_TIME`.
const LEASE_DURATION: Duration = Duration::from_hours(24);
// RFC 2131 section 4.3.1: short reservation for an offered address until REQUEST arrives.
const OFFER_HOLD_DURATION: Duration = Duration::from_mins(1);
const LEASE_SECS: u32 = {
    let secs = LEASE_DURATION.as_secs();
    assert!(secs <= u32::MAX as u64);
    secs as u32
};

#[derive(Clone, Copy)]
enum DhcpReplyKind {
    Bootp(Ipv4Addr),
    Offer(Ipv4Addr),
    Ack(Ipv4Addr),
    InformAck,
    Nak,
}

impl DhcpReplyKind {
    const fn message_type(self) -> Option<DhcpMessageType> {
        match self {
            Self::Bootp(_) => None,
            Self::Offer(_) => Some(DhcpMessageType::Offer),
            Self::Ack(_) | Self::InformAck => Some(DhcpMessageType::Ack),
            Self::Nak => Some(DhcpMessageType::Nak),
        }
    }

    const fn your_ip(self) -> Ipv4Addr {
        match self {
            Self::Bootp(ip) | Self::Offer(ip) | Self::Ack(ip) => ip,
            Self::InformAck | Self::Nak => Ipv4Addr::UNSPECIFIED,
        }
    }

    const fn include_lease_time(self) -> bool {
        matches!(self, Self::Offer(_) | Self::Ack(_))
    }

    const fn is_nak(self) -> bool {
        matches!(self, Self::Nak)
    }
}

struct Lease {
    ip: Ipv4Addr,
    // `None` for legacy BOOTP bindings (no DHCP renewal mechanism, RFC 1534).
    expires_at: Option<Duration>,
    guest_mac: MacAddr,
}

struct Offer {
    ip: Ipv4Addr,
    expires_at: Duration,
    guest_mac: MacAddr,
}

pub struct DhcpRequest<'a> {
    pub gateway_mac: MacAddr,
    pub v4: &'a Ipv4Config,
    pub advertised_dns: Option<Ipv4Addr>,
    pub now: Duration,
    pub guest_mac: MacAddr,
    pub payload: &'a [u8],
}

enum RequestTarget {
    OtherServer,
    ForUs { has_server_id: bool, requested_ip: Option<Ipv4Addr> },
}

impl RequestTarget {
    fn parse(options: DhcpOptions<'_>, gateway: Ipv4Addr) -> Result<Self, DropReason> {
        let has_server_id = match Ipv4Opt::find(options, DhcpOption::ServerId) {
            Ipv4Opt::Present(id) if id != gateway => return Ok(Self::OtherServer),
            Ipv4Opt::Present(_) => true,
            Ipv4Opt::Missing => false,
            Ipv4Opt::Invalid => return Err(DropReason::MalformedFrame),
        };
        let requested_ip = match Ipv4Opt::find(options, DhcpOption::RequestedIp) {
            Ipv4Opt::Present(ip) => Some(ip),
            Ipv4Opt::Missing => None,
            Ipv4Opt::Invalid => return Err(DropReason::MalformedFrame),
        };
        Ok(Self::ForUs { has_server_id, requested_ip })
    }
}

struct ReplyDestination {
    mac: MacAddr,
    ip: Ipv4Addr,
}

struct DhcpReplyCtx<'a> {
    gateway_mac: MacAddr,
    v4: &'a Ipv4Config,
    dhcp: &'a DhcpConfig,
    advertised_dns: Option<Ipv4Addr>,
    guest_mac: MacAddr,
    client_id_opt: Option<&'a [u8]>,
}

/// RFC 2131 section 4.2 lease identity: Option 61 (Client Identifier) when supplied,
/// otherwise the client's Ethernet hardware address (`chaddr`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum ClientKey {
    Option61(Vec<u8>),
    Chaddr([u8; MacAddr::LEN]),
}

#[derive(Default)]
pub struct DhcpServer {
    leases: BTreeMap<ClientKey, Lease>,
    offers: BTreeMap<ClientKey, Offer>,
    declined: BTreeMap<Ipv4Addr, Duration>,
}

struct ParsedClientOptions<'a> {
    options: DhcpOptions<'a>,
    msg_type: Option<DhcpMessageType>,
    client_id: Option<&'a [u8]>,
}

impl<'a> ParsedClientOptions<'a> {
    fn parse(trailing: &'a [u8]) -> Result<Self, DropReason> {
        let options = match trailing.strip_prefix(&DHCP_MAGIC_COOKIE) {
            Some(opts) => DhcpOptions::parse(opts).ok_or(DropReason::MalformedFrame)?,
            None => DhcpOptions::EMPTY,
        };
        let msg_type = match options.find(DhcpOption::MessageType) {
            Some(&[kind]) => {
                Some(DhcpMessageType::from_u8(kind).ok_or(DropReason::MalformedFrame)?)
            }
            Some(_) => return Err(DropReason::MalformedFrame),
            None => None,
        };
        let client_id = match options.find(DhcpOption::ClientId) {
            Some(raw) if raw.len() >= 2 => Some(raw),
            Some(_) => return Err(DropReason::MalformedFrame),
            None => None,
        };
        Ok(Self { options, msg_type, client_id })
    }
}

impl DhcpServer {
    pub fn remove_guest_mac(&mut self, mac: MacAddr) {
        self.leases.retain(|_, lease| lease.guest_mac != mac);
        self.offers.retain(|_, offer| offer.guest_mac != mac);
    }

    pub fn handle_packet(&mut self, input: &DhcpRequest<'_>) -> Result<Option<Bytes>, DropReason> {
        let Some(dhcp) = input.v4.dhcp.as_ref() else {
            return Err(DropReason::UnsupportedProtocol);
        };
        let Ok((req, trailing)) = BootpHeader::ref_from_prefix(input.payload) else {
            return Err(DropReason::MalformedFrame);
        };
        if req.op() != Some(BootpOp::Request) || u16::from(req.htype) != arp_hardware::ETHERNET {
            return Ok(None);
        }
        if usize::from(req.hlen) != MacAddr::LEN {
            return Err(DropReason::MalformedFrame);
        }
        let client_mac = req.client_mac();
        if client_mac != input.guest_mac.bytes {
            return Err(DropReason::MismatchedGuestMac);
        }

        self.purge_expired(input.now);
        let parsed = ParsedClientOptions::parse(trailing)?;
        let client_key = match (parsed.msg_type, parsed.client_id) {
            (Some(_), Some(raw)) => ClientKey::Option61(raw.to_vec()),
            // Legacy BOOTP bindings never expire and do not echo Option 61, so
            // key strictly by chaddr to prevent one client exhausting the pool.
            _ => ClientKey::Chaddr(client_mac),
        };
        let reply_ctx = DhcpReplyCtx {
            gateway_mac: input.gateway_mac,
            v4: input.v4,
            dhcp,
            advertised_dns: input.advertised_dns,
            guest_mac: input.guest_mac,
            client_id_opt: parsed.client_id,
        };

        let Some(msg_type) = parsed.msg_type else {
            let assigned = self
                .allocate_bootp_for(input.v4, dhcp, client_key, input.guest_mac)
                .ok_or(DropReason::SessionLimitReached)?;
            return Ok(reply_ctx.build_reply(req, DhcpReplyKind::Bootp(assigned)));
        };

        match msg_type {
            DhcpMessageType::Discover => {
                let assigned = self
                    .find_or_pick_ip(input.v4, dhcp, &client_key)
                    .ok_or(DropReason::SessionLimitReached)?;
                self.record_offer(client_key, assigned, input.now, input.guest_mac);
                Ok(reply_ctx.build_reply(req, DhcpReplyKind::Offer(assigned)))
            }
            DhcpMessageType::Request => {
                self.handle_request(&reply_ctx, input.now, req, client_key, parsed.options)
            }
            DhcpMessageType::Inform => Ok(reply_ctx.build_reply(req, DhcpReplyKind::InformAck)),
            DhcpMessageType::Release => {
                self.handle_release(input.v4, req, &client_key, parsed.options)
            }
            DhcpMessageType::Decline => {
                self.handle_decline(input.v4, dhcp, input.now, &client_key, parsed.options)
            }
            DhcpMessageType::Offer | DhcpMessageType::Ack | DhcpMessageType::Nak => Ok(None),
        }
    }

    fn handle_release(
        &mut self,
        v4: &Ipv4Config,
        req: &BootpHeader,
        client_key: &ClientKey,
        options: DhcpOptions<'_>,
    ) -> Result<Option<Bytes>, DropReason> {
        match Ipv4Opt::find(options, DhcpOption::ServerId) {
            Ipv4Opt::Present(id) if id != v4.gateway => return Ok(None),
            Ipv4Opt::Invalid => return Err(DropReason::MalformedFrame),
            Ipv4Opt::Present(_) | Ipv4Opt::Missing => {}
        }
        let ciaddr = Ipv4Addr::from(req.ciaddr);
        if self.leases.get(client_key).is_some_and(|lease| lease.ip == ciaddr) {
            self.leases.remove(client_key);
            self.offers.remove(client_key);
        }
        Ok(None)
    }

    fn handle_decline(
        &mut self,
        v4: &Ipv4Config,
        dhcp: &DhcpConfig,
        now: Duration,
        client_key: &ClientKey,
        options: DhcpOptions<'_>,
    ) -> Result<Option<Bytes>, DropReason> {
        // RFC 2131 Table 5: Server Identifier MUST be present in DHCPDECLINE.
        match Ipv4Opt::find(options, DhcpOption::ServerId) {
            Ipv4Opt::Present(id) if id == v4.gateway => {}
            Ipv4Opt::Present(_) | Ipv4Opt::Missing => return Ok(None),
            Ipv4Opt::Invalid => return Err(DropReason::MalformedFrame),
        }
        let requested_ip = match Ipv4Opt::find(options, DhcpOption::RequestedIp) {
            Ipv4Opt::Present(ip) => ip,
            Ipv4Opt::Missing => return Ok(None),
            Ipv4Opt::Invalid => return Err(DropReason::MalformedFrame),
        };
        if dhcp.contains(v4, requested_ip)
            && self.leases.get(client_key).is_some_and(|lease| lease.ip == requested_ip)
        {
            self.leases.remove(client_key);
            self.offers.retain(|_, offer| offer.ip != requested_ip);
            // RFC 2131 section 4.3.3: mark the declined address unavailable.
            self.declined.insert(requested_ip, now.saturating_add(LEASE_DURATION));
        }
        Ok(None)
    }

    fn handle_init_reboot(
        &mut self,
        ctx: &DhcpReplyCtx<'_>,
        now: Duration,
        req: &BootpHeader,
        client_key: ClientKey,
        requested_ip: Ipv4Addr,
    ) -> Option<Bytes> {
        if !ctx.v4.is_assignable_guest_ip(requested_ip) {
            return ctx.build_reply(req, DhcpReplyKind::Nak);
        }
        let known_ip = self
            .leases
            .get(&client_key)
            .map(|lease| lease.ip)
            .or_else(|| self.offers.get(&client_key).map(|offer| offer.ip));
        match known_ip {
            Some(ip) if ip == requested_ip && self.is_ip_available_for(&client_key, ip) => {
                self.bind_lease(
                    client_key,
                    requested_ip,
                    Some(now.saturating_add(LEASE_DURATION)),
                    ctx.guest_mac,
                );
                ctx.build_reply(req, DhcpReplyKind::Ack(requested_ip))
            }
            Some(_) => ctx.build_reply(req, DhcpReplyKind::Nak),
            // RFC 2131 section 4.3.2: server with no record of this client on the
            // correct network MUST remain silent.
            None => None,
        }
    }

    fn handle_request(
        &mut self,
        ctx: &DhcpReplyCtx<'_>,
        now: Duration,
        req: &BootpHeader,
        client_key: ClientKey,
        options: DhcpOptions<'_>,
    ) -> Result<Option<Bytes>, DropReason> {
        let ciaddr = Ipv4Addr::from(req.ciaddr);
        let RequestTarget::ForUs { has_server_id, requested_ip: opt_requested } =
            RequestTarget::parse(options, ctx.v4.gateway)?
        else {
            // RFC 2131 section 3.1 step 3 / section 4.3.2: client chose another
            // server during SELECTING; drop any pending offer without touching leases.
            if ciaddr.is_unspecified() {
                self.offers.remove(&client_key);
            }
            return Ok(None);
        };
        // RFC 2131 Table 4 & section 4.3.2: RENEWING/REBINDING (non-zero ciaddr) must not carry
        // Server ID, Option 50 Requested IP, or an address differing from its lease.
        let invalid_renew = !ciaddr.is_unspecified()
            && (has_server_id
                || opt_requested.is_some()
                || self.leases.get(&client_key).is_some_and(|lease| lease.ip != ciaddr));
        if invalid_renew {
            return Ok(ctx.build_reply(req, DhcpReplyKind::Nak));
        }

        // RFC 2131 section 4.3.2 INIT-REBOOT: zero ciaddr, Option 50 present, no Server ID.
        if !has_server_id
            && ciaddr.is_unspecified()
            && let Some(requested_ip) = opt_requested
        {
            return Ok(self.handle_init_reboot(ctx, now, req, client_key, requested_ip));
        }

        // RFC 2131: SELECTING uses Option 50 + Server ID; RENEWING/REBINDING uses `ciaddr`.
        let requested = opt_requested.or_else(|| (!ciaddr.is_unspecified()).then_some(ciaddr));
        let Some(requested_ip) = requested else {
            return Ok(ctx.build_reply(req, DhcpReplyKind::Nak));
        };
        if !ctx.dhcp.contains(ctx.v4, requested_ip)
            || !self.is_ip_available_for(&client_key, requested_ip)
        {
            return Ok(ctx.build_reply(req, DhcpReplyKind::Nak));
        }
        self.bind_lease(
            client_key,
            requested_ip,
            Some(now.saturating_add(LEASE_DURATION)),
            ctx.guest_mac,
        );
        Ok(ctx.build_reply(req, DhcpReplyKind::Ack(requested_ip)))
    }

    fn purge_expired(&mut self, now: Duration) {
        self.leases.retain(|_, lease| lease.expires_at.is_none_or(|exp| exp > now));
        self.offers.retain(|_, offer| offer.expires_at > now);
        self.declined.retain(|_, expires_at| *expires_at > now);
    }

    fn is_ip_available_for(&self, key: &ClientKey, ip: Ipv4Addr) -> bool {
        !self.declined.contains_key(&ip)
            && !self.is_leased_to_other(key, ip)
            && !self.is_offered_to_other(key, ip)
    }

    fn is_leased_to_other(&self, key: &ClientKey, ip: Ipv4Addr) -> bool {
        self.leases.iter().any(|(owner, lease)| owner != key && lease.ip == ip)
    }

    fn is_offered_to_other(&self, key: &ClientKey, ip: Ipv4Addr) -> bool {
        self.offers.iter().any(|(owner, offer)| owner != key && offer.ip == ip)
    }

    fn record_offer(&mut self, key: ClientKey, ip: Ipv4Addr, now: Duration, guest_mac: MacAddr) {
        self.offers.retain(|_, offer| offer.ip != ip);
        self.offers.insert(
            key,
            Offer { ip, expires_at: now.saturating_add(OFFER_HOLD_DURATION), guest_mac },
        );
    }

    fn bind_lease(
        &mut self,
        key: ClientKey,
        ip: Ipv4Addr,
        expires_at: Option<Duration>,
        guest_mac: MacAddr,
    ) {
        self.offers.retain(|owner, offer| owner != &key && offer.ip != ip);
        self.leases.insert(key, Lease { ip, expires_at, guest_mac });
    }

    fn find_or_pick_ip(
        &self,
        v4: &Ipv4Config,
        dhcp: &DhcpConfig,
        key: &ClientKey,
    ) -> Option<Ipv4Addr> {
        if let Some(lease) = self.leases.get(key) {
            return Some(lease.ip);
        }
        if let Some(offer) = self.offers.get(key)
            && !self.declined.contains_key(&offer.ip)
            && !self.is_leased_to_other(key, offer.ip)
        {
            return Some(offer.ip);
        }
        let is_unleased = |ip: Ipv4Addr| {
            !self.declined.contains_key(&ip) && !self.leases.values().any(|l| l.ip == ip)
        };
        if let Some(fresh) = dhcp
            .pool_ips(v4)
            .find(|&ip| is_unleased(ip) && !self.offers.values().any(|o| o.ip == ip))
        {
            return Some(fresh);
        }
        // Reclaim the oldest unconfirmed offer so DISCOVER floods cannot exhaust the pool.
        dhcp.pool_ips(v4).filter(|&ip| is_unleased(ip)).min_by_key(|&ip| {
            self.offers.values().find(|o| o.ip == ip).map_or(Duration::ZERO, |o| o.expires_at)
        })
    }

    fn allocate_bootp_for(
        &mut self,
        v4: &Ipv4Config,
        dhcp: &DhcpConfig,
        key: ClientKey,
        guest_mac: MacAddr,
    ) -> Option<Ipv4Addr> {
        let ip = self.find_or_pick_ip(v4, dhcp, &key)?;
        self.bind_lease(key, ip, None, guest_mac);
        Some(ip)
    }
}

impl DhcpReplyCtx<'_> {
    fn encode_reply_options(&self, builder: &mut DhcpReplyBuilder, reply: DhcpReplyKind) -> bool {
        let mut ok = reply
            .message_type()
            .is_none_or(|kind| builder.push_option(DhcpOption::MessageType, &[kind as u8]));
        ok = ok && builder.push_option(DhcpOption::ServerId, &self.v4.gateway.octets());
        // RFC 6842 section 3: echo Option 61 (Client Identifier) in DHCP replies.
        if let Some(cid) = self.client_id_opt
            && reply.message_type().is_some()
        {
            ok = ok && builder.push_option(DhcpOption::ClientId, cid);
        }
        if reply.is_nak() {
            return ok;
        }
        if reply.include_lease_time() {
            ok = ok && builder.push_option(DhcpOption::LeaseTime, &LEASE_SECS.to_be_bytes());
        }
        ok && builder.push_option(DhcpOption::SubnetMask, &self.v4.subnet.netmask().octets())
            && builder.push_option(DhcpOption::Router, &self.v4.gateway.octets())
            && self
                .advertised_dns
                .is_none_or(|dns| builder.push_option(DhcpOption::Dns, &dns.octets()))
    }

    fn select_reply_destination(
        &self,
        req: &BootpHeader,
        reply: DhcpReplyKind,
        reply_ciaddr: [u8; IPV4_ADDR_LEN],
    ) -> ReplyDestination {
        let ciaddr = Ipv4Addr::from(reply_ciaddr);
        let unicast_ip = if ciaddr.is_unspecified() { reply.your_ip() } else { ciaddr };
        // RFC 2131 section 4.1: broadcast NAKs, requests with BROADCAST set, or
        // replies without a unicast target; otherwise unicast to ciaddr/yiaddr.
        let broadcast = reply.is_nak()
            || (ciaddr.is_unspecified() && (req.flags.get() & DHCP_FLAG_BROADCAST) != 0)
            || !self.v4.is_assignable_guest_ip(unicast_ip);
        if broadcast {
            ReplyDestination { mac: MacAddr::BROADCAST, ip: Ipv4Addr::BROADCAST }
        } else {
            ReplyDestination { mac: self.guest_mac, ip: unicast_ip }
        }
    }

    fn build_reply(&self, req: &BootpHeader, reply: DhcpReplyKind) -> Option<Bytes> {
        let client_mac = req.client_mac();
        // RFC 2131 Table 3: ciaddr is zero in DHCPOFFER and DHCPNAK.
        let reply_ciaddr = match reply {
            DhcpReplyKind::Offer(_) | DhcpReplyKind::Nak => [0; IPV4_ADDR_LEN],
            DhcpReplyKind::Bootp(_) | DhcpReplyKind::Ack(_) | DhcpReplyKind::InformAck => {
                req.ciaddr
            }
        };
        let mut builder = DhcpReplyBuilder::try_new(|resp| {
            resp.op = BootpOp::Reply as u8;
            resp.htype = arp_hardware::ETHERNET as u8;
            resp.hlen = MacAddr::LEN as u8;
            resp.xid = req.xid;
            resp.flags = req.flags;
            resp.ciaddr = reply_ciaddr;
            resp.yiaddr = reply.your_ip().octets();
            resp.siaddr =
                if reply.is_nak() { [0; IPV4_ADDR_LEN] } else { self.v4.gateway.octets() };
            resp.giaddr = req.giaddr;
            const { assert!(MacAddr::LEN <= BOOTP_CHADDR_LEN) };
            resp.chaddr[..MacAddr::LEN].copy_from_slice(&client_mac);
        })?;
        if !self.encode_reply_options(&mut builder, reply) {
            return None;
        }
        let buf = builder.finish();
        let ReplyDestination { mac: dst_mac, ip: dst_ip } =
            self.select_reply_destination(req, reply, reply_ciaddr);
        FrameBuilder { src_mac: self.gateway_mac, dst_mac }.udp_v4(
            SocketAddrV4::new(self.v4.gateway, DHCP_SERVER_PORT),
            SocketAddrV4::new(dst_ip, DHCP_CLIENT_PORT),
            &buf,
        )
    }
}

/// Encodes a BOOTP/DHCPv4 packet followed by length-checked 8-bit TLV options.
#[must_use]
struct DhcpReplyBuilder(Vec<u8>);

impl DhcpReplyBuilder {
    fn try_new(init: impl FnOnce(&mut BootpHeader)) -> Option<Self> {
        let mut buf = Vec::with_capacity(DHCP_MIN_REPLY_LEN);
        buf.resize(BootpHeader::LEN, 0);
        let hdr = BootpHeader::mut_from_bytes(buf.as_mut_slice()).ok()?;
        init(hdr);
        buf.extend_from_slice(&DHCP_MAGIC_COOKIE);
        Some(Self(buf))
    }

    #[must_use]
    fn push_option(&mut self, kind: DhcpOption, data: &[u8]) -> bool {
        let Ok(len) = u8::try_from(data.len()) else {
            return false;
        };
        self.0.extend_from_slice(&[kind as u8, len]);
        self.0.extend_from_slice(data);
        true
    }

    fn finish(mut self) -> Vec<u8> {
        self.0.push(DhcpOption::End as u8);
        if self.0.len() < DHCP_MIN_REPLY_LEN {
            self.0.resize(DHCP_MIN_REPLY_LEN, 0);
        }
        self.0
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Ipv4Opt {
    Present(Ipv4Addr),
    Missing,
    Invalid,
}

impl Ipv4Opt {
    fn find(options: DhcpOptions<'_>, kind: DhcpOption) -> Self {
        let Some(raw) = options.find(kind) else {
            return Self::Missing;
        };
        match <[u8; IPV4_ADDR_LEN]>::try_from(raw) {
            Ok(bytes) => Self::Present(Ipv4Addr::from(bytes)),
            Err(_) => Self::Invalid,
        }
    }
}

#[cfg(test)]
mod tests {
    use netsim_packets::{BOOTP_CHADDR_LEN, EthernetFrame, Ipv4Header, UdpHeader};
    use zerocopy::IntoBytes;

    use super::*;
    use crate::config::{DEFAULT_GATEWAY_MAC, DHCP_POOL_SIZE};

    fn push_tlv(buf: &mut Vec<u8>, kind: DhcpOption, data: &[u8]) {
        buf.extend_from_slice(&[kind as u8, u8::try_from(data.len()).expect("option fits in u8")]);
        buf.extend_from_slice(data);
    }

    struct TestDhcp<'a> {
        mac: [u8; MacAddr::LEN],
        ciaddr: Ipv4Addr,
        flags: u16,
        msg_type: Option<DhcpMessageType>,
        requested_ip: Option<Ipv4Addr>,
        server_id: Option<Ipv4Addr>,
        client_id: Option<&'a [u8]>,
        pad_before_opts: bool,
    }

    impl<'a> TestDhcp<'a> {
        fn new(mac: [u8; MacAddr::LEN]) -> Self {
            Self {
                mac,
                ciaddr: Ipv4Addr::UNSPECIFIED,
                flags: 0,
                msg_type: None,
                requested_ip: None,
                server_id: None,
                client_id: None,
                pad_before_opts: false,
            }
        }

        fn ciaddr(mut self, ip: Ipv4Addr) -> Self {
            self.ciaddr = ip;
            self
        }

        fn flags(mut self, flags: u16) -> Self {
            self.flags = flags;
            self
        }

        fn msg_type(mut self, kind: DhcpMessageType) -> Self {
            self.msg_type = Some(kind);
            self
        }

        fn requested_ip(mut self, ip: Ipv4Addr) -> Self {
            self.requested_ip = Some(ip);
            self
        }

        fn server_id(mut self, ip: Ipv4Addr) -> Self {
            self.server_id = Some(ip);
            self
        }

        fn client_id(mut self, cid: &'a [u8]) -> Self {
            self.client_id = Some(cid);
            self
        }

        fn pad_before_opts(mut self) -> Self {
            self.pad_before_opts = true;
            self
        }

        fn build_header(&self) -> Vec<u8> {
            let mut chaddr = [0u8; BOOTP_CHADDR_LEN];
            chaddr[..MacAddr::LEN].copy_from_slice(&self.mac);
            let hdr = BootpHeader {
                op: BootpOp::Request as u8,
                htype: arp_hardware::ETHERNET as u8,
                hlen: MacAddr::LEN as u8,
                hops: 0,
                xid: 0x1234_5678.into(),
                secs: 0.into(),
                flags: self.flags.into(),
                ciaddr: self.ciaddr.octets(),
                yiaddr: [0; IPV4_ADDR_LEN],
                siaddr: [0; IPV4_ADDR_LEN],
                giaddr: [0; IPV4_ADDR_LEN],
                chaddr,
                sname: [0; 64],
                file: [0; 128],
            };
            hdr.as_bytes().to_vec()
        }

        fn build(self) -> Vec<u8> {
            let mut buf = self.build_header();
            let has_opts = self.msg_type.is_some()
                || self.requested_ip.is_some()
                || self.server_id.is_some()
                || self.client_id.is_some();
            if has_opts {
                buf.extend_from_slice(&DHCP_MAGIC_COOKIE);
                if self.pad_before_opts {
                    buf.push(DhcpOption::Pad as u8);
                }
                if let Some(kind) = self.msg_type {
                    push_tlv(&mut buf, DhcpOption::MessageType, &[kind as u8]);
                }
                if let Some(cid) = self.client_id {
                    push_tlv(&mut buf, DhcpOption::ClientId, cid);
                }
                if let Some(ip) = self.requested_ip {
                    push_tlv(&mut buf, DhcpOption::RequestedIp, &ip.octets());
                }
                if let Some(sid) = self.server_id {
                    push_tlv(&mut buf, DhcpOption::ServerId, &sid.octets());
                }
                buf.push(DhcpOption::End as u8);
            }
            if buf.len() < DHCP_MIN_REPLY_LEN {
                buf.resize(DHCP_MIN_REPLY_LEN, 0);
            }
            buf
        }
    }

    fn parse_dhcp_reply(frame: &[u8]) -> (Ipv4Addr, BootpHeader, Vec<u8>) {
        let (_, eth_p) = EthernetFrame::parse(frame).expect("eth");
        let (ip, ip_p) = Ipv4Header::parse(eth_p).expect("ip");
        let (_, udp_p) = UdpHeader::parse(ip_p).expect("udp");
        let (hdr, trailing) = BootpHeader::ref_from_prefix(udp_p).expect("bootp");
        let opts = trailing.strip_prefix(&DHCP_MAGIC_COOKIE).unwrap_or(&[]).to_vec();
        (Ipv4Addr::from(ip.dest_addr), *hdr, opts)
    }

    fn assert_dhcp_msg_type(
        frame: &[u8],
        expected: DhcpMessageType,
    ) -> (Ipv4Addr, BootpHeader, Vec<u8>) {
        let (dst_ip, hdr, opts) = parse_dhcp_reply(frame);
        assert_eq!(
            DhcpOptions::parse(&opts).expect("opts").find(DhcpOption::MessageType),
            Some(&[expected as u8][..])
        );
        (dst_ip, hdr, opts)
    }

    fn send_dhcp(
        server: &mut DhcpServer,
        v4: &Ipv4Config,
        now: Duration,
        mac: [u8; MacAddr::LEN],
        payload: &[u8],
    ) -> Result<Option<Bytes>, DropReason> {
        server.handle_packet(&DhcpRequest {
            gateway_mac: DEFAULT_GATEWAY_MAC,
            v4,
            advertised_dns: Some(v4.dns),
            now,
            guest_mac: MacAddr::new(mac),
            payload,
        })
    }

    fn lease_ip(
        server: &mut DhcpServer,
        v4: &Ipv4Config,
        now: Duration,
        mac: [u8; MacAddr::LEN],
    ) -> Ipv4Addr {
        let discover = TestDhcp::new(mac).msg_type(DhcpMessageType::Discover).build();
        let offer_frame = send_dhcp(server, v4, now, mac, &discover).expect("ok").expect("offer");
        let (_, offer, _) = parse_dhcp_reply(&offer_frame);
        let offered_ip = Ipv4Addr::from(offer.yiaddr);
        let req = TestDhcp::new(mac)
            .msg_type(DhcpMessageType::Request)
            .requested_ip(offered_ip)
            .server_id(v4.gateway)
            .build();
        let ack_frame = send_dhcp(server, v4, now, mac, &req).expect("ok").expect("ack");
        let (_, ack, _) = assert_dhcp_msg_type(&ack_frame, DhcpMessageType::Ack);
        assert_eq!(Ipv4Addr::from(ack.yiaddr), offered_ip);
        offered_ip
    }

    #[test]
    fn discover_and_request_assign_lease_with_virtual_dns() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];

        let discover = TestDhcp::new(mac).msg_type(DhcpMessageType::Discover).build();
        let offer_frame = send_dhcp(&mut server, &v4, Duration::ZERO, mac, &discover)
            .expect("ok")
            .expect("offer");
        let (_, offer, opts) = assert_dhcp_msg_type(&offer_frame, DhcpMessageType::Offer);
        let offered_ip = Ipv4Addr::from(offer.yiaddr);
        assert_eq!(offered_ip, Ipv4Addr::new(10, 0, 2, 16));
        let offer_opts = DhcpOptions::parse(&opts).expect("opts");
        assert_eq!(Ipv4Opt::find(offer_opts, DhcpOption::ServerId), Ipv4Opt::Present(v4.gateway));
        assert_eq!(
            Ipv4Opt::find(offer_opts, DhcpOption::SubnetMask),
            Ipv4Opt::Present(v4.subnet.netmask())
        );
        assert_eq!(Ipv4Opt::find(offer_opts, DhcpOption::Dns), Ipv4Opt::Present(v4.dns));

        let req = TestDhcp::new(mac)
            .msg_type(DhcpMessageType::Request)
            .requested_ip(offered_ip)
            .server_id(v4.gateway)
            .build();
        let ack_frame =
            send_dhcp(&mut server, &v4, Duration::ZERO, mac, &req).expect("ok").expect("ack");
        let (_, ack, _) = parse_dhcp_reply(&ack_frame);
        assert_eq!(Ipv4Addr::from(ack.yiaddr), offered_ip);
    }

    #[test]
    fn renew_via_ciaddr_unicasts_ack() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
        let leased_ip = lease_ip(&mut server, &v4, Duration::ZERO, mac);

        let renew = TestDhcp::new(mac).ciaddr(leased_ip).msg_type(DhcpMessageType::Request).build();
        let renew_frame = send_dhcp(&mut server, &v4, LEASE_DURATION / 2, mac, &renew)
            .expect("ok")
            .expect("renew ack");
        let (dst_ip, renew_ack, _) = parse_dhcp_reply(&renew_frame);
        assert_eq!(dst_ip, leased_ip);
        assert_eq!(Ipv4Addr::from(renew_ack.yiaddr), leased_ip);
    }

    #[test]
    fn expired_leases_reap_when_pool_is_full() {
        let v4 = Ipv4Config::default();
        let dhcp = v4.dhcp.as_ref().expect("default dhcp");
        let mut server = DhcpServer::default();
        let start = Duration::ZERO;
        for i in 1..=DHCP_POOL_SIZE {
            lease_ip(&mut server, &v4, start, [0x02, 0, 0, 0, 0, i]);
        }

        let after_expiry = start + LEASE_DURATION + Duration::from_secs(1);
        let new_mac = [0x02, 0x99, 0, 0, 0, 1];
        let discover = TestDhcp::new(new_mac).msg_type(DhcpMessageType::Discover).build();
        let frame = send_dhcp(&mut server, &v4, after_expiry, new_mac, &discover)
            .expect("ok")
            .expect("reaped offer");
        let (_, offer, _) = parse_dhcp_reply(&frame);
        assert!(dhcp.contains(&v4, Ipv4Addr::from(offer.yiaddr)));
    }

    #[test]
    fn discover_reports_limit_reached_when_all_leases_are_active() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let now = Duration::ZERO;
        for i in 1..=DHCP_POOL_SIZE {
            lease_ip(&mut server, &v4, now, [0x02, 0, 0, 0, 0, i]);
        }

        let new_mac = [0x02, 0x99, 0, 0, 0, 2];
        let discover = TestDhcp::new(new_mac).msg_type(DhcpMessageType::Discover).build();
        assert_eq!(
            send_dhcp(&mut server, &v4, now, new_mac, &discover),
            Err(DropReason::SessionLimitReached)
        );
    }

    #[test]
    fn legacy_bootp_returns_bootreply() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
        let bootp = TestDhcp::new(mac).build();
        let reply_frame = send_dhcp(&mut server, &v4, Duration::ZERO, mac, &bootp)
            .expect("ok")
            .expect("bootreply");
        let (_, reply, opts) = parse_dhcp_reply(&reply_frame);
        assert_eq!(reply.op(), Some(BootpOp::Reply));
        assert_eq!(Ipv4Addr::from(reply.yiaddr), Ipv4Addr::new(10, 0, 2, 16));
        let parsed = DhcpOptions::parse(&opts).expect("opts");
        assert_eq!(parsed.find(DhcpOption::MessageType), None);
        assert_eq!(parsed.find(DhcpOption::LeaseTime), None);
    }

    #[test]
    fn legacy_bootp_ignores_option61_and_keys_by_chaddr() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac_1 = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
        let mac_2 = [0x02, 0x11, 0x22, 0x33, 0x44, 0x56];
        let first_ip = Ipv4Addr::new(10, 0, 2, 16);

        for tag in 0u8..=DHCP_POOL_SIZE {
            let cid = [0xff, tag];
            let pkt = TestDhcp::new(mac_1).client_id(&cid).build();
            let frame = send_dhcp(&mut server, &v4, Duration::ZERO, mac_1, &pkt)
                .expect("ok")
                .expect("bootreply");
            let (_, reply, opts) = parse_dhcp_reply(&frame);
            assert_eq!(Ipv4Addr::from(reply.yiaddr), first_ip, "tag={tag}");
            assert_eq!(DhcpOptions::parse(&opts).expect("opts").find(DhcpOption::ClientId), None);
        }

        let second_frame =
            send_dhcp(&mut server, &v4, Duration::ZERO, mac_2, &TestDhcp::new(mac_2).build())
                .expect("ok")
                .expect("bootreply for second client");
        let (_, second_reply, _) = parse_dhcp_reply(&second_frame);
        assert_eq!(Ipv4Addr::from(second_reply.yiaddr), Ipv4Addr::new(10, 0, 2, 17));
    }

    #[test]
    fn legacy_bootp_binding_does_not_expire_past_dhcp_lease_duration() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let bootp_mac = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
        let other_mac = [0x02, 0x11, 0x22, 0x33, 0x44, 0x56];
        let first = send_dhcp(
            &mut server,
            &v4,
            Duration::ZERO,
            bootp_mac,
            &TestDhcp::new(bootp_mac).build(),
        )
        .expect("ok")
        .expect("bootreply");
        let assigned = Ipv4Addr::from(parse_dhcp_reply(&first).1.yiaddr);

        let after_dhcp_expiry = LEASE_DURATION + Duration::from_secs(60);
        let other_discover = TestDhcp::new(other_mac).msg_type(DhcpMessageType::Discover).build();
        let offer_frame =
            send_dhcp(&mut server, &v4, after_dhcp_expiry, other_mac, &other_discover)
                .expect("ok")
                .expect("offer");
        assert_ne!(
            Ipv4Addr::from(parse_dhcp_reply(&offer_frame).1.yiaddr),
            assigned,
            "expired DHCP sweep must not reallocate an active BOOTP binding"
        );
    }

    #[test]
    fn malformed_options_are_dropped_with_reason() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac = [0x02, 0x11, 0x22, 0x33, 0x44, 0x56];
        for bad_opts in [
            &[DhcpOption::RequestedIp as u8, 10, 1, 2][..],
            &[
                DhcpOption::MessageType as u8,
                1,
                DhcpMessageType::Request as u8,
                DhcpOption::ServerId as u8,
                4,
                10,
                0,
            ][..],
            &[
                DhcpOption::MessageType as u8,
                1,
                DhcpMessageType::Request as u8,
                DhcpOption::ServerId as u8,
                2,
                10,
                0,
                DhcpOption::End as u8,
            ][..],
            &[DhcpOption::MessageType as u8, 1, 99, DhcpOption::End as u8][..],
        ] {
            let mut pkt = TestDhcp::new(mac).build_header();
            pkt.extend_from_slice(&DHCP_MAGIC_COOKIE);
            pkt.extend_from_slice(bad_opts);
            assert_eq!(
                send_dhcp(&mut server, &v4, Duration::ZERO, mac, &pkt),
                Err(DropReason::MalformedFrame)
            );
        }
    }

    #[test]
    fn offer_zeroes_ciaddr_and_honors_broadcast_flag() {
        let v4 = Ipv4Config::default();
        let mac = [0x02, 0x11, 0x22, 0x33, 0x44, 0x56];
        for (flags, expect_mac, expect_ip) in [
            (0u16, MacAddr::new(mac), Ipv4Addr::new(10, 0, 2, 16)),
            (DHCP_FLAG_BROADCAST, MacAddr::BROADCAST, Ipv4Addr::BROADCAST),
        ] {
            let mut server = DhcpServer::default();
            let discover = TestDhcp::new(mac)
                .ciaddr(Ipv4Addr::new(10, 0, 2, 99))
                .flags(flags)
                .msg_type(DhcpMessageType::Discover)
                .build();
            let offer_frame = send_dhcp(&mut server, &v4, Duration::ZERO, mac, &discover)
                .expect("ok")
                .expect("offer");
            let (eth, _) = EthernetFrame::parse(&offer_frame).expect("eth");
            let (dst_ip, offer, offer_opts) = parse_dhcp_reply(&offer_frame);
            assert_eq!(eth.dst_addr, expect_mac, "flags={flags:#x}");
            assert_eq!(dst_ip, expect_ip, "flags={flags:#x}");
            assert_eq!(offer.ciaddr, [0; 4]);
            let parsed = DhcpOptions::parse(&offer_opts).expect("opts");
            assert_eq!(parsed.find(DhcpOption::LeaseTime), Some(&LEASE_SECS.to_be_bytes()[..]));
            assert_eq!(parsed.find(DhcpOption::Router), Some(&v4.gateway.octets()[..]));
            assert_eq!(parsed.find(DhcpOption::Dns), Some(&v4.dns.octets()[..]));
        }
    }

    #[test]
    fn renew_with_ciaddr_unicasts_even_when_broadcast_flag_set() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac = [0x02, 0x11, 0x22, 0x33, 0x44, 0x58];
        let ip = lease_ip(&mut server, &v4, Duration::ZERO, mac);
        let renew = TestDhcp::new(mac)
            .ciaddr(ip)
            .flags(DHCP_FLAG_BROADCAST)
            .msg_type(DhcpMessageType::Request)
            .build();
        let ack_frame =
            send_dhcp(&mut server, &v4, Duration::ZERO, mac, &renew).expect("ok").expect("ack");
        let (eth, _) = EthernetFrame::parse(&ack_frame).expect("eth");
        let (dst_ip, _, _) = parse_dhcp_reply(&ack_frame);
        assert_eq!(eth.dst_addr, MacAddr::new(mac));
        assert_eq!(dst_ip, ip);
    }

    #[test]
    fn inform_with_non_assignable_ciaddr_broadcasts_reply() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac = [0x02, 0x11, 0x22, 0x33, 0x44, 0x57];
        for ciaddr in [
            Ipv4Addr::new(224, 0, 0, 1),
            Ipv4Addr::new(10, 0, 2, 255),
            v4.gateway,
            Ipv4Addr::new(198, 51, 100, 1),
        ] {
            let inform =
                TestDhcp::new(mac).ciaddr(ciaddr).msg_type(DhcpMessageType::Inform).build();
            let frame = send_dhcp(&mut server, &v4, Duration::ZERO, mac, &inform)
                .expect("ok")
                .expect("ack");
            let (eth, _) = EthernetFrame::parse(&frame).expect("eth");
            let (dst_ip, _, _) = parse_dhcp_reply(&frame);
            assert_eq!(eth.dst_addr, MacAddr::BROADCAST, "ciaddr={ciaddr}");
            assert_eq!(dst_ip, Ipv4Addr::BROADCAST, "ciaddr={ciaddr}");
        }
    }

    #[test]
    fn request_for_other_clients_lease_returns_nak() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac_a = [0x02, 0x00, 0x00, 0x00, 0x00, 0x0a];
        let mac_b = [0x02, 0x00, 0x00, 0x00, 0x00, 0x0b];
        let ip_a = lease_ip(&mut server, &v4, Duration::ZERO, mac_a);

        let hijack = TestDhcp::new(mac_b).ciaddr(ip_a).msg_type(DhcpMessageType::Request).build();
        let nak_frame =
            send_dhcp(&mut server, &v4, Duration::ZERO, mac_b, &hijack).expect("ok").expect("nak");
        let (dst_ip, nak, nak_opts) = assert_dhcp_msg_type(&nak_frame, DhcpMessageType::Nak);
        assert_eq!(dst_ip, Ipv4Addr::BROADCAST);
        assert_eq!(nak.ciaddr, [0; 4]);
        assert_eq!(nak.siaddr, [0; 4]);
        let parsed_nak = DhcpOptions::parse(&nak_opts).expect("opts");
        assert_eq!(parsed_nak.find(DhcpOption::LeaseTime), None);
        assert_eq!(parsed_nak.find(DhcpOption::Router), None);
        assert_eq!(parsed_nak.find(DhcpOption::Dns), None);
    }

    #[test]
    fn request_for_other_server_id_releases_pending_offer_without_dropping_leases() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac_a = [0x02, 0x00, 0x00, 0x00, 0x00, 0x0b];
        let mac_b = [0x02, 0x00, 0x00, 0x00, 0x00, 0x0c];
        let other_server = Ipv4Addr::new(10, 0, 2, 99);

        let offer_frame = send_dhcp(
            &mut server,
            &v4,
            Duration::ZERO,
            mac_a,
            &TestDhcp::new(mac_a).msg_type(DhcpMessageType::Discover).build(),
        )
        .expect("ok")
        .expect("offer");
        let offered_ip = Ipv4Addr::from(parse_dhcp_reply(&offer_frame).1.yiaddr);

        let pkt = TestDhcp::new(mac_a)
            .pad_before_opts()
            .msg_type(DhcpMessageType::Request)
            .server_id(other_server)
            .build();
        assert_eq!(send_dhcp(&mut server, &v4, Duration::ZERO, mac_a, &pkt), Ok(None));

        // Released offer means mac_a's INIT-REBOOT stays silent and mac_b can claim the IP.
        let reboot = TestDhcp::new(mac_a)
            .msg_type(DhcpMessageType::Request)
            .requested_ip(offered_ip)
            .build();
        assert_eq!(send_dhcp(&mut server, &v4, Duration::ZERO, mac_a, &reboot), Ok(None));
        let claim = TestDhcp::new(mac_b)
            .msg_type(DhcpMessageType::Request)
            .requested_ip(offered_ip)
            .server_id(v4.gateway)
            .build();
        let ack =
            send_dhcp(&mut server, &v4, Duration::ZERO, mac_b, &claim).expect("ok").expect("ack");
        assert_eq!(
            Ipv4Addr::from(assert_dhcp_msg_type(&ack, DhcpMessageType::Ack).1.yiaddr),
            offered_ip
        );

        // Non-zero ciaddr with another server ID leaves mac_b's confirmed lease intact.
        let non_selecting = TestDhcp::new(mac_b)
            .ciaddr(offered_ip)
            .msg_type(DhcpMessageType::Request)
            .server_id(other_server)
            .build();
        assert_eq!(send_dhcp(&mut server, &v4, Duration::ZERO, mac_b, &non_selecting), Ok(None));
        let renew =
            TestDhcp::new(mac_b).ciaddr(offered_ip).msg_type(DhcpMessageType::Request).build();
        let renew_ack = send_dhcp(&mut server, &v4, Duration::from_secs(1), mac_b, &renew)
            .expect("ok")
            .expect("lease preserved");
        assert_dhcp_msg_type(&renew_ack, DhcpMessageType::Ack);
    }

    #[test]
    fn inform_returns_ack_without_lease_time() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x0a];
        let inform = TestDhcp::new(mac)
            .ciaddr(Ipv4Addr::new(10, 0, 2, 16))
            .msg_type(DhcpMessageType::Inform)
            .build();
        let frame =
            send_dhcp(&mut server, &v4, Duration::ZERO, mac, &inform).expect("ok").expect("ack");
        let (_, _, opts) = assert_dhcp_msg_type(&frame, DhcpMessageType::Ack);
        assert_eq!(DhcpOptions::parse(&opts).expect("opts").find(DhcpOption::LeaseTime), None);
    }

    #[test]
    fn release_frees_lease_for_next_client() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac_a = [0x02, 0x00, 0x00, 0x00, 0x00, 0x0a];
        let mac_b = [0x02, 0x00, 0x00, 0x00, 0x00, 0x0b];
        let ip_a = lease_ip(&mut server, &v4, Duration::ZERO, mac_a);

        let release = TestDhcp::new(mac_a).ciaddr(ip_a).msg_type(DhcpMessageType::Release).build();
        assert_eq!(send_dhcp(&mut server, &v4, Duration::ZERO, mac_a, &release), Ok(None));
        let claim = TestDhcp::new(mac_b)
            .msg_type(DhcpMessageType::Request)
            .requested_ip(ip_a)
            .server_id(v4.gateway)
            .build();
        let ack_frame =
            send_dhcp(&mut server, &v4, Duration::ZERO, mac_b, &claim).expect("ok").expect("ack");
        let (_, ack, _) = assert_dhcp_msg_type(&ack_frame, DhcpMessageType::Ack);
        assert_eq!(Ipv4Addr::from(ack.yiaddr), ip_a);
    }

    #[test]
    fn rejects_discover_with_mismatched_chaddr() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let spoofed_chaddr = [0x02, 0x00, 0x00, 0x00, 0x00, 0x0a];
        let sender_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x0b];
        let discover = TestDhcp::new(spoofed_chaddr).msg_type(DhcpMessageType::Discover).build();
        assert_eq!(
            send_dhcp(&mut server, &v4, Duration::ZERO, sender_mac, &discover),
            Err(DropReason::MismatchedGuestMac)
        );
    }

    #[test]
    fn rejects_release_with_mismatched_chaddr_and_keeps_lease() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac_a = [0x02, 0x00, 0x00, 0x00, 0x00, 0x0a];
        let mac_b = [0x02, 0x00, 0x00, 0x00, 0x00, 0x0b];
        let ip_a = lease_ip(&mut server, &v4, Duration::ZERO, mac_a);

        let spoofed_release =
            TestDhcp::new(mac_a).ciaddr(ip_a).msg_type(DhcpMessageType::Release).build();
        assert_eq!(
            send_dhcp(&mut server, &v4, Duration::ZERO, mac_b, &spoofed_release),
            Err(DropReason::MismatchedGuestMac)
        );
        let claim = TestDhcp::new(mac_b)
            .msg_type(DhcpMessageType::Request)
            .requested_ip(ip_a)
            .server_id(v4.gateway)
            .build();
        let nak_frame =
            send_dhcp(&mut server, &v4, Duration::ZERO, mac_b, &claim).expect("ok").expect("nak");
        assert_dhcp_msg_type(&nak_frame, DhcpMessageType::Nak);
    }

    #[test]
    fn decline_quarantines_address_and_subsequent_discover_picks_fresh_ip() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x1a];
        let declined_ip = lease_ip(&mut server, &v4, Duration::ZERO, mac);

        let decline = TestDhcp::new(mac)
            .msg_type(DhcpMessageType::Decline)
            .requested_ip(declined_ip)
            .server_id(v4.gateway)
            .build();
        assert_eq!(send_dhcp(&mut server, &v4, Duration::ZERO, mac, &decline), Ok(None));

        let discover = TestDhcp::new(mac).msg_type(DhcpMessageType::Discover).build();
        let offer_frame = send_dhcp(&mut server, &v4, Duration::ZERO, mac, &discover)
            .expect("ok")
            .expect("offer");
        let fresh_ip = Ipv4Addr::from(parse_dhcp_reply(&offer_frame).1.yiaddr);
        assert_ne!(fresh_ip, declined_ip);
        assert!(v4.dhcp.as_ref().expect("dhcp").contains(&v4, fresh_ip));
    }

    #[test]
    fn decline_without_server_id_preserves_lease() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac_a = [0x02, 0x00, 0x00, 0x00, 0x00, 0x2a];
        let mac_b = [0x02, 0x00, 0x00, 0x00, 0x00, 0x2b];
        let leased_ip = lease_ip(&mut server, &v4, Duration::ZERO, mac_a);

        let no_sid =
            TestDhcp::new(mac_a).msg_type(DhcpMessageType::Decline).requested_ip(leased_ip).build();
        assert_eq!(send_dhcp(&mut server, &v4, Duration::ZERO, mac_a, &no_sid), Ok(None));

        let steal_req = TestDhcp::new(mac_b)
            .msg_type(DhcpMessageType::Request)
            .requested_ip(leased_ip)
            .server_id(v4.gateway)
            .build();
        let nak = send_dhcp(&mut server, &v4, Duration::ZERO, mac_b, &steal_req)
            .expect("ok")
            .expect("nak");
        assert_dhcp_msg_type(&nak, DhcpMessageType::Nak);
    }

    #[test]
    fn decline_for_unassigned_ip_does_not_quarantine_address() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac_a = [0x02, 0x00, 0x00, 0x00, 0x00, 0x2a];
        let mac_b = [0x02, 0x00, 0x00, 0x00, 0x00, 0x2b];
        let leased_ip = lease_ip(&mut server, &v4, Duration::ZERO, mac_a);

        let release = TestDhcp::new(mac_a)
            .ciaddr(leased_ip)
            .msg_type(DhcpMessageType::Release)
            .server_id(v4.gateway)
            .build();
        assert_eq!(send_dhcp(&mut server, &v4, Duration::ZERO, mac_a, &release), Ok(None));
        let stale_decline = TestDhcp::new(mac_a)
            .msg_type(DhcpMessageType::Decline)
            .requested_ip(leased_ip)
            .server_id(v4.gateway)
            .build();
        assert_eq!(send_dhcp(&mut server, &v4, Duration::ZERO, mac_a, &stale_decline), Ok(None));

        assert_eq!(lease_ip(&mut server, &v4, Duration::ZERO, mac_b), leased_ip);
    }

    #[test]
    fn discover_flood_reclaims_oldest_unconfirmed_offer_and_naks_displaced_selecting_request() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mut offered = Vec::new();
        for i in 0..DHCP_POOL_SIZE {
            let mac = [0x02, 0x00, 0x00, 0x00, 0x01, i];
            let discover = TestDhcp::new(mac).msg_type(DhcpMessageType::Discover).build();
            let frame =
                send_dhcp(&mut server, &v4, Duration::from_secs(u64::from(i)), mac, &discover)
                    .expect("ok")
                    .expect("offer");
            offered.push((mac, Ipv4Addr::from(parse_dhcp_reply(&frame).1.yiaddr)));
        }
        // Refresh offered[0] so offered[1] (not the lowest pool index) is oldest.
        let (first_mac, _) = offered[0];
        let refresh = TestDhcp::new(first_mac).msg_type(DhcpMessageType::Discover).build();
        send_dhcp(
            &mut server,
            &v4,
            Duration::from_secs(u64::from(DHCP_POOL_SIZE)),
            first_mac,
            &refresh,
        )
        .expect("ok")
        .expect("refreshed offer");
        let (oldest_mac, oldest_ip) = offered[1];

        let t_reclaim = Duration::from_secs(u64::from(DHCP_POOL_SIZE) + 1);
        let newcomer = [0x02, 0x00, 0x00, 0x00, 0x02, 0xff];
        let discover = TestDhcp::new(newcomer).msg_type(DhcpMessageType::Discover).build();
        let frame = send_dhcp(&mut server, &v4, t_reclaim, newcomer, &discover)
            .expect("ok")
            .expect("reclaimed offer");
        assert_eq!(Ipv4Addr::from(parse_dhcp_reply(&frame).1.yiaddr), oldest_ip);

        // Displaced client's unconfirmed offer is cleared, so INIT-REBOOT stays silent.
        let init_reboot = TestDhcp::new(oldest_mac)
            .msg_type(DhcpMessageType::Request)
            .requested_ip(oldest_ip)
            .build();
        assert_eq!(send_dhcp(&mut server, &v4, t_reclaim, oldest_mac, &init_reboot), Ok(None));

        // Displaced client's delayed SELECTING request receives NAK and preserves newcomer's offer.
        let delayed_selecting = TestDhcp::new(oldest_mac)
            .msg_type(DhcpMessageType::Request)
            .requested_ip(oldest_ip)
            .server_id(v4.gateway)
            .build();
        let nak = send_dhcp(&mut server, &v4, t_reclaim, oldest_mac, &delayed_selecting)
            .expect("ok")
            .expect("nak for displaced client");
        assert_dhcp_msg_type(&nak, DhcpMessageType::Nak);

        let newcomer_req = TestDhcp::new(newcomer)
            .msg_type(DhcpMessageType::Request)
            .requested_ip(oldest_ip)
            .server_id(v4.gateway)
            .build();
        let ack = send_dhcp(&mut server, &v4, t_reclaim, newcomer, &newcomer_req)
            .expect("ok")
            .expect("ack for newcomer");
        let (_, ack_hdr, _) = assert_dhcp_msg_type(&ack, DhcpMessageType::Ack);
        assert_eq!(Ipv4Addr::from(ack_hdr.yiaddr), oldest_ip);
    }

    #[test]
    fn discover_reserves_distinct_offers_and_accepts_offer_request_without_server_id() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac_a = [0x02, 0x00, 0x00, 0x00, 0x00, 0x3a];
        let mac_b = [0x02, 0x00, 0x00, 0x00, 0x00, 0x3b];

        let offer_a = send_dhcp(
            &mut server,
            &v4,
            Duration::ZERO,
            mac_a,
            &TestDhcp::new(mac_a).msg_type(DhcpMessageType::Discover).build(),
        )
        .expect("ok")
        .expect("offer a");
        let offer_b = send_dhcp(
            &mut server,
            &v4,
            Duration::ZERO,
            mac_b,
            &TestDhcp::new(mac_b).msg_type(DhcpMessageType::Discover).build(),
        )
        .expect("ok")
        .expect("offer b");
        let ip_a = Ipv4Addr::from(parse_dhcp_reply(&offer_a).1.yiaddr);
        let ip_b = Ipv4Addr::from(parse_dhcp_reply(&offer_b).1.yiaddr);
        assert_ne!(ip_a, ip_b);

        // Minimal clients omitting Server ID when confirming an active offer still get ACK.
        let req_no_sid =
            TestDhcp::new(mac_a).msg_type(DhcpMessageType::Request).requested_ip(ip_a).build();
        let ack = send_dhcp(&mut server, &v4, Duration::ZERO, mac_a, &req_no_sid)
            .expect("ok")
            .expect("ack");
        let (_, ack_hdr, _) = assert_dhcp_msg_type(&ack, DhcpMessageType::Ack);
        assert_eq!(Ipv4Addr::from(ack_hdr.yiaddr), ip_a);
    }

    #[test]
    fn init_reboot_stays_silent_for_unknown_client_on_subnet_even_outside_pool() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let unknown_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x1b];
        for ip in [Ipv4Addr::new(10, 0, 2, 20), Ipv4Addr::new(10, 0, 2, 100)] {
            let reboot = TestDhcp::new(unknown_mac)
                .msg_type(DhcpMessageType::Request)
                .requested_ip(ip)
                .build();
            assert_eq!(
                send_dhcp(&mut server, &v4, Duration::ZERO, unknown_mac, &reboot),
                Ok(None),
                "ip={ip}"
            );
        }
        let off_subnet = TestDhcp::new(unknown_mac)
            .msg_type(DhcpMessageType::Request)
            .requested_ip(Ipv4Addr::new(192, 168, 1, 10))
            .build();
        let nak = send_dhcp(&mut server, &v4, Duration::ZERO, unknown_mac, &off_subnet)
            .expect("ok")
            .expect("nak for off-subnet");
        assert_dhcp_msg_type(&nak, DhcpMessageType::Nak);
    }

    #[test]
    fn client_id_keys_lease_across_mac_change_and_echoes_in_replies() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac_1 = [0x02, 0x00, 0x00, 0x00, 0x00, 0x21];
        let mac_2 = [0x02, 0x00, 0x00, 0x00, 0x00, 0x22];
        let cid_a: &[u8] = &[0xff, 0x11, 0x22, 0x33, 0x44];
        let cid_b: &[u8] = &[0xff, 0x55, 0x66, 0x77, 0x88];

        let offer_1 = send_dhcp(
            &mut server,
            &v4,
            Duration::ZERO,
            mac_1,
            &TestDhcp::new(mac_1).msg_type(DhcpMessageType::Discover).client_id(cid_a).build(),
        )
        .expect("ok")
        .expect("offer 1");
        let (_, offer_hdr, offer_opts) = parse_dhcp_reply(&offer_1);
        let ip_a = Ipv4Addr::from(offer_hdr.yiaddr);
        assert_eq!(
            DhcpOptions::parse(&offer_opts).expect("opts").find(DhcpOption::ClientId),
            Some(cid_a)
        );

        let ack_1 = send_dhcp(
            &mut server,
            &v4,
            Duration::ZERO,
            mac_1,
            &TestDhcp::new(mac_1)
                .msg_type(DhcpMessageType::Request)
                .requested_ip(ip_a)
                .server_id(v4.gateway)
                .client_id(cid_a)
                .build(),
        )
        .expect("ok")
        .expect("ack 1");
        let (_, _, ack_opts) = parse_dhcp_reply(&ack_1);
        assert_eq!(
            DhcpOptions::parse(&ack_opts).expect("opts").find(DhcpOption::ClientId),
            Some(cid_a)
        );

        let offer_2 = send_dhcp(
            &mut server,
            &v4,
            Duration::ZERO,
            mac_2,
            &TestDhcp::new(mac_2).msg_type(DhcpMessageType::Discover).client_id(cid_a).build(),
        )
        .expect("ok")
        .expect("offer 2");
        assert_eq!(Ipv4Addr::from(parse_dhcp_reply(&offer_2).1.yiaddr), ip_a);

        let nak = send_dhcp(
            &mut server,
            &v4,
            Duration::ZERO,
            mac_1,
            &TestDhcp::new(mac_1)
                .msg_type(DhcpMessageType::Request)
                .requested_ip(ip_a)
                .server_id(v4.gateway)
                .client_id(cid_b)
                .build(),
        )
        .expect("ok")
        .expect("nak");
        let (_, _, nak_opts) = assert_dhcp_msg_type(&nak, DhcpMessageType::Nak);
        assert_eq!(
            DhcpOptions::parse(&nak_opts).expect("opts").find(DhcpOption::ClientId),
            Some(cid_b)
        );
    }

    #[test]
    fn init_reboot_acks_own_lease_and_naks_conflicting_ip() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let known_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x1c];
        let leased_ip = lease_ip(&mut server, &v4, Duration::ZERO, known_mac);

        let matching = TestDhcp::new(known_mac)
            .msg_type(DhcpMessageType::Request)
            .requested_ip(leased_ip)
            .build();
        let ack_frame = send_dhcp(&mut server, &v4, Duration::ZERO, known_mac, &matching)
            .expect("ok")
            .expect("ack");
        let (_, ack, _) = assert_dhcp_msg_type(&ack_frame, DhcpMessageType::Ack);
        assert_eq!(Ipv4Addr::from(ack.yiaddr), leased_ip);

        let conflicting = TestDhcp::new(known_mac)
            .msg_type(DhcpMessageType::Request)
            .requested_ip(Ipv4Addr::new(10, 0, 2, 25))
            .build();
        let nak_frame = send_dhcp(&mut server, &v4, Duration::ZERO, known_mac, &conflicting)
            .expect("ok")
            .expect("nak");
        assert_dhcp_msg_type(&nak_frame, DhcpMessageType::Nak);
    }

    #[test]
    fn server_and_decline_message_types_are_ignored() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x0a];
        for kind in [
            DhcpMessageType::Offer,
            DhcpMessageType::Decline,
            DhcpMessageType::Ack,
            DhcpMessageType::Nak,
        ] {
            let pkt = TestDhcp::new(mac).msg_type(kind).build();
            assert_eq!(send_dhcp(&mut server, &v4, Duration::ZERO, mac, &pkt), Ok(None));
        }
    }

    #[test]
    fn request_with_matching_server_id_acks() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x0c];
        let requested = Ipv4Addr::new(10, 0, 2, 16);
        let pkt = TestDhcp::new(mac)
            .msg_type(DhcpMessageType::Request)
            .server_id(v4.gateway)
            .requested_ip(requested)
            .build();

        let ack_frame =
            send_dhcp(&mut server, &v4, Duration::ZERO, mac, &pkt).expect("ok").expect("ack");
        let (eth, _) = EthernetFrame::parse(&ack_frame).expect("eth");
        let (dst_ip, ack, ack_opts) = assert_dhcp_msg_type(&ack_frame, DhcpMessageType::Ack);
        assert_eq!(eth.dst_addr, MacAddr::new(mac));
        assert_eq!(dst_ip, requested);
        assert_eq!(Ipv4Addr::from(ack.yiaddr), requested);
        assert_eq!(
            DhcpOptions::parse(&ack_opts).expect("opts").find(DhcpOption::LeaseTime),
            Some(&LEASE_SECS.to_be_bytes()[..])
        );
    }

    #[test]
    fn non_ethernet_htype_request_is_ignored() {
        const BOOTP_HTYPE_OFFSET: usize = 1;
        const HTYPE_IEEE802: u8 = 6;
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x0d];
        let mut pkt = TestDhcp::new(mac).msg_type(DhcpMessageType::Discover).build();
        pkt[BOOTP_HTYPE_OFFSET] = HTYPE_IEEE802;
        assert_eq!(send_dhcp(&mut server, &v4, Duration::ZERO, mac, &pkt), Ok(None));
    }

    #[test]
    fn release_ignores_mismatched_ciaddr_or_server_id() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac_a = [0x02, 0x00, 0x00, 0x00, 0x00, 0x0e];
        let mac_b = [0x02, 0x00, 0x00, 0x00, 0x00, 0x0f];
        let ip_a = lease_ip(&mut server, &v4, Duration::ZERO, mac_a);

        let stale_ciaddr = TestDhcp::new(mac_a)
            .ciaddr(Ipv4Addr::new(10, 0, 2, 20))
            .msg_type(DhcpMessageType::Release)
            .build();
        assert_eq!(send_dhcp(&mut server, &v4, Duration::ZERO, mac_a, &stale_ciaddr), Ok(None));

        let wrong_sid = TestDhcp::new(mac_a)
            .ciaddr(ip_a)
            .msg_type(DhcpMessageType::Release)
            .server_id(Ipv4Addr::new(10, 0, 2, 99))
            .build();
        assert_eq!(send_dhcp(&mut server, &v4, Duration::ZERO, mac_a, &wrong_sid), Ok(None));

        let hijack = TestDhcp::new(mac_b)
            .msg_type(DhcpMessageType::Request)
            .requested_ip(ip_a)
            .server_id(v4.gateway)
            .build();
        let nak_frame =
            send_dhcp(&mut server, &v4, Duration::ZERO, mac_b, &hijack).expect("ok").expect("nak");
        assert_dhcp_msg_type(&nak_frame, DhcpMessageType::Nak);
    }

    #[test]
    fn init_reboot_stays_silent_for_unknown_client_even_when_ip_is_leased_to_other() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac_a = [0x02, 0x00, 0x00, 0x00, 0x00, 0x31];
        let mac_b = [0x02, 0x00, 0x00, 0x00, 0x00, 0x32];
        let ip_a = lease_ip(&mut server, &v4, Duration::ZERO, mac_a);

        let reboot =
            TestDhcp::new(mac_b).msg_type(DhcpMessageType::Request).requested_ip(ip_a).build();
        assert_eq!(send_dhcp(&mut server, &v4, Duration::ZERO, mac_b, &reboot), Ok(None));
    }

    #[test]
    fn request_naks_contradictory_ciaddr() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x33];
        let leased = lease_ip(&mut server, &v4, Duration::ZERO, mac);
        let other_pool_ip = Ipv4Addr::new(10, 0, 2, 20);

        for (label, req) in [
            (
                "ciaddr_with_server_id",
                TestDhcp::new(mac)
                    .ciaddr(leased)
                    .msg_type(DhcpMessageType::Request)
                    .server_id(v4.gateway)
                    .build(),
            ),
            (
                "ciaddr_mismatched_requested_ip",
                TestDhcp::new(mac)
                    .ciaddr(leased)
                    .msg_type(DhcpMessageType::Request)
                    .requested_ip(other_pool_ip)
                    .build(),
            ),
            (
                "ciaddr_differs_from_active_lease",
                TestDhcp::new(mac).ciaddr(other_pool_ip).msg_type(DhcpMessageType::Request).build(),
            ),
        ] {
            let nak =
                send_dhcp(&mut server, &v4, Duration::ZERO, mac, &req).expect("ok").expect("nak");
            assert_eq!(
                DhcpOptions::parse(&parse_dhcp_reply(&nak).2)
                    .expect("opts")
                    .find(DhcpOption::MessageType),
                Some(&[DhcpMessageType::Nak as u8][..]),
                "{label}"
            );
        }
    }

    #[test]
    fn rediscover_before_lease_expiry_reserves_ip_across_expiry() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac_a = [0x02, 0x00, 0x00, 0x00, 0x00, 0x41];
        let mac_b = [0x02, 0x00, 0x00, 0x00, 0x00, 0x42];
        let ip_a = lease_ip(&mut server, &v4, Duration::ZERO, mac_a);

        let before_expiry = LEASE_DURATION - Duration::from_secs(1);
        let rediscover = TestDhcp::new(mac_a).msg_type(DhcpMessageType::Discover).build();
        let offer = send_dhcp(&mut server, &v4, before_expiry, mac_a, &rediscover)
            .expect("ok")
            .expect("offer");
        assert_eq!(Ipv4Addr::from(parse_dhcp_reply(&offer).1.yiaddr), ip_a);

        let after_expiry = LEASE_DURATION + Duration::from_secs(1);
        let steal = TestDhcp::new(mac_b)
            .msg_type(DhcpMessageType::Request)
            .requested_ip(ip_a)
            .server_id(v4.gateway)
            .build();
        let nak =
            send_dhcp(&mut server, &v4, after_expiry, mac_b, &steal).expect("ok").expect("nak");
        assert_dhcp_msg_type(&nak, DhcpMessageType::Nak);

        let confirm = TestDhcp::new(mac_a)
            .msg_type(DhcpMessageType::Request)
            .requested_ip(ip_a)
            .server_id(v4.gateway)
            .build();
        let ack =
            send_dhcp(&mut server, &v4, after_expiry, mac_a, &confirm).expect("ok").expect("ack");
        let (_, ack_hdr, _) = assert_dhcp_msg_type(&ack, DhcpMessageType::Ack);
        assert_eq!(Ipv4Addr::from(ack_hdr.yiaddr), ip_a);
    }

    #[test]
    fn release_clears_pending_rediscover_offer() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac_a = [0x02, 0x00, 0x00, 0x00, 0x00, 0x43];
        let mac_b = [0x02, 0x00, 0x00, 0x00, 0x00, 0x44];
        let ip_a = lease_ip(&mut server, &v4, Duration::ZERO, mac_a);

        let rediscover = TestDhcp::new(mac_a).msg_type(DhcpMessageType::Discover).build();
        send_dhcp(&mut server, &v4, Duration::from_secs(1), mac_a, &rediscover)
            .expect("ok")
            .expect("offer");
        let release = TestDhcp::new(mac_a).ciaddr(ip_a).msg_type(DhcpMessageType::Release).build();
        assert_eq!(send_dhcp(&mut server, &v4, Duration::from_secs(2), mac_a, &release), Ok(None));

        let claim = TestDhcp::new(mac_b)
            .msg_type(DhcpMessageType::Request)
            .requested_ip(ip_a)
            .server_id(v4.gateway)
            .build();
        let ack = send_dhcp(&mut server, &v4, Duration::from_secs(2), mac_b, &claim)
            .expect("ok")
            .expect("ack");
        let (_, ack_hdr, _) = assert_dhcp_msg_type(&ack, DhcpMessageType::Ack);
        assert_eq!(Ipv4Addr::from(ack_hdr.yiaddr), ip_a);
    }

    #[test]
    fn remove_guest_mac_clears_chaddr_option61_bootp_and_offers() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac_chaddr = [0x02, 0x00, 0x00, 0x00, 0x00, 0x51];
        let mac_cid = [0x02, 0x00, 0x00, 0x00, 0x00, 0x52];
        let mac_bootp = [0x02, 0x00, 0x00, 0x00, 0x00, 0x53];
        let mac_offer = [0x02, 0x00, 0x00, 0x00, 0x00, 0x54];
        let mac_keep_lease = [0x02, 0x00, 0x00, 0x00, 0x00, 0x56];
        let mac_keep_offer = [0x02, 0x00, 0x00, 0x00, 0x00, 0x57];
        let mac_other = [0x02, 0x00, 0x00, 0x00, 0x00, 0x55];
        let cid: &[u8] = &[0xff, 0xaa, 0xbb, 0xcc];

        let ip_chaddr = lease_ip(&mut server, &v4, Duration::ZERO, mac_chaddr);
        let ip_keep_lease = lease_ip(&mut server, &v4, Duration::ZERO, mac_keep_lease);
        let kept_offer = send_dhcp(
            &mut server,
            &v4,
            Duration::ZERO,
            mac_keep_offer,
            &TestDhcp::new(mac_keep_offer).msg_type(DhcpMessageType::Discover).build(),
        )
        .expect("ok")
        .expect("kept offer");
        let ip_keep_offer = Ipv4Addr::from(parse_dhcp_reply(&kept_offer).1.yiaddr);
        let offer_cid = send_dhcp(
            &mut server,
            &v4,
            Duration::ZERO,
            mac_cid,
            &TestDhcp::new(mac_cid).msg_type(DhcpMessageType::Discover).client_id(cid).build(),
        )
        .expect("ok")
        .expect("offer");
        let ip_cid = Ipv4Addr::from(parse_dhcp_reply(&offer_cid).1.yiaddr);
        send_dhcp(
            &mut server,
            &v4,
            Duration::ZERO,
            mac_cid,
            &TestDhcp::new(mac_cid)
                .msg_type(DhcpMessageType::Request)
                .requested_ip(ip_cid)
                .server_id(v4.gateway)
                .client_id(cid)
                .build(),
        )
        .expect("ok")
        .expect("ack");
        let bootp_reply = send_dhcp(
            &mut server,
            &v4,
            Duration::ZERO,
            mac_bootp,
            &TestDhcp::new(mac_bootp).build(),
        )
        .expect("ok")
        .expect("bootp");
        let ip_bootp = Ipv4Addr::from(parse_dhcp_reply(&bootp_reply).1.yiaddr);
        let offer_only = send_dhcp(
            &mut server,
            &v4,
            Duration::ZERO,
            mac_offer,
            &TestDhcp::new(mac_offer).msg_type(DhcpMessageType::Discover).build(),
        )
        .expect("ok")
        .expect("offer");
        let ip_offer = Ipv4Addr::from(parse_dhcp_reply(&offer_only).1.yiaddr);

        for mac in [mac_chaddr, mac_cid, mac_bootp, mac_offer] {
            server.remove_guest_mac(MacAddr::new(mac));
        }

        for ip in [ip_chaddr, ip_cid, ip_bootp, ip_offer] {
            let claim = TestDhcp::new(mac_other)
                .msg_type(DhcpMessageType::Request)
                .requested_ip(ip)
                .server_id(v4.gateway)
                .build();
            let ack = send_dhcp(&mut server, &v4, Duration::ZERO, mac_other, &claim)
                .expect("ok")
                .expect("ack");
            let (_, ack_hdr, _) = assert_dhcp_msg_type(&ack, DhcpMessageType::Ack);
            assert_eq!(Ipv4Addr::from(ack_hdr.yiaddr), ip, "ip={ip}");
        }
        // Unremoved guest lease and offer must survive.
        for ip in [ip_keep_lease, ip_keep_offer] {
            let steal = TestDhcp::new(mac_other)
                .msg_type(DhcpMessageType::Request)
                .requested_ip(ip)
                .server_id(v4.gateway)
                .build();
            let nak = send_dhcp(&mut server, &v4, Duration::ZERO, mac_other, &steal)
                .expect("ok")
                .expect("unremoved binding must stay protected");
            assert_dhcp_msg_type(&nak, DhcpMessageType::Nak);
        }
    }

    #[test]
    fn request_rejects_out_of_pool_missing_target_and_renew_option50() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x60];

        for (label, pkt) in [
            (
                "selecting_gateway",
                TestDhcp::new(mac)
                    .msg_type(DhcpMessageType::Request)
                    .requested_ip(v4.gateway)
                    .server_id(v4.gateway)
                    .build(),
            ),
            (
                "selecting_above_pool",
                TestDhcp::new(mac)
                    .msg_type(DhcpMessageType::Request)
                    .requested_ip(Ipv4Addr::new(10, 0, 2, 100))
                    .server_id(v4.gateway)
                    .build(),
            ),
            (
                "renewing_outside_pool",
                TestDhcp::new(mac)
                    .ciaddr(Ipv4Addr::new(10, 0, 2, 100))
                    .msg_type(DhcpMessageType::Request)
                    .build(),
            ),
            (
                "missing_ciaddr_and_option50",
                TestDhcp::new(mac).msg_type(DhcpMessageType::Request).server_id(v4.gateway).build(),
            ),
            (
                "renewing_with_option50_same_as_ciaddr",
                TestDhcp::new(mac)
                    .ciaddr(Ipv4Addr::new(10, 0, 2, 16))
                    .msg_type(DhcpMessageType::Request)
                    .requested_ip(Ipv4Addr::new(10, 0, 2, 16))
                    .build(),
            ),
        ] {
            let nak =
                send_dhcp(&mut server, &v4, Duration::ZERO, mac, &pkt).expect("ok").expect(label);
            assert_dhcp_msg_type(&nak, DhcpMessageType::Nak);
        }
    }

    #[test]
    fn offer_exceeding_min_bootp_length_preserves_long_client_id() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x66];
        let long_cid = [0xaa; 100];
        let discover =
            TestDhcp::new(mac).msg_type(DhcpMessageType::Discover).client_id(&long_cid).build();
        assert!(discover.len() > DHCP_MIN_REPLY_LEN);
        let offer = send_dhcp(&mut server, &v4, Duration::ZERO, mac, &discover)
            .expect("ok")
            .expect("long offer");
        let (_, _, opts) = assert_dhcp_msg_type(&offer, DhcpMessageType::Offer);
        assert_eq!(
            DhcpOptions::parse(&opts).expect("opts").find(DhcpOption::ClientId),
            Some(long_cid.as_slice())
        );
    }

    #[test]
    fn renewal_extends_lease_expiry_past_initial_duration() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac_a = [0x02, 0x00, 0x00, 0x00, 0x00, 0x61];
        let mac_b = [0x02, 0x00, 0x00, 0x00, 0x00, 0x62];
        let ip_a = lease_ip(&mut server, &v4, Duration::ZERO, mac_a);

        let renew = TestDhcp::new(mac_a).ciaddr(ip_a).msg_type(DhcpMessageType::Request).build();
        let ack = send_dhcp(&mut server, &v4, LEASE_DURATION / 2, mac_a, &renew)
            .expect("ok")
            .expect("ack");
        assert_dhcp_msg_type(&ack, DhcpMessageType::Ack);

        let steal = TestDhcp::new(mac_b)
            .msg_type(DhcpMessageType::Request)
            .requested_ip(ip_a)
            .server_id(v4.gateway)
            .build();
        let nak =
            send_dhcp(&mut server, &v4, LEASE_DURATION + Duration::from_secs(1), mac_b, &steal)
                .expect("ok")
                .expect("renewed lease still held");
        assert_dhcp_msg_type(&nak, DhcpMessageType::Nak);
    }

    #[test]
    fn decline_for_other_ip_preserves_own_lease_and_leaves_target_claimable() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac_a = [0x02, 0x00, 0x00, 0x00, 0x00, 0x63];
        let mac_b = [0x02, 0x00, 0x00, 0x00, 0x00, 0x64];
        let ip_a = lease_ip(&mut server, &v4, Duration::ZERO, mac_a);
        let other_ip = Ipv4Addr::new(10, 0, 2, 17);

        let wrong_decline = TestDhcp::new(mac_a)
            .msg_type(DhcpMessageType::Decline)
            .server_id(v4.gateway)
            .requested_ip(other_ip)
            .build();
        assert_eq!(
            send_dhcp(&mut server, &v4, Duration::from_secs(1), mac_a, &wrong_decline),
            Ok(None)
        );

        // Own lease remains intact and `other_ip` is not quarantined.
        let steal_a = TestDhcp::new(mac_b)
            .msg_type(DhcpMessageType::Request)
            .requested_ip(ip_a)
            .server_id(v4.gateway)
            .build();
        let nak = send_dhcp(&mut server, &v4, Duration::from_secs(2), mac_b, &steal_a)
            .expect("ok")
            .expect("own lease preserved");
        assert_dhcp_msg_type(&nak, DhcpMessageType::Nak);

        let claim_other = TestDhcp::new(mac_b)
            .msg_type(DhcpMessageType::Request)
            .requested_ip(other_ip)
            .server_id(v4.gateway)
            .build();
        let ack = send_dhcp(&mut server, &v4, Duration::from_secs(2), mac_b, &claim_other)
            .expect("ok")
            .expect("other IP not quarantined");
        assert_eq!(
            Ipv4Addr::from(assert_dhcp_msg_type(&ack, DhcpMessageType::Ack).1.yiaddr),
            other_ip
        );
    }

    #[test]
    fn decline_clears_rediscover_offer_and_quarantines_ip_for_lease_duration() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac_a = [0x02, 0x00, 0x00, 0x00, 0x00, 0x67];
        let mac_b = [0x02, 0x00, 0x00, 0x00, 0x00, 0x68];
        let ip_a = lease_ip(&mut server, &v4, Duration::ZERO, mac_a);

        let t_decline = Duration::from_secs(10);
        let _ = send_dhcp(
            &mut server,
            &v4,
            t_decline,
            mac_a,
            &TestDhcp::new(mac_a).msg_type(DhcpMessageType::Discover).build(),
        )
        .expect("ok")
        .expect("rediscover offer");
        let decline = TestDhcp::new(mac_a)
            .msg_type(DhcpMessageType::Decline)
            .server_id(v4.gateway)
            .requested_ip(ip_a)
            .build();
        assert_eq!(send_dhcp(&mut server, &v4, t_decline, mac_a, &decline), Ok(None));

        // Both lease and pending rediscover offer were removed, so INIT-REBOOT stays silent.
        let reboot =
            TestDhcp::new(mac_a).msg_type(DhcpMessageType::Request).requested_ip(ip_a).build();
        assert_eq!(
            send_dhcp(&mut server, &v4, t_decline + Duration::from_secs(1), mac_a, &reboot),
            Ok(None)
        );

        // Quarantine outlives OFFER_HOLD_DURATION and clears at LEASE_DURATION.
        let req_declined = TestDhcp::new(mac_b)
            .msg_type(DhcpMessageType::Request)
            .requested_ip(ip_a)
            .server_id(v4.gateway)
            .build();
        let nak = send_dhcp(
            &mut server,
            &v4,
            t_decline + LEASE_DURATION - Duration::from_secs(1),
            mac_b,
            &req_declined,
        )
        .expect("ok")
        .expect("declined IP stays quarantined past offer hold");
        assert_dhcp_msg_type(&nak, DhcpMessageType::Nak);

        let ack = send_dhcp(&mut server, &v4, t_decline + LEASE_DURATION, mac_b, &req_declined)
            .expect("ok")
            .expect("quarantine expires at LEASE_DURATION");
        assert_eq!(Ipv4Addr::from(assert_dhcp_msg_type(&ack, DhcpMessageType::Ack).1.yiaddr), ip_a);
    }

    #[test]
    fn pending_offer_expires_after_offer_hold_duration() {
        let v4 = Ipv4Config::default();
        let mut server = DhcpServer::default();
        let mac_a = [0x02, 0x00, 0x00, 0x00, 0x00, 0x69];
        let mac_b = [0x02, 0x00, 0x00, 0x00, 0x00, 0x6a];

        let offer_a = send_dhcp(
            &mut server,
            &v4,
            Duration::ZERO,
            mac_a,
            &TestDhcp::new(mac_a).msg_type(DhcpMessageType::Discover).build(),
        )
        .expect("ok")
        .expect("offer");
        let offered_ip = Ipv4Addr::from(parse_dhcp_reply(&offer_a).1.yiaddr);

        let claim = TestDhcp::new(mac_b)
            .msg_type(DhcpMessageType::Request)
            .requested_ip(offered_ip)
            .server_id(v4.gateway)
            .build();
        let nak = send_dhcp(
            &mut server,
            &v4,
            OFFER_HOLD_DURATION - Duration::from_secs(1),
            mac_b,
            &claim,
        )
        .expect("ok")
        .expect("offer still active before OFFER_HOLD_DURATION");
        assert_dhcp_msg_type(&nak, DhcpMessageType::Nak);

        let ack = send_dhcp(&mut server, &v4, OFFER_HOLD_DURATION, mac_b, &claim)
            .expect("ok")
            .expect("offer expired at OFFER_HOLD_DURATION");
        assert_eq!(
            Ipv4Addr::from(assert_dhcp_msg_type(&ack, DhcpMessageType::Ack).1.yiaddr),
            offered_ip
        );
    }

    #[test]
    fn ingress_option_and_bootp_exhaustion_guards_hold() {
        let v4 = Ipv4Config::default();
        let no_dhcp = Ipv4Config { dhcp: None, ..Ipv4Config::default() };
        let mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x65];
        let mut server = DhcpServer::default();
        assert_eq!(
            send_dhcp(&mut server, &no_dhcp, Duration::ZERO, mac, &TestDhcp::new(mac).build()),
            Err(DropReason::UnsupportedProtocol)
        );
        assert_eq!(
            send_dhcp(&mut server, &v4, Duration::ZERO, mac, &[0u8; 200]),
            Err(DropReason::MalformedFrame)
        );

        let mut reply_op = TestDhcp::new(mac).build();
        reply_op[0] = BootpOp::Reply as u8;
        assert_eq!(send_dhcp(&mut server, &v4, Duration::ZERO, mac, &reply_op), Ok(None));

        let mut bad_hlen = TestDhcp::new(mac).build();
        bad_hlen[2] = 4;
        assert_eq!(
            send_dhcp(&mut server, &v4, Duration::ZERO, mac, &bad_hlen),
            Err(DropReason::MalformedFrame)
        );

        let with_raw_opts = |opts: &[u8]| {
            let mut pkt = TestDhcp::new(mac).build_header();
            pkt.extend_from_slice(&DHCP_MAGIC_COOKIE);
            pkt.extend_from_slice(opts);
            pkt
        };
        for (label, opts, expected) in [
            ("msg_type_len_2", &[53u8, 2, 1, 0, 255][..], Err(DropReason::MalformedFrame)),
            ("client_id_len_1", &[53, 1, 1, 61, 1, 7, 255], Err(DropReason::MalformedFrame)),
            ("request_bad_req_ip", &[53, 1, 3, 50, 2, 10, 0, 255], Err(DropReason::MalformedFrame)),
            ("release_bad_sid", &[53, 1, 7, 54, 2, 10, 0, 255], Err(DropReason::MalformedFrame)),
            ("decline_bad_sid", &[53, 1, 4, 54, 2, 10, 0, 255], Err(DropReason::MalformedFrame)),
            (
                "decline_bad_req_ip",
                &[53, 1, 4, 54, 4, 10, 0, 2, 2, 50, 2, 10, 0, 255],
                Err(DropReason::MalformedFrame),
            ),
            ("decline_wrong_sid", &[53, 1, 4, 54, 4, 10, 0, 2, 99, 255], Ok(None)),
            ("decline_missing_req_ip", &[53, 1, 4, 54, 4, 10, 0, 2, 2, 255], Ok(None)),
        ] {
            assert_eq!(
                send_dhcp(&mut server, &v4, Duration::ZERO, mac, &with_raw_opts(opts)),
                expected,
                "{label}"
            );
        }

        // Legacy BOOTP reports SessionLimitReached when pool is exhausted.
        for i in 1..=DHCP_POOL_SIZE {
            let bootp_mac = [0x02, 0x00, 0x00, 0x00, 0x70, i];
            assert!(
                send_dhcp(
                    &mut server,
                    &v4,
                    Duration::ZERO,
                    bootp_mac,
                    &TestDhcp::new(bootp_mac).build()
                )
                .expect("ok")
                .is_some()
            );
        }
        let extra = [0x02, 0x00, 0x00, 0x00, 0x70, 0xff];
        assert_eq!(
            send_dhcp(&mut server, &v4, Duration::ZERO, extra, &TestDhcp::new(extra).build()),
            Err(DropReason::SessionLimitReached)
        );
    }
}
