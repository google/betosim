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

use std::{
    collections::HashMap,
    net::Ipv6Addr,
    sync::{Arc, Mutex},
    time::Duration,
};

use actor_framework::ResourceActor;
use ap_actor::{
    ApActor, ApClient, ApDownlinkFrame,
    ffi::{DigestType, Hmac, Pbkdf2HmacSha1},
};
use bytes::Bytes;
use common::util::netsim_logger::{ErrorStatsLayer, ErrorStatsTable};
use device_actor::DeviceActor;
use device_api::{DeviceAction, DeviceId};
use netsim_model::{ChipClient, ChipCreate, ChipId, ChipUpdate, PoseUpdate, Position};
use netsim_packets::{
    ActionHeader, AssociationResponseFixedFields, BeaconFixedFields, DHCP_SERVER_PORT, DataSubType,
    EAP_CODE_REQUEST, EAP_TYPE_IDENTITY, EAPOL_KEY_DESC_TYPE_RSN, EAPOL_TYPE_KEY,
    EAPOL_TYPE_PACKET, EAPOL_TYPE_START, EAPOL_VERSION, EapHeader, EapolHeader, EapolKeyFrame,
    EthernetFrame, FineTimingMeasurement, FrameControl, FrameDirection, FrameType, HwsimAttrSet,
    HwsimCmd, HwsimFrame, HwsimMsg, HwsimMsgHdr, IP_P_ICMPV6, IP_P_UDP, Icmpv6Header, Icmpv6Type,
    IeIterator, Ieee80211, Ieee80211ToAp, Ipv4Header, Ipv6Header, LlcSnapHeader, MacAddr,
    MacAddress, MacHeader3Addr, NDP_HOP_LIMIT, NlMsgHdr, PacketBuilder, RouterAdvertisement,
    SIFS_DURATION_PICOSECONDS, SequenceControl, TxRate, UdpHeader, category,
    decode_timestamp_48bit, ether_type, management_subtype, p2p, public_action, tags, write_ie,
};
use slirp_actor::SlirpActor;
use tokio::{sync::mpsc, time::Instant};
use tokio_stream::wrappers::{ReceiverStream, UnboundedReceiverStream};
use tracing::{error, info, warn};
use tracing_subscriber::{Layer, layer::SubscriberExt};
use wifi::create_hwsim_msg_from_frame;
use wifi_actor::WifiActor;
use zerocopy::{FromBytes, IntoBytes};

use crate::hwsim_helper::*;

pub const AP_BSSID: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x00];
pub const TEST_AP_PERM_MAC: [u8; 6] = [0x42, 0x00, 0x00, 0x03, 0xe9, 0x00];
/// RFC 2464 Ethernet mapping for the IPv6 link-local all-nodes multicast group.
pub const ALL_NODES_MULTICAST_MAC: [u8; 6] = [0x33, 0x33, 0x00, 0x00, 0x00, 0x01];
/// RFC 4291 link-local all-nodes multicast address (`ff02::1`).
pub const ALL_NODES_MULTICAST_IPV6: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);
const IPV6_VERSION: u8 = 6;
const ICMPV6_CODE_NONE: u8 = 0;
const HWSIM_TX_STAT_ACK: u32 = 1 << 2;

#[derive(Clone, Copy, Debug)]
pub struct TestApId(u32);

impl TestApId {
    pub const fn new(id: u32) -> Self {
        Self(id)
    }
}

struct LogCaptureLayer {
    logs: Arc<Mutex<Vec<(tracing::Level, String)>>>,
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for LogCaptureLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let metadata = event.metadata();
        let level = *metadata.level();
        let is_error = level == tracing::Level::ERROR;
        let is_lifecycle_info =
            level == tracing::Level::INFO && metadata.target() == "wifi_actor::lifecycle";
        if is_error || is_lifecycle_info {
            struct Visitor(String);
            impl tracing::field::Visit for Visitor {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    if !self.0.is_empty() {
                        self.0.push(' ');
                    }
                    use std::fmt::Write;
                    let _ = write!(self.0, "{}: {:?}", field.name(), value);
                }
            }
            let mut visitor = Visitor(String::new());
            event.record(&mut visitor);
            self.logs.lock().unwrap().push((level, visitor.0));
        }
    }
}

pub struct ChipChannels {
    pub id: u32,
    pub mac: [u8; 6],
    pub stream_rx: mpsc::Receiver<Bytes>, // Output from Actor (Source)
    pub sink_tx: mpsc::Sender<Bytes>,     // Input to Actor (Sink)
}

pub async fn recv_next_tx_info_ack(chip: &mut ChipChannels) -> bool {
    let timeout = tokio::time::sleep(std::time::Duration::from_secs(3));
    tokio::pin!(timeout);

    loop {
        tokio::select! {
            Some(bytes) = chip.stream_rx.recv() => {
                if let Ok(hwsim_msg) = netsim_packets::HwsimMsg::decode_full(&bytes)
                    && hwsim_msg.hwsim_hdr.hwsim_cmd == netsim_packets::HwsimCmd::TxInfoFrame
                    && let Ok(attrs) = netsim_packets::HwsimAttrSet::parse(&hwsim_msg.attributes)
                    && let Some(flags) = attrs.flags
                {
                    return (flags & HWSIM_TX_STAT_ACK) != 0;
                }
            }
            () = &mut timeout => {
                panic!("Timeout waiting for TxInfoFrame on chip {}", chip.id);
            }
        }
    }
}

fn is_ap_beacon(ieee: &Ieee80211, bssid: MacAddress) -> bool {
    ieee.is_mgmt()
        && ieee.stype() == management_subtype::BEACON
        && ieee.get_source() == bssid
        && ieee.get_bssid() == Some(bssid)
}

/// Matches unencrypted, unsolicited all-nodes IPv6 Router Advertisements
/// (RFC 4861) forwarded from `bssid`. Source MAC is unchecked because C
/// libslirp and native Rust slirp use different gateway MAC addresses.
fn is_ap_unsolicited_ipv6_ra(ieee: &Ieee80211, bssid: MacAddress) -> bool {
    if !ieee.is_payload_bearing_data()
        || !ieee.is_from_ds()
        || ieee.is_to_ds()
        || ieee.needs_decryption()
        || ieee.get_bssid() != Some(bssid)
        || ieee.get_destination() != MacAddress::new(ALL_NODES_MULTICAST_MAC)
    {
        return false;
    }
    let Ok(eth_bytes) = ieee.to_ieee8023() else {
        return false;
    };
    let Some((eth, ip_bytes)) = EthernetFrame::parse(&eth_bytes) else {
        return false;
    };
    if eth.ethertype.get() != ether_type::IPV6 {
        return false;
    }
    let Some((ipv6, icmp_bytes)) = Ipv6Header::parse(ip_bytes) else {
        return false;
    };
    // Ipv6Header::parse clamps truncated payloads instead of returning None.
    if ipv6.version() != IPV6_VERSION
        || usize::from(ipv6.payload_length.get()) != icmp_bytes.len()
        || ipv6.next_header != IP_P_ICMPV6
        || ipv6.hop_limit != NDP_HOP_LIMIT
        || !Ipv6Addr::from(ipv6.source_addr).is_unicast_link_local()
        || Ipv6Addr::from(ipv6.dest_addr) != ALL_NODES_MULTICAST_IPV6
    {
        return false;
    }
    let Some((icmp, ra_body)) = Icmpv6Header::parse(icmp_bytes) else {
        return false;
    };
    icmp.icmpv6_type == Icmpv6Type::RouterAdvertisement as u8
        && icmp.icmpv6_code == ICMPV6_CODE_NONE
        && RouterAdvertisement::parse(ra_body).is_some()
}

#[derive(Clone, Copy, Debug)]
enum ApFrameFilter {
    BeaconsOnly([u8; 6]),
    Background([u8; 6]),
}

impl ApFrameFilter {
    fn matches(self, msg: &HwsimMsg) -> bool {
        let (ap_bssid, allow_ra) = match self {
            Self::BeaconsOnly(bssid) => (bssid, false),
            Self::Background(bssid) => (bssid, true),
        };
        let bssid = MacAddress::new(ap_bssid);
        msg.hwsim_hdr.hwsim_cmd == HwsimCmd::Frame
            && HwsimFrame::parse(msg).is_ok_and(|frame| {
                is_ap_beacon(&frame.ieee80211, bssid)
                    || (allow_ra && is_ap_unsolicited_ipv6_ra(&frame.ieee80211, bssid))
            })
    }

    const fn expected_desc(self) -> &'static str {
        match self {
            Self::BeaconsOnly(_) => "only AP beacons",
            Self::Background(_) => "only AP beacons or unencrypted unsolicited IPv6 RAs",
        }
    }
}

/// Returns whether `msg` is a beacon or unencrypted, unsolicited IPv6 Router
/// Advertisement from `ap_bssid`.
pub fn is_ap_background_frame(msg: &HwsimMsg, ap_bssid: [u8; 6]) -> bool {
    ApFrameFilter::Background(ap_bssid).matches(msg)
}

async fn recv_next_hwsim_msg_skipping_ap_background(
    chip: &mut ChipChannels,
    skip_ap_background: Option<[u8; 6]>,
    context: &str,
) -> HwsimMsg {
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let pkt_bytes = chip
                .stream_rx
                .recv()
                .await
                .unwrap_or_else(|| panic!("stream closed while waiting for {context}"));
            let msg = HwsimMsg::decode_full(&pkt_bytes)
                .unwrap_or_else(|e| panic!("Failed to decode HwsimMsg for {context}: {e:?}"));
            if skip_ap_background.is_some_and(|bssid| is_ap_background_frame(&msg, bssid)) {
                continue;
            }
            return msg;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("Timeout waiting for {context} on chip {}", chip.id))
}

async fn recv_next_hwsim_msg(chip: &mut ChipChannels, context: &str) -> HwsimMsg {
    recv_next_hwsim_msg_skipping_ap_background(chip, None, context).await
}

/// Requires the immediate next non-ignored frame to be `TxInfoFrame` so tests
/// verify the ACK precedes FTM responses (unlike `recv_next_tx_info_ack`).
async fn recv_tx_info_acked_skipping_ap_background(
    chip: &mut ChipChannels,
    skip_ap_background: Option<[u8; 6]>,
    context: &str,
) -> bool {
    let hwsim_msg =
        recv_next_hwsim_msg_skipping_ap_background(chip, skip_ap_background, context).await;
    assert_eq!(hwsim_msg.hwsim_hdr.hwsim_cmd, HwsimCmd::TxInfoFrame, "Expected TxInfoFrame");
    let attrs = HwsimAttrSet::parse(&hwsim_msg.attributes).expect("Failed to parse attributes");
    (attrs.flags.expect("Expected flags attribute in TxInfoFrame") & HWSIM_TX_STAT_ACK) != 0
}

async fn recv_tx_info_acked(chip: &mut ChipChannels, context: &str) -> bool {
    recv_tx_info_acked_skipping_ap_background(chip, None, context).await
}

fn decode_ftm_response(frame: &[u8], context: &str) -> (MacHeader3Addr, FineTimingMeasurement) {
    let (mac, action_payload) =
        MacHeader3Addr::read_from_prefix(frame).expect("Valid 802.11 header");
    let (action_hdr, ftm_bytes) =
        ActionHeader::ref_from_prefix(action_payload).expect("Valid Action header");
    assert_eq!(action_hdr.category, category::PUBLIC, "Expected category PUBLIC for {context}");
    assert_eq!(
        action_hdr.action,
        public_action::FINE_TIMING_MEASUREMENT,
        "Expected FINE_TIMING_MEASUREMENT for {context}"
    );
    let (ftm, _rest) = FineTimingMeasurement::ref_from_prefix(ftm_bytes).expect("Valid FTM frame");
    (mac, *ftm)
}

pub struct World {
    pub wifi_client: wifi_actor::WifiClient,
    pub ap_client: ApClient,
    pub chips: Vec<ChipChannels>,
    raw_chips: HashMap<u32, ChipChannels>,
    mock_gateway: Option<MockGateway>,
    // Injector for AP packets
    pub ap_injector: mpsc::UnboundedSender<ApDownlinkFrame>,
    pub device_action_rx: mpsc::UnboundedReceiver<DeviceAction>,
    pub baseline_stats: Option<netsim_proto::stats::WifiStats>,
    pub mock_clock: std::sync::Arc<wifi_actor::MockClock>,
    pub shared_keys: std::sync::Arc<ap_actor::SharedKeyStore>,
    pub error_stats: std::sync::Arc<ErrorStatsTable>,
    lifecycle_and_error_logs: Arc<Mutex<Vec<(tracing::Level, String)>>>,
    host_mdns_addr: Option<std::net::SocketAddr>,
    #[cfg(target_os = "linux")]
    pub gateway_downlink_tx: Option<mpsc::UnboundedSender<Bytes>>,
}

pub const WIFI_CHANNEL_1_FREQ_MHZ: u32 = 2412;
pub const WIFI_CHANNEL_6_FREQ_MHZ: u32 = 2437;
pub const WIFI_CHANNEL_11_FREQ_MHZ: u32 = 2462;
pub const WIFI_CHANNEL_36_FREQ_MHZ: u32 = 5180;
pub const BROADCAST_MAC: [u8; 6] = [0xFF; 6];
pub const P2P_GROUP_CAP_NONE: u8 = 0x00;
pub const P2P_GROUP_CAP_GO: u8 = 0x01;
const TEST_AP_ID: TestApId = TestApId::new(1001);
const P2P_ATTR_CAPABILITY: u8 = 2;
const P2P_CAP_ATTR_LEN: u8 = 2;
const P2P_DEV_CAP_NONE: u8 = 0x00;
const P2P_ATTR_LISTEN_CHANNEL: u8 = 6;
const P2P_LISTEN_CH_ATTR_LEN: u8 = 5;
const P2P_LISTEN_COUNTRY: [u8; 3] = [b'X', b'X', 0x04];
const P2P_OPERATING_CLASS_24GHZ: u8 = 81;
const P2P_TEST_BSSID: [u8; 6] = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
const LLC_SNAP_IPV4_HEADER: [u8; 8] = [0xAA, 0xAA, 0x03, 0x00, 0x00, 0x00, 0x08, 0x00];
const HOSTED_AP_QOS_DATA_PAYLOAD: [u8; 2] = [0x01, 0x02];
const FTM_TRIGGER_STOP: u8 = 0;
const FTM_TRIGGER_START: u8 = 1;
const FC_TYPE_SHIFT: u16 = 2;
const FC_SUBTYPE_SHIFT: u16 = 4;
const FC_TO_DS_BIT: u16 = 1 << 8;
const FC_FROM_DS_BIT: u16 = 1 << 9;
pub const FC_PROTECTED_BIT: u16 = 1 << 14;
const RTM_NEWLINK: u16 = 16;
const QOS_CTRL_EMPTY: [u8; 2] = [0x00, 0x00];
pub const TEST_PTK_KEY: [u8; 16] = [0x42; 16];
pub const WRONG_PTK_KEY: [u8; 16] = [0x99; 16];
const GATEWAY_DEST_MAC: [u8; 6] = [0x00, 0x00, 0x00, 0x00, 0x00, 0xFE];
const PAE_GROUP_DEST_MAC: [u8; 6] = [0x01, 0x80, 0xC2, 0x00, 0x00, 0x03];
const KEY_INFO_M2: u16 = 0x010A;
const PBKDF2_ITERATIONS: u32 = 4096;
const PMK_LEN: usize = 32;
const PTK_BITS: usize = 384;
const KCK_LEN: usize = 16;
const WPA_SNONCE: [u8; 32] = [0x33; 32];

pub fn build_p2p_mgmt_frame(
    subtype: u8,
    dst: [u8; 6],
    src: [u8; 6],
    bssid: [u8; 6],
    body: &[u8],
) -> Ieee80211 {
    let header = MacHeader3Addr::new(
        FrameControl::new(u16::from(subtype) << FC_SUBTYPE_SHIFT),
        0,
        MacAddress::new(dst),
        MacAddress::new(src),
        MacAddress::new(bssid),
        SequenceControl::new(0),
    );
    let raw = [header.as_bytes(), body].concat();
    Ieee80211::decode(&raw).unwrap()
}

fn build_p2p_ie(attrs: &[u8]) -> Vec<u8> {
    let len = u8::try_from(p2p::OUI.len() + 1 + attrs.len()).unwrap();
    [&[tags::VENDOR_SPECIFIC, len][..], &p2p::OUI, &[p2p::OUI_TYPE], attrs].concat()
}

fn build_p2p_mgmt_with_fixed_params_body(group_cap: u8) -> Vec<u8> {
    let cap_attr = [P2P_ATTR_CAPABILITY, P2P_CAP_ATTR_LEN, 0, P2P_DEV_CAP_NONE, group_cap];
    [&[0u8; size_of::<BeaconFixedFields>()][..], &build_p2p_ie(&cap_attr)].concat()
}

fn build_3addr_ieee_frame(
    [addr1, addr2, addr3]: [MacAddress; 3],
    frame_type: FrameType,
    subtype: u8,
    fc_flags: u16,
    body: &[u8],
) -> Ieee80211 {
    let fc_val = ((frame_type as u16) << FC_TYPE_SHIFT)
        | (u16::from(subtype) << FC_SUBTYPE_SHIFT)
        | fc_flags;
    let header = MacHeader3Addr::new(
        FrameControl::new(fc_val),
        0,
        addr1,
        addr2,
        addr3,
        SequenceControl::new(0),
    );
    Ieee80211::decode(&[header.as_bytes(), body].concat())
        .expect("Failed to decode 3-addr Ieee80211 frame")
}

pub struct Raw3AddrDataFrame<'a> {
    pub direction: FrameDirection,
    pub protected: bool,
    pub addrs: [[u8; 6]; 3],
    pub payload: &'a [u8],
}

impl World {
    pub async fn new() -> Self {
        Self::new_internal(None).await
    }

    pub async fn new_with_gateway(gateway: Box<dyn wifi_actor::GatewayTrait>) -> Self {
        Self::new_internal(Some(gateway)).await
    }

    pub async fn new_with_mock_gateway() -> Self {
        let gw = MockGateway::new();
        let mut world = Self::new_internal(Some(Box::new(gw.clone()))).await;
        world.mock_gateway = Some(gw);
        world
    }

    pub async fn new_with_mock_gateway_error_stats() -> Self {
        let gw = MockGateway::new();
        let mut world = Self::new_internal_with_error_stats(Some(Box::new(gw.clone())), true).await;
        world.mock_gateway = Some(gw);
        world
    }

    #[cfg(target_os = "linux")]
    pub async fn new_with_tap_gateway() -> Self {
        let (harness, downlink_tx) = TapDownlinkHarness::new();
        let mut world = Self::new_with_gateway(Box::new(harness)).await;
        world.gateway_downlink_tx = Some(downlink_tx);
        world
    }

    pub async fn given_mock_gateway_world() -> (Self, MockGateway, u32) {
        let mock_gateway = MockGateway::new();
        let mut world = Self::new_with_gateway(Box::new(mock_gateway.clone())).await;
        world.given_an_ap().await;
        let chip_id = world.given_a_chip(1).await;
        mock_gateway.clear();
        (world, mock_gateway, chip_id)
    }

    async fn new_internal(gateway: Option<Box<dyn wifi_actor::GatewayTrait>>) -> Self {
        Self::new_internal_with_error_stats(gateway, false).await
    }

    pub async fn with_error_stats() -> Self {
        Self::new_internal_with_error_stats(None, true).await
    }

    pub async fn new_with_host_mdns_forwarder() -> Self {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind loopback host mDNS socket");
        let addr = socket.local_addr().expect("Failed to read loopback mDNS local_addr");
        let mut world = Self::new_internal_with_options(None, false, Some(socket)).await;
        world.host_mdns_addr = Some(addr);
        world
    }

    #[cfg(target_os = "linux")]
    pub async fn with_tap_gateway_error_stats() -> Self {
        let (harness, downlink_tx) = TapDownlinkHarness::new();
        let mut world = Self::new_internal_with_error_stats(Some(Box::new(harness)), true).await;
        world.gateway_downlink_tx = Some(downlink_tx);
        world
    }

    async fn new_internal_with_error_stats(
        gateway: Option<Box<dyn wifi_actor::GatewayTrait>>,
        record_error_stats: bool,
    ) -> Self {
        Self::new_internal_with_options(gateway, record_error_stats, None).await
    }

    async fn new_internal_with_options(
        gateway: Option<Box<dyn wifi_actor::GatewayTrait>>,
        record_error_stats: bool,
        host_mdns_socket: Option<tokio::net::UdpSocket>,
    ) -> Self {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        // Setup dependencies
        let slirp_actor_impl = SlirpActor::new(Default::default(), None, None).await;
        let (slirp_runner, slirp_client) = slirp_actor::new();
        tokio::spawn(slirp_runner.run(slirp_actor_impl));

        let shared_keys = Arc::new(ap_actor::SharedKeyStore::new());
        let ap_actor_impl = ApActor::new(shared_keys.clone());

        let (ap_runner, ap_client_base) = ResourceActor::new(32);
        tokio::spawn(ap_runner.run(ap_actor_impl));

        // Test DeviceClient
        let (device_tx, device_rx) = mpsc::unbounded_channel();
        // Create a Mock Device Client to verify that WifiActor interacts with
        // DeviceActor correctly.
        let mut mock_device = actor_framework::MockActorClient::<DeviceActor>::new();

        // Forward all DeviceActions to the channel for verification.
        // We need to define a closure that sets up the mock behavior, because clone_box
        // needs to return a NEW mock with the SAME behavior.
        let device_tx_clone = device_tx.clone();
        let setup_mock = move |mock: &mut actor_framework::MockActorClient<DeviceActor>| {
            let tx = device_tx_clone.clone();
            mock.expect_perform_action().returning(move |_id, action| {
                let _ = tx.send(action);
                Ok(device_api::DeviceActionResult::Success)
            });
        };

        // Apply setup to the initial mock
        setup_mock(&mut mock_device);

        // Handle clone_box: Return a new mock with the same setup
        let tx_for_clone = device_tx.clone();
        mock_device.expect_clone_box().returning(move || {
            let mut new_mock = actor_framework::MockActorClient::<DeviceActor>::new();
            let tx = tx_for_clone.clone();
            new_mock.expect_perform_action().returning(move |_id, action| {
                let _ = tx.send(action);
                Ok(device_api::DeviceActionResult::Success)
            });
            Box::new(new_mock)
        });

        // Initialize the DeviceClient with the mock.
        let device_client = device_actor::DeviceClient::new(Box::new(mock_device));

        // Create ApClient with interceptor to capture the downlink sink
        let (capture_tx, mut capture_rx) = mpsc::unbounded_channel();
        let capture_tx_arc = Arc::new(capture_tx);

        let ap_client_interceptor = {
            let capture_tx = capture_tx_arc.clone();
            move |sink: &mpsc::UnboundedSender<ApDownlinkFrame>| {
                let _ = capture_tx.send(sink.clone());
            }
        };

        let spying_ap_client =
            ApClient::new_with_interceptor(ap_client_base, ap_client_interceptor);
        let spying_ap_client_arc = Arc::new(spying_ap_client.clone());

        let mock_clock = std::sync::Arc::new(wifi_actor::MockClock::new());

        let mut wifi_actor_impl = if let Some(gw) = gateway {
            WifiActor::new_with_gateway(
                Some(spying_ap_client_arc.clone()),
                gw,
                device_client,
                shared_keys.clone(),
                mock_clock.clone(),
                false,
            )
        } else {
            WifiActor::new(
                Some(spying_ap_client_arc.clone()),
                Some(slirp_client),
                device_client,
                None,
                shared_keys.clone(),
                mock_clock.clone(),
                false,
            )
        };
        if let Some(socket) = host_mdns_socket {
            wifi_actor_impl = wifi_actor_impl.with_host_mdns_socket(socket);
        }

        let error_stats = Arc::new(ErrorStatsTable::new());
        let (wifi_runner, wifi_client) = wifi_actor::new();
        let lifecycle_and_error_logs = Arc::new(Mutex::new(Vec::new()));
        let log_layer = LogCaptureLayer { logs: lifecycle_and_error_logs.clone() }
            .with_filter(tracing_subscriber::filter::LevelFilter::INFO);
        let test_layer = tracing_subscriber::fmt::layer()
            .with_test_writer()
            .with_filter(tracing_subscriber::filter::LevelFilter::INFO);

        if record_error_stats {
            let error_stats_layer = ErrorStatsLayer::with_table(Arc::clone(&error_stats));
            let subscriber = tracing_subscriber::registry()
                .with(test_layer)
                .with(log_layer)
                .with(error_stats_layer);
            tokio::spawn(tracing::instrument::WithSubscriber::with_subscriber(
                wifi_runner.run(wifi_actor_impl),
                subscriber,
            ));
        } else {
            let subscriber = tracing_subscriber::registry().with(test_layer).with(log_layer);
            tokio::spawn(tracing::instrument::WithSubscriber::with_subscriber(
                wifi_runner.run(wifi_actor_impl),
                subscriber,
            ));
        }

        // Wait for registration to capture the injector
        let Ok(Some(ap_injector)) =
            tokio::time::timeout(std::time::Duration::from_secs(1), capture_rx.recv()).await
        else {
            panic!("Failed to capture AP injection sink via MockApClient::register");
        };

        Self {
            wifi_client,
            ap_client: spying_ap_client,
            chips: Vec::new(),
            raw_chips: HashMap::new(),
            mock_gateway: None,
            ap_injector,
            device_action_rx: device_rx,
            baseline_stats: None,
            mock_clock,
            shared_keys,
            error_stats,
            lifecycle_and_error_logs,
            host_mdns_addr: None,
            #[cfg(target_os = "linux")]
            gateway_downlink_tx: None,
        }
    }

    async fn wait_for_lifecycle_info_and_assert_no_delete_error(
        &self,
        expected_info: &str,
        context: &str,
    ) {
        let start = std::time::Instant::now();
        let timeout = std::time::Duration::from_secs(1);
        loop {
            let found = {
                let logs = self.lifecycle_and_error_logs.lock().unwrap();
                logs.iter().any(|(level, msg)| {
                    *level == tracing::Level::INFO && msg.contains(expected_info)
                })
            };
            if found {
                break;
            }
            if start.elapsed() > timeout {
                panic!("Timed out waiting for info log: '{expected_info}'");
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        self.wifi_client.list().await.expect("list() should succeed after lifecycle event");

        let logs = self.lifecycle_and_error_logs.lock().unwrap();
        let error_logs: Vec<_> = logs
            .iter()
            .filter(|(level, msg)| {
                *level == tracing::Level::ERROR && msg.contains("Failed to delete chip")
            })
            .collect();
        assert!(
            error_logs.is_empty(),
            "Found unexpected delete error log after {context}: {error_logs:?}"
        );
    }

    pub async fn then_sink_task_closed_without_delete_error(&self, chip_id: u32) {
        self.wait_for_lifecycle_info_and_assert_no_delete_error(
            &format!("Sink task closed for chip {chip_id}"),
            "broken sink send error",
        )
        .await;
    }

    pub async fn then_device_is_notified_chip_removed(&mut self, expected_chip_id: u32) {
        let timeout = tokio::time::sleep(std::time::Duration::from_secs(1));
        tokio::pin!(timeout);

        loop {
            tokio::select! {
                Some(action) = self.device_action_rx.recv() => {
                    if let DeviceAction::NotifyChipRemoved(_, id) = action
                        && id.0 == expected_chip_id
                    {
                        return;
                    }
                }
                () = &mut timeout => {
                    panic!("Timeout waiting for NotifyChipRemoved for chip {expected_chip_id}");
                }
            }
        }
    }

    pub async fn then_sink_task_is_aborted_without_close_log(&self, chip_id: u32) {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        self.wifi_client.list().await.expect("Failed to list chips");

        let sink_closed_msg = format!("Sink task closed for chip {chip_id}");
        let stream_closed_msg = format!("Stream closed for chip {chip_id}");
        let logs = self.lifecycle_and_error_logs.lock().unwrap();
        let has_sink_close = logs
            .iter()
            .any(|(level, msg)| *level == tracing::Level::INFO && msg.contains(&sink_closed_msg));
        assert!(
            !has_sink_close,
            "Found unexpected sink task close log for chip {chip_id}: {logs:?}"
        );
        let has_stream_close = logs
            .iter()
            .any(|(level, msg)| *level == tracing::Level::INFO && msg.contains(&stream_closed_msg));
        assert!(
            !has_stream_close,
            "Found unexpected stream close log for chip {chip_id}: {logs:?}"
        );
        let has_delete_error = logs.iter().any(|(level, msg)| {
            *level == tracing::Level::ERROR && msg.contains("Failed to delete chip")
        });
        assert!(
            !has_delete_error,
            "Found unexpected delete error log for chip {chip_id}: {logs:?}"
        );
    }

    pub async fn when_mock_gateway_stream_closes(&self) {
        self.mock_gateway.as_ref().expect("MockGateway not configured").close_incoming();
    }

    pub async fn then_mock_gateway_stream_closes_without_delete_error(&self) {
        self.wait_for_lifecycle_info_and_assert_no_delete_error(
            &format!("Stream closed for chip {MOCK_GATEWAY_STREAM_ID}"),
            "mock gateway stream closes",
        )
        .await;
    }

    #[cfg(target_os = "linux")]
    pub async fn then_tap_gateway_stream_closes_without_delete_error(&self, chip_id: u32) {
        self.wait_for_lifecycle_info_and_assert_no_delete_error(
            &format!("Stream closed for chip {}", chip_id | TAP_FLAG),
            "tap gateway downlink stream closed",
        )
        .await;
    }

    pub async fn given_an_ap(&mut self) -> u32 {
        self.given_an_ap_with_passphrase(None).await
    }

    pub async fn given_a_secure_ap(&mut self) -> u32 {
        self.given_an_ap_with_passphrase(Some("secretpassword".to_string())).await
    }

    fn base_ap_config(bssid: [u8; 6]) -> ap_actor::ApConfig {
        ap_actor::ApConfig {
            ssid: "TestAP".to_string(),
            bssid: MacAddr::from(bssid),
            channel: 1,
            hw_mode: ap_actor::WifiMode::G,
            wpa_passphrase: None,
            beacon_interval: 100,
            country_code: None,
            dtim_period: 2,
            hidden_ssid: false,
            sae: false,
            wmm_enabled: true,
            enterprise_enabled: false,
            mac_acl_mode: 0,
            mac_acl_list: vec![],
            ftm_responder_enabled: true,
            position: ap_actor::Position::default(),
        }
    }

    async fn create_test_ap(&mut self, id: TestApId, ap_config: ap_actor::ApConfig) -> u32 {
        self.ap_client.create_ap(Some(id.0), ap_config).await.expect("Failed to create AP");
        // Give it a moment to initialize
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        id.0
    }

    pub async fn given_an_open_ap(&mut self, id: TestApId, bssid: [u8; 6]) {
        let ap_config = Self::base_ap_config(bssid);
        let _ = self.create_test_ap(id, ap_config).await;
    }

    pub async fn given_an_open_ap_on_channel(
        &mut self,
        id: TestApId,
        ssid: &str,
        bssid: [u8; 6],
        ch: u8,
    ) {
        let cfg =
            ap_actor::ApConfig { ssid: ssid.into(), channel: ch, ..Self::base_ap_config(bssid) };
        let _ = self.create_test_ap(id, cfg).await;
    }

    pub async fn when_ap_channel_is_updated(&self, ap_id: TestApId, channel: u8) {
        self.ap_client.update_ap_config(ap_id.0, None, Some(channel), None, None).await.unwrap();
    }

    pub async fn given_a_deny_acl_ap(
        &mut self,
        id: TestApId,
        bssid: [u8; 6],
        denied_macs: Vec<[u8; 6]>,
    ) {
        const MAC_ACL_MODE_DENY: u8 = 1;
        let ap_config = ap_actor::ApConfig {
            ssid: "DenyAP".to_string(),
            mac_acl_mode: MAC_ACL_MODE_DENY,
            mac_acl_list: denied_macs.into_iter().map(MacAddr::from).collect(),
            ..Self::base_ap_config(bssid)
        };
        let _ = self.create_test_ap(id, ap_config).await;
    }

    async fn given_an_ap_with_passphrase(&mut self, passphrase: Option<String>) -> u32 {
        self.given_an_ap_with_config(passphrase, false).await
    }

    async fn given_an_ap_with_config(&mut self, passphrase: Option<String>, ent: bool) -> u32 {
        let ap_config = ap_actor::ApConfig {
            wpa_passphrase: passphrase,
            enterprise_enabled: ent,
            ..Self::base_ap_config(AP_BSSID)
        };
        self.create_test_ap(TEST_AP_ID, ap_config).await
    }

    async fn create_chip_with_sink(
        &mut self,
        chip_id: u32,
        device_id: u32,
        mac: [u8; 6],
        position: Position,
        packet_sink: netsim_model::PacketSink,
        stream_rx: mpsc::Receiver<Bytes>,
    ) -> ChipChannels {
        let (sink_tx, sink_rx) = mpsc::channel(128);
        let packet_stream = Box::new(ReceiverStream::new(sink_rx));

        let chip = netsim_model::Chip {
            name: "wifi".to_string(),
            manufacturer: "google".to_string(),
            product_name: "test".to_string(),
            kind: netsim_model::ChipKind::WIFI,
            device_id: DeviceId(device_id),
            pose: netsim_model::Pose { position, ..Default::default() },
            variant: Some(netsim_model::ChipVariant::Wifi(netsim_model::Wifi {
                radio: Default::default(),
            })),
            ..Default::default()
        };

        let params = ChipCreate {
            packet_stream: Some(packet_stream),
            packet_sink: Some(packet_sink),
            chip,
            device_name: None,
            avd_mac: None,
        };

        self.wifi_client.create(ChipId(chip_id), params).await.expect("Failed to create chip");

        ChipChannels { id: chip_id, mac, stream_rx, sink_tx }
    }

    async fn create_chip_channels(
        &mut self,
        chip_id: u32,
        device_id: u32,
        mac: [u8; 6],
    ) -> ChipChannels {
        self.create_chip_channels_at(chip_id, device_id, mac, Position::default()).await
    }

    async fn create_chip_channels_at(
        &mut self,
        chip_id: u32,
        device_id: u32,
        mac: [u8; 6],
        position: Position,
    ) -> ChipChannels {
        let (stream_tx, stream_rx) = mpsc::channel(128);
        let packet_sink =
            Box::pin(futures::sink::unfold(stream_tx, |tx, item: Bytes| async move {
                let _ = tx.send(item).await;
                Ok::<_, std::io::Error>(tx)
            }));
        self.create_chip_with_sink(chip_id, device_id, mac, position, packet_sink, stream_rx).await
    }

    pub async fn given_a_chip_with_broken_sink(&mut self, id_val: u32) -> u32 {
        let src_mac = [0x00, 0x00, 0x00, 0x00, 0x00, id_val as u8];
        let (_, stream_rx) = mpsc::channel(1);
        let chip = self
            .create_chip_with_sink(
                id_val,
                1,
                src_mac,
                Position::default(),
                netsim_testing::mock_broken_sink(),
                stream_rx,
            )
            .await;
        self.chips.push(chip);
        id_val
    }

    pub async fn given_a_chip_at_position(
        &mut self,
        chip_id: ChipId,
        position: Position,
    ) -> ChipId {
        let src_mac = [0x00, 0x00, 0x00, 0x00, 0x00, chip_id.0 as u8];
        self.given_a_chip_with_mac_and_position(chip_id, src_mac, position).await
    }

    pub async fn given_a_chip_with_mac(&mut self, chip_id: ChipId, src_mac: [u8; 6]) -> ChipId {
        self.given_a_chip_with_mac_and_position(chip_id, src_mac, Position::default()).await
    }

    async fn given_a_chip_with_mac_and_position(
        &mut self,
        chip_id: ChipId,
        src_mac: [u8; 6],
        position: Position,
    ) -> ChipId {
        let chip = self.create_chip_channels_at(chip_id.0, 1, src_mac, position).await;

        // Register chip by sending dummy packet

        let dst_mac = [0x00, 0x00, 0x00, 0x00, 0x00, 0x00]; // Dummy dst
        let eth = Self::create_ethernet_frame(&src_mac, &dst_mac, &[0x00; 64]);
        let msg = wrap_ethernet_in_hwsim(&eth, &AP_BSSID, &dst_mac, &src_mac, 2412).unwrap();
        chip.sink_tx.send(Bytes::from(msg)).await.expect("Failed to register chip");
        // Wait for registration
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        self.chips.push(chip);
        chip_id
    }

    pub async fn given_a_chip(&mut self, id_val: u32) -> u32 {
        self.given_a_chip_at_position(ChipId(id_val), Position::default()).await.0
    }

    #[cfg(target_os = "linux")]
    pub async fn given_an_associated_chip(&mut self, id_val: u32) -> u32 {
        let chip_id = self.given_a_chip(id_val).await;
        self.when_chip_transmits_data_to_slirp(self.chips.len() - 1).await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        chip_id
    }

    pub async fn when_chip_transmits_unicast(
        &mut self,
        sender_idx: usize,
        receiver_idx: usize,
        payload: &str,
    ) {
        self.when_chip_transmits_unicast_with_tx_info(sender_idx, receiver_idx, payload, 0, &[])
            .await;
    }

    pub async fn when_chip_transmits_unicast_with_tx_info(
        &mut self,
        sender_idx: usize,
        receiver_idx: usize,
        payload: &str,
        cookie: u64,
        tx_info: &[TxRate],
    ) {
        let src_mac = self.chips[sender_idx].mac;
        let dst_mac = self.chips[receiver_idx].mac;
        let eth = Self::create_ethernet_frame(&src_mac, &dst_mac, payload.as_bytes());
        let ieee80211 = Ieee80211::from_ieee8023(
            &Bytes::from(eth),
            MacAddress::new(AP_BSSID),
            FrameDirection::ToAp,
            100,
        )
        .expect("Failed to convert Ethernet to 802.11");
        let mut builder = HwsimAttrSet::builder();
        builder
            .receiver(&dst_mac)
            .frame(ieee80211.as_bytes())
            .transmitter(&src_mac)
            .freq(2412)
            .flags(0)
            .cookie(cookie)
            .tx_info(tx_info);
        let attributes = builder.build().unwrap().attributes;
        let msg = encode_hwsim_msg(HwsimCmd::Frame, 0, attributes);
        self.chips[sender_idx].sink_tx.send(Bytes::from(msg)).await.expect("Sender failed to send");
    }

    pub async fn when_chip_transmits_broadcast(&mut self, sender_idx: usize, payload: &str) {
        let src_mac = self.chips[sender_idx].mac;
        let dst_mac = [0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]; // Broadcast

        let eth = Self::create_ethernet_frame(&src_mac, &dst_mac, payload.as_bytes());
        let msg = wrap_ethernet_in_hwsim(&eth, &AP_BSSID, &dst_mac, &src_mac, 2412).unwrap();

        self.chips[sender_idx].sink_tx.send(Bytes::from(msg)).await.unwrap();
    }

    pub async fn when_infra_transmits_unicast(&mut self, receiver_idx: usize, payload: &str) {
        let dst_mac = self.chips[receiver_idx].mac;

        // Note: Receiver should already be registered by given_a_chip.
        // No need to send dummy frame here.

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let eth = Self::create_ethernet_frame(&AP_BSSID, &dst_mac, payload.as_bytes());
        let bssid = MacAddress::new(AP_BSSID);
        let ieee80211 =
            Ieee80211::from_ieee8023(&Bytes::from(eth), bssid, FrameDirection::FromAp, 100)
                .unwrap();
        let bytes = ieee80211.encode_to_vec().unwrap();

        self.ap_injector
            .send(ApDownlinkFrame::new(Bytes::from(bytes), None))
            .expect("Failed to inject AP packet");
    }

    pub async fn when_infra_transmits_unicast_to_mac(&mut self, dst_mac: [u8; 6], payload: &str) {
        let eth = Self::create_ethernet_frame(&AP_BSSID, &dst_mac, payload.as_bytes());
        let bssid = MacAddress::new(AP_BSSID);
        let ieee80211 =
            Ieee80211::from_ieee8023(&Bytes::from(eth), bssid, FrameDirection::FromAp, 100)
                .unwrap();
        let bytes = ieee80211.encode_to_vec().unwrap();

        self.ap_injector
            .send(ApDownlinkFrame::new(Bytes::from(bytes), None))
            .expect("Failed to inject AP packet");
    }

    pub async fn when_infra_transmits_multicast(&mut self, payload: &str) {
        let dst_mac = [0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]; // Broadcast/Multicast

        let eth = Self::create_ethernet_frame(&AP_BSSID, &dst_mac, payload.as_bytes());
        let bssid = MacAddress::new(AP_BSSID);
        let ieee80211 =
            Ieee80211::from_ieee8023(&Bytes::from(eth), bssid, FrameDirection::FromAp, 100)
                .unwrap();
        let bytes = ieee80211.encode_to_vec().unwrap();

        self.ap_injector
            .send(ApDownlinkFrame::new(Bytes::from(bytes), None))
            .expect("Failed to inject AP multicast packet");
    }

    /// Simulates a Chip transmitting a Data Frame (ToDS=1) to another Chip via
    /// the AP. This requires `simulate_ap_reflection: true` in Medium
    /// (default).
    pub async fn when_chip_transmits_to_ds_unicast(
        &mut self,
        sender_idx: usize,
        receiver_idx: usize,
        payload: &str,
    ) {
        let sender_mac = self.chips[sender_idx].mac;
        let receiver_mac = self.chips[receiver_idx].mac;

        // Construct ToDS Frame
        let to_ds_frame = Ieee80211ToAp {
            version: 0,
            ftype: FrameType::Data, // Data
            stype: 0,               // Data
            destination: MacAddress::new(receiver_mac),
            source: MacAddress::new(sender_mac),
            bssid: MacAddress::new(AP_BSSID),
            duration_id: 0,
            seq_ctrl: 0,
            qos_ctrl: None,
            protected: 0,
            order: 0,
            more_frags: 0,
            retry: 0,
            pm: 0,
            more_data: 0,
            payload: {
                let mut p = vec![
                    0xAA, 0xAA, 0x03, 0x00, 0x00, 0x00, // LLC SNAP
                    0x08, 0x00, // IPv4 EtherType (dummy)
                ];
                p.extend_from_slice(payload.as_bytes());
                p
            },
        };

        let ieee80211: Ieee80211 = to_ds_frame.try_into().unwrap();

        // Wrap the 802.11 frame in a Hwsim message.
        // For ToDS frames, the Hwsim Destination is the AP (BSSID).
        let msg = wifi::create_hwsim_msg_from_frame(
            &ieee80211,
            &MacAddress::new(AP_BSSID), // Dest Hwsim (AP)
            2412,
            Some(&MacAddress::new(sender_mac)), // Src Hwsim
        )
        .expect("Failed to create HwsimMsg");

        let bytes = msg.encode_to_vec().unwrap();
        self.chips[sender_idx].sink_tx.send(Bytes::from(bytes)).await.unwrap();
    }

    async fn transmit_mgmt_to_ap(&mut self, sender_idx: usize, stype: u8, payload: &[u8]) {
        let sender_mac = self.chips[sender_idx].mac;

        let mgmt_frame = Ieee80211ToAp {
            version: 0,
            ftype: FrameType::Management,
            stype,
            destination: MacAddress::new(AP_BSSID),
            source: MacAddress::new(sender_mac),
            bssid: MacAddress::new(AP_BSSID),
            duration_id: 0,
            seq_ctrl: 0,
            qos_ctrl: None,
            protected: 0,
            order: 0,
            more_frags: 0,
            retry: 0,
            pm: 0,
            more_data: 0,
            payload: payload.to_vec(),
        };

        let ieee80211: Ieee80211 = mgmt_frame.try_into().unwrap();

        let msg = wifi::create_hwsim_msg_from_frame(
            &ieee80211,
            &MacAddress::new(AP_BSSID),
            2412,
            Some(&MacAddress::new(sender_mac)),
        )
        .expect("Failed to create HwsimMsg");

        let bytes = msg.encode_to_vec().unwrap();
        self.chips[sender_idx].sink_tx.send(Bytes::from(bytes)).await.unwrap();
    }

    fn assoc_request_payload() -> Vec<u8> {
        let mut payload = vec![0x11, 0x04, 10, 0]; // caps 0x0411, listen_interval 10
        write_ie(&mut payload, tags::SSID, b"TestAP").unwrap();
        payload
    }

    pub async fn when_chip_transmits_mgmt_to_ap(&mut self, sender_idx: usize) {
        let stype = management_subtype::ASSOCIATION_REQUEST;
        self.transmit_mgmt_to_ap(sender_idx, stype, &Self::assoc_request_payload()).await;
    }

    pub async fn given_chip_associated_to_ap(&mut self, chip_idx: usize) {
        self.when_chip_transmits_mgmt_to_ap(chip_idx).await;
        self.then_chip_receives_assoc_response(chip_idx).await;
    }

    async fn setup_associated_chips(&mut self, enterprise: bool, count: u32) {
        let pw = (!enterprise).then(|| "secretpassword".into());
        self.given_an_ap_with_config(pw, enterprise).await;
        for id in 1..=count {
            self.given_a_chip(id).await;
            self.given_chip_associated_to_ap(id as usize - 1).await;
        }
    }

    pub async fn given_associated_ap_chips(enterprise: bool, count: u32) -> Self {
        let mut world = Self::new().await;
        world.setup_associated_chips(enterprise, count).await;
        world
    }

    pub async fn given_mock_gateway_station(enterprise: bool, ptk: Option<[u8; 16]>) -> Self {
        let mut world = Self::new_with_mock_gateway().await;
        world.setup_associated_chips(enterprise, 1).await;
        if let Some(key) = ptk {
            let mac = MacAddress::new(world.chips[0].mac);
            world.shared_keys.add_session(mac, key.to_vec());
        }
        world.mock_gateway.as_ref().expect("mock gateway").clear();
        world
    }

    pub async fn when_chip_transmits_probe_request(&mut self, sender_idx: usize) {
        let mut payload = Vec::new();
        write_ie(&mut payload, tags::SSID, b"TestAP").unwrap();
        self.transmit_mgmt_to_ap(sender_idx, management_subtype::PROBE_REQUEST, &payload).await;
    }

    pub fn when_chip_installs_ptk_session(&mut self, chip_idx: usize) {
        let mac = MacAddress::new(self.chips[chip_idx].mac);
        self.shared_keys.add_session(mac, vec![0x42; 16]);
    }

    async fn send_eapol(&mut self, idx: usize, dst: [u8; 6], kind: u8, body: &[u8]) {
        let mac = self.chips[idx].mac;
        let eapol = EapolHeader::new(EAPOL_VERSION, kind, body.len() as u16);
        let eth_hdr = EthernetFrame::new(MacAddr::new(dst), MacAddr::new(mac), ether_type::EAPOL);
        let eth = [eth_hdr.as_bytes(), eapol.as_bytes(), body].concat();
        let msg = build_to_ds_data_hwsim(&eth, AP_BSSID, mac, WIFI_CHANNEL_1_FREQ_MHZ);
        self.chips[idx].sink_tx.send(msg).await.unwrap();
    }

    fn decode_eapol_body(ieee: &Ieee80211) -> Option<(EapolHeader, Vec<u8>)> {
        let payload = ieee.is_eapol().unwrap_or(false).then(|| ieee.get_payload())?;
        let (_, eapol) = LlcSnapHeader::read_from_prefix(&payload).ok()?;
        let (hdr, body) = EapolHeader::read_from_prefix(eapol).ok()?;
        Some((hdr, body.to_vec()))
    }

    async fn recv_next_ieee80211(chip: &mut ChipChannels, dl: Instant, what: &str) -> Ieee80211 {
        loop {
            let bytes = tokio::time::timeout_at(dl, chip.stream_rx.recv())
                .await
                .unwrap_or_else(|_| panic!("Timeout waiting for {what} on chip {}", chip.id))
                .expect("chip stream_rx closed");
            if let Some(ieee) = unwrap_hwsim_to_ieee80211(&bytes) {
                return ieee;
            }
        }
    }

    pub async fn when_chip_transmits_data_to_gateway(
        &mut self,
        idx: usize,
        body: &str,
        key: Option<[u8; 16]>,
    ) {
        let mac = self.chips[idx].mac;
        let eth = Self::create_ethernet_frame(&mac, &GATEWAY_DEST_MAC, body.as_bytes());
        let bssid = MacAddress::new(AP_BSSID);
        let mut ieee = Ieee80211::from_ieee8023(&eth, bssid, FrameDirection::ToAp, 1).unwrap();
        if let Some(key) = key {
            ieee = ap_actor::SharedKeyStore::encrypt_ccmp_for_testing(&ieee, &key);
        }
        let hwsim = MacAddress::new(mac);
        let msg = create_hwsim_msg_from_frame(&ieee, &bssid, WIFI_CHANNEL_1_FREQ_MHZ, Some(&hwsim))
            .unwrap();
        self.chips[idx].sink_tx.send(Bytes::from(msg.encode_to_vec().unwrap())).await.unwrap();
    }

    pub async fn when_chip_sends_pae_group_eapol_start(&mut self, idx: usize) {
        self.send_eapol(idx, PAE_GROUP_DEST_MAC, EAPOL_TYPE_START, &[]).await;
    }

    fn dl_3s() -> Instant {
        Instant::now() + Duration::from_secs(3)
    }

    pub async fn when_chip_replies_to_eapol_m1_while_blocked(&mut self, idx: usize) {
        let (deadline, chip) = (Self::dl_3s(), &mut self.chips[idx]);
        let m1 = loop {
            let ieee = Self::recv_next_ieee80211(chip, deadline, "EAPOL-Key frame").await;
            if let Some((_, body)) = Self::decode_eapol_body(&ieee) {
                break EapolKeyFrame::read_from_prefix(&body).expect("EAPOL-Key body").0;
            }
        };
        let sta_mac = self.chips[idx].mac;
        let pmk = Pbkdf2HmacSha1(b"secretpassword", b"TestAP", PBKDF2_ITERATIONS, PMK_LEN);
        let [a0, a1] = [AP_BSSID.min(sta_mac), AP_BSSID.max(sta_mac)];
        let [n0, n1] = [m1.key_nonce.min(WPA_SNONCE), m1.key_nonce.max(WPA_SNONCE)];
        let seed = [b"Pairwise key expansion\0".as_slice(), &a0, &a1, &n0, &n1].concat();
        let hmac = |i| Hmac(DigestType::SHA1, &pmk, &[seed.as_slice(), &[i]].concat());
        let ptk: Vec<u8> = (0u8..3).flat_map(hmac).take(PTK_BITS / 8).collect();
        let mut kf = EapolKeyFrame {
            descriptor_type: EAPOL_KEY_DESC_TYPE_RSN,
            key_info: KEY_INFO_M2.to_be_bytes(),
            replay_counter: m1.replay_counter,
            key_nonce: WPA_SNONCE,
            ..Default::default()
        };
        let eapol = EapolHeader::new(EAPOL_VERSION, EAPOL_TYPE_KEY, kf.as_bytes().len() as u16);
        let unsigned = [eapol.as_bytes(), kf.as_bytes()].concat();
        kf.mic.copy_from_slice(&Hmac(DigestType::SHA1, &ptk[..KCK_LEN], &unsigned)[..KCK_LEN]);
        self.send_eapol(idx, AP_BSSID, EAPOL_TYPE_KEY, kf.as_bytes()).await;
    }

    pub async fn then_chip_receives_eap_identity_request(&mut self, idx: usize) {
        let (deadline, chip) = (Self::dl_3s(), &mut self.chips[idx]);
        loop {
            let ieee = Self::recv_next_ieee80211(chip, deadline, "EAP-Request/Identity").await;
            let Some((hdr, body)) = Self::decode_eapol_body(&ieee) else { continue };
            assert_ne!(hdr.packet_type, EAPOL_TYPE_START, "EAPOL-Start reflected to sender");
            assert_ne!(ieee.get_destination().bytes, PAE_GROUP_DEST_MAC, "PAE reflected");
            if hdr.packet_type == EAPOL_TYPE_PACKET
                && EapHeader::read_from_prefix(&body).is_ok_and(|(eap, rest)| {
                    eap.code == EAP_CODE_REQUEST && rest.first() == Some(&EAP_TYPE_IDENTITY)
                })
            {
                return;
            }
        }
    }

    pub async fn then_chip_receives_eapol_m3_while_blocked(&mut self, idx: usize) {
        let (deadline, chip) = (Self::dl_3s(), &mut self.chips[idx]);
        loop {
            let ieee = Self::recv_next_ieee80211(chip, deadline, "EAPOL-Key M3").await;
            let ok = !ieee.is_payload_bearing_data() || ieee.is_eapol().unwrap_or(false);
            assert!(ok, "Chip {} leaked non-EAPOL data before M4: {ieee}", chip.id);
            if let Some((_, body)) = Self::decode_eapol_body(&ieee) {
                assert!(!ieee.needs_decryption(), "EAPOL-Key frame must be unencrypted");
                let key = EapolKeyFrame::read_from_prefix(&body).expect("EAPOL-Key body").0;
                if key.key_data_len != [0, 0] {
                    break;
                }
            }
        }
        let sta = MacAddress::new(self.chips[idx].mac);
        assert!(self.shared_keys.is_uplink_port_blocked(&sta, &MacAddress::new(AP_BSSID)));
    }

    pub async fn then_chip_receives_no_eapol_or_data_frames(&mut self, idx: usize, dur: Duration) {
        let deadline = Instant::now() + dur;
        let chip = &mut self.chips[idx];
        while let Ok(Some(bytes)) = tokio::time::timeout_at(deadline, chip.stream_rx.recv()).await {
            let ok = unwrap_hwsim_to_ieee80211(&bytes)
                .is_none_or(|ieee| !ieee.is_payload_bearing_data());
            assert!(ok, "Chip {idx} received unexpected frame");
        }
    }

    pub async fn then_gateway_receives_no_packet(&self, duration: Duration) {
        let gw = self.mock_gateway.as_ref().expect("MockGateway not configured");
        gw.assert_no_packets_within(duration.as_millis() as u64).await;
    }

    pub async fn then_gateway_receives_payload(&self, expected: &str) {
        let want = expected.as_bytes();
        let deadline = Self::dl_3s();
        let hdr_len = std::mem::size_of::<EthernetFrame>();
        let gw = self.mock_gateway.as_ref().expect("MockGateway not configured");
        while !gw.outgoing_packets.lock().unwrap().iter().any(|(_, raw)| {
            let ieee = Ieee80211::decode(raw).expect("valid 802.11 frame");
            assert!(!ieee.needs_decryption(), "Gateway must receive decrypted 802.11");
            ieee.to_ieee8023().is_ok_and(|eth| eth.get(hdr_len..hdr_len + want.len()) == Some(want))
        }) {
            assert!(Instant::now() < deadline, "Timeout waiting for gateway payload {expected:?}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub async fn then_chip_receives_assoc_response(&mut self, receiver_idx: usize) {
        let chip = &mut self.chips[receiver_idx];
        let timeout = tokio::time::sleep(std::time::Duration::from_secs(3));
        tokio::pin!(timeout);

        loop {
            tokio::select! {
                Some(bytes) = chip.stream_rx.recv() => {
                    if let Some(ieee) = crate::hwsim_helper::unwrap_hwsim_to_ieee80211(&bytes)
                        && ieee.is_mgmt()
                        && ieee.stype() == management_subtype::ASSOCIATION_RESPONSE
                    {
                        info!("Chip {} received Association Response", chip.id);
                        return;
                    }
                }
                () = &mut timeout => {
                    panic!("Timeout waiting for Association Response on chip {}", chip.id);
                }
            }
        }
    }

    pub async fn then_chip_receives_plaintext_mgmt_with_ssid(
        &mut self,
        receiver_idx: usize,
        expected_stype: u8,
        expected_ssid: &[u8],
    ) {
        let chip = &mut self.chips[receiver_idx];
        let timeout = tokio::time::sleep(std::time::Duration::from_secs(3));
        tokio::pin!(timeout);

        loop {
            tokio::select! {
                Some(bytes) = chip.stream_rx.recv() => {
                    if let Some(ieee) = crate::hwsim_helper::unwrap_hwsim_to_ieee80211(&bytes)
                        && ieee.is_mgmt()
                        && ieee.stype() == expected_stype
                    {
                        assert!(
                            !ieee.needs_decryption(),
                            "Management frame stype {expected_stype} should not be encrypted"
                        );
                        let payload = ieee.get_payload();
                        let (_, ies) = BeaconFixedFields::ref_from_prefix(&payload)
                            .expect("valid beacon fixed fields");
                        let found_ssid = IeIterator::new(ies)
                            .find(|ie| ie.id == tags::SSID)
                            .map(|ie| ie.body);
                        assert_eq!(
                            found_ssid,
                            Some(expected_ssid),
                            "Management frame SSID mismatch"
                        );
                        return;
                    }
                }
                () = &mut timeout => {
                    panic!(
                        "Timeout waiting for plaintext mgmt frame stype {} on chip {}",
                        expected_stype, chip.id
                    );
                }
            }
        }
    }

    pub async fn then_chip_receives_payload(
        &mut self,
        receiver_idx: usize,
        expected_payload: &str,
    ) {
        let chip = &mut self.chips[receiver_idx];
        let timeout = tokio::time::sleep(std::time::Duration::from_secs(3));
        tokio::pin!(timeout);
        let expected_bytes = expected_payload.as_bytes();

        loop {
            tokio::select! {
                Some(bytes) = chip.stream_rx.recv() => {
                    info!("Chip {} received {} bytes", chip.id, bytes.len());
                    if let Ok(eth) = crate::hwsim_helper::unwrap_hwsim_to_ethernet(&bytes) {
                        // Check if the received payload matches the expected payload.
                         if eth.len() >= expected_bytes.len() && eth.windows(expected_bytes.len()).any(|w| w == expected_bytes) {
                            info!("Chip {} received expected payload!", chip.id);
                            return;
                        }
                        warn!("Chip {} received payload mismatch", chip.id);
                    } else {
                         error!("Chip {} received non-ethernet or invalid packet", chip.id);
                    }
                }
                () = &mut timeout => {
                    panic!("Timeout waiting for payload on chip {}", chip.id);
                }
            }
        }
    }

    pub async fn then_chip_receives_payload_and_dst(
        &mut self,
        receiver_idx: usize,
        expected_payload: &str,
        expected_dst: [u8; 6],
    ) {
        let chip = &mut self.chips[receiver_idx];
        let timeout = tokio::time::sleep(std::time::Duration::from_secs(3));
        tokio::pin!(timeout);
        let expected_bytes = expected_payload.as_bytes();

        loop {
            tokio::select! {
                Some(bytes) = chip.stream_rx.recv() => {
                    info!("Chip {} received {} bytes", chip.id, bytes.len());
                    if let Ok(eth) = crate::hwsim_helper::unwrap_hwsim_to_ethernet(&bytes) {
                         if eth.len() >= expected_bytes.len() && eth.windows(expected_bytes.len()).any(|w| w == expected_bytes) {
                            // Check Destination MAC
                            if eth.len() >= 6 && eth[0..6] == expected_dst {
                                info!("Chip {} received expected payload AND mac matches!", chip.id);
                                return;
                            }
                            warn!("Chip {} received payload match but MAC mismatch. Got {:?}, expected {:?}", chip.id, &eth[0..6], expected_dst);
                        } else {
                            warn!("Chip {} received payload mismatch", chip.id);
                        }
                    } else {
                         error!("Chip {} received non-ethernet or invalid packet", chip.id);
                    }
                }
                () = &mut timeout => {
                    panic!("Timeout waiting for payload on chip {}", chip.id);
                }
            }
        }
    }

    async fn recv_next_downlink_frame(
        &mut self,
        receiver_idx: usize,
        expected_payload: &str,
    ) -> (MacAddress, Option<u32>) {
        let chip = &mut self.chips[receiver_idx];
        let timeout = tokio::time::sleep(std::time::Duration::from_secs(3));
        tokio::pin!(timeout);
        let expected_bytes = expected_payload.as_bytes();

        loop {
            tokio::select! {
                Some(bytes) = chip.stream_rx.recv() => {
                    if let Ok(hwsim_msg) = HwsimMsg::decode_full(&bytes)
                        && hwsim_msg.hwsim_hdr.hwsim_cmd == HwsimCmd::Frame
                        && let Ok(frame) = HwsimFrame::parse(&hwsim_msg)
                        && frame.ieee80211.is_data()
                        && let Ok(eth) = crate::hwsim_helper::unwrap_hwsim_to_ethernet(&bytes)
                        && eth.windows(expected_bytes.len()).any(|w| w == expected_bytes)
                    {
                        return (frame.ieee80211.get_destination(), frame.attrs.freq);
                    }
                }
                () = &mut timeout => {
                    panic!(
                        "Timeout waiting for downlink payload {:?} on chip {}",
                        expected_payload, chip.id
                    );
                }
            }
        }
    }

    pub async fn then_chip_receives_downlink_on_freq(
        &mut self,
        receiver_idx: usize,
        expected_payload: &str,
        expected_addr1: [u8; 6],
        expected_freq: u32,
    ) {
        let chip_id = self.chips[receiver_idx].id;
        let (addr1, freq) = self.recv_next_downlink_frame(receiver_idx, expected_payload).await;
        assert_eq!(
            addr1,
            MacAddress::new(expected_addr1),
            "Downlink 802.11 Addr1 mismatch on chip {chip_id}"
        );
        assert_eq!(freq, Some(expected_freq), "Downlink frequency mismatch on chip {chip_id}");
    }

    pub async fn then_chip_receives_downlink_dsts(
        &mut self,
        receiver_idx: usize,
        expected_payload: &str,
        expected_dsts: &[[u8; 6]],
    ) {
        let chip_id = self.chips[receiver_idx].id;
        let expected_set: std::collections::HashSet<[u8; 6]> =
            expected_dsts.iter().copied().collect();
        let mut seen = std::collections::HashSet::new();

        while seen.len() < expected_set.len() {
            let (addr1, _) = self.recv_next_downlink_frame(receiver_idx, expected_payload).await;
            let dst = addr1.bytes;
            assert!(
                expected_set.contains(&dst),
                "Unexpected downlink 802.11 Addr1 {dst:?} on chip {chip_id} (expected one of {expected_set:?})"
            );
            assert!(seen.insert(dst), "Duplicate downlink 802.11 Addr1 {dst:?} on chip {chip_id}");
        }
    }

    /// Simulates a Chip transmitting a Data Frame (ToDS=1) destined for the
    /// Internet Gateway (Slirp).
    pub async fn when_chip_transmits_data_to_slirp(&mut self, sender_idx: usize) {
        let sender_mac = self.chips[sender_idx].mac;
        let internet_gateway = [0x00, 0x00, 0x00, 0x00, 0x00, 0xFE]; // Dummy Gateway

        // Construct ToDS Data Frame
        let to_ds_frame = Ieee80211ToAp {
            version: 0,
            ftype: FrameType::Data, // Data
            stype: 0,               // Data
            destination: MacAddress::new(internet_gateway),
            source: MacAddress::new(sender_mac),
            bssid: MacAddress::new(AP_BSSID),
            duration_id: 0,
            seq_ctrl: 0,
            qos_ctrl: None,
            protected: 0,
            order: 0,
            more_frags: 0,
            retry: 0,
            pm: 0,
            more_data: 0,
            payload: vec![0xAB; 64],
        };

        let ieee80211: Ieee80211 = to_ds_frame.try_into().unwrap();

        let msg = wifi::create_hwsim_msg_from_frame(
            &ieee80211,
            &MacAddress::new(AP_BSSID), // Dest Hwsim (AP)
            2412,
            Some(&MacAddress::new(sender_mac)), // Src Hwsim
        )
        .expect("Failed to create HwsimMsg");

        let bytes = msg.encode_to_vec().unwrap();
        self.chips[sender_idx].sink_tx.send(Bytes::from(bytes)).await.unwrap();
    }

    pub async fn when_chip_transmits_mdns(&mut self, sender_idx: usize, payload: &str) {
        let sender_mac = self.chips[sender_idx].mac;
        let eth = Self::create_ethernet_frame(&sender_mac, &MDNS_MULTICAST_MAC, payload.as_bytes());

        // P2P/Ad-hoc Context: Use wildcard BSSID for simple multicast/broadcast.
        let bssid_p2p = [0x00, 0x00, 0x00, 0x00, 0x00, 0x00];

        let msg = wrap_ethernet_in_hwsim(&eth, &bssid_p2p, &MDNS_MULTICAST_MAC, &sender_mac, 2412)
            .unwrap();
        self.chips[sender_idx].sink_tx.send(Bytes::from(msg)).await.unwrap();
    }

    pub async fn when_chip_transmits_infra_mdns(&mut self, sender_idx: usize, payload: &str) {
        self.when_chip_transmits_infra_mdns_on_freq(
            sender_idx,
            MDNS_MULTICAST_MAC,
            ether_type::IPV4,
            payload,
            WIFI_CHANNEL_1_FREQ_MHZ,
        )
        .await;
    }

    pub async fn when_chip_transmits_infra_mdns_on_freq(
        &mut self,
        sender_idx: usize,
        dst_mac: [u8; 6],
        ether_type_val: u16,
        payload: &str,
        freq: u32,
    ) {
        let sender_mac = self.chips[sender_idx].mac;
        let eth = Self::create_ethernet_frame_with_type(
            &sender_mac,
            &dst_mac,
            ether_type_val,
            payload.as_bytes(),
        );

        // Infra Context: The packet goes to the AP (dest_hwsim_addr = AP_BSSID).
        let msg = wrap_ethernet_in_hwsim(&eth, &AP_BSSID, &AP_BSSID, &sender_mac, freq).unwrap();
        self.chips[sender_idx].sink_tx.send(Bytes::from(msg)).await.unwrap();
    }

    pub fn create_ethernet_frame(src: &[u8; 6], dst: &[u8; 6], payload: &[u8]) -> Vec<u8> {
        Self::create_ethernet_frame_with_type(src, dst, ether_type::IPV4, payload)
    }

    fn create_ethernet_frame_with_type(
        src: &[u8; 6],
        dst: &[u8; 6],
        ether_type_val: u16,
        payload: &[u8],
    ) -> Vec<u8> {
        let dst_mac = MacAddr::new(*dst);
        let src_mac = MacAddr::new(*src);
        let frame = EthernetFrame::new(dst_mac, src_mac, ether_type_val);

        let mut bytes = frame.as_bytes().to_vec();
        bytes.extend_from_slice(payload);
        // Pad to minimum Ethernet frame size (60 bytes without FCS)
        if bytes.len() < 60 {
            bytes.resize(60, 0);
        }
        bytes
    }

    pub async fn given_chip_is_disabled(&mut self, chip_idx: usize) {
        let chip = &self.chips[chip_idx];
        let id_val = chip.id;
        use netsim_model::{ChipId, ChipUpdate, ChipVariantUpdate};
        let patch = ChipUpdate {
            variant: Some(ChipVariantUpdate::Wifi(Default::default())),
            enabled: Some(false),
            ..Default::default()
        };
        self.wifi_client.update(ChipId(id_val), patch).await.expect("Failed to disable chip");
    }

    pub async fn then_chip_receives_nothing(&mut self, chip_idx: usize) {
        self.then_chip_receives_nothing_within(chip_idx, 1000).await;
    }

    pub async fn then_chip_receives_nothing_within(&mut self, chip_idx: usize, wait_ms: u64) {
        self.assert_chip_receives_nothing_within(chip_idx, wait_ms, None).await;
    }

    async fn assert_chip_receives_nothing_within(
        &mut self,
        chip_idx: usize,
        wait_ms: u64,
        ap_filter: Option<ApFrameFilter>,
    ) {
        let chip = &mut self.chips[chip_idx];
        // Wait for the requested duration to verify no unexpected frames are received.
        let timeout = tokio::time::sleep(std::time::Duration::from_millis(wait_ms));
        tokio::pin!(timeout);

        loop {
            tokio::select! {
                Some(packet) = chip.stream_rx.recv() => {
                    if let Ok(msg) = HwsimMsg::decode_full(&packet)
                        && usize::try_from(msg.nl_hdr.nlmsg_len) == Ok(packet.len())
                    {
                        let hwsim_cmd = msg.hwsim_hdr.hwsim_cmd;
                        if let Some(filter) = ap_filter {
                            if filter.matches(&msg) {
                                continue;
                            }
                            panic!(
                                "Chip {} received an unexpected HwsimMsg ({hwsim_cmd:?}, len={}) but expected {}",
                                chip.id,
                                packet.len(),
                                filter.expected_desc()
                            );
                        }
                        if hwsim_cmd == HwsimCmd::TxInfoFrame {
                            info!("Ignored TxInfoFrame (len={})", packet.len());
                            continue;
                        }
                        panic!(
                            "Chip {} received an unexpected HwsimMsg ({hwsim_cmd:?}, len={}) but expected nothing",
                            chip.id,
                            packet.len()
                        );
                    }
                    if let Ok((nl_hdr, _)) = NlMsgHdr::ref_from_prefix(&packet) {
                        let nlmsg_len = nl_hdr.nlmsg_len;
                        let nlmsg_type = nl_hdr.nlmsg_type;
                        if usize::try_from(nlmsg_len) == Ok(packet.len())
                            && nlmsg_type == RTM_NEWLINK
                        {
                            info!("Ignored Netlink Control Packet (RTM_NEWLINK, len={})", packet.len());
                            continue;
                        }
                    }
                    let len = packet.len();
                    let preview = if len > 10 { &packet[0..10] } else { &packet[..] };
                    let expected = ap_filter.map_or("nothing", ApFrameFilter::expected_desc);
                    panic!(
                        "Chip {} received a packet (len={len}, bytes={preview:?}) but expected {expected}",
                        chip.id
                    );
                }
                () = &mut timeout => {
                    // Success
                    return;
                }
            }
        }
    }

    pub async fn given_chip_position(&mut self, chip_idx: usize, position: Position) {
        let chip_id = self.chips[chip_idx].id;
        let patch = ChipUpdate {
            pose: PoseUpdate { position: Some(position), ..Default::default() },
            ..Default::default()
        };
        self.wifi_client
            .update(ChipId(chip_id), patch)
            .await
            .expect("Failed to update chip position");
    }

    async fn transmit_3addr_station_frame(
        &mut self,
        sender_idx: usize,
        da: MacAddress,
        frame_type: FrameType,
        subtype: u8,
        body: &[u8],
    ) {
        let sa = MacAddress::new(self.chips[sender_idx].mac);
        self.transmit_3addr_raw_frame(sender_idx, [da, sa, da], frame_type, subtype, 0, body).await;
    }

    async fn transmit_ftm_action_frame(
        &mut self,
        sender_idx: usize,
        addrs: [MacAddress; 3],
        fc_flags: u16,
        body: &[u8],
    ) {
        self.transmit_3addr_raw_frame(
            sender_idx,
            addrs,
            FrameType::Management,
            management_subtype::ACTION,
            fc_flags,
            body,
        )
        .await;
    }

    async fn transmit_3addr_raw_frame(
        &mut self,
        sender_idx: usize,
        addrs: [MacAddress; 3],
        frame_type: FrameType,
        subtype: u8,
        fc_flags: u16,
        body: &[u8],
    ) {
        let [addr1, _, _] = addrs;
        let hwsim_tx = MacAddress::new(self.chips[sender_idx].mac);
        let ieee80211 = build_3addr_ieee_frame(addrs, frame_type, subtype, fc_flags, body);

        let msg = wifi::create_hwsim_msg_from_frame(
            &ieee80211,
            &addr1,
            WIFI_CHANNEL_1_FREQ_MHZ,
            Some(&hwsim_tx),
        )
        .expect("Failed to create HwsimMsg");

        let bytes = msg.encode_to_vec().expect("Failed to encode HwsimMsg");
        self.chips[sender_idx]
            .sink_tx
            .send(Bytes::from(bytes))
            .await
            .expect("Failed to send 3-address station frame");
    }

    async fn transmit_ftm_request(&mut self, sender_idx: usize, da: MacAddress, trigger: u8) {
        let body = [category::PUBLIC, public_action::FTM_REQUEST, trigger];
        self.transmit_3addr_station_frame(
            sender_idx,
            da,
            FrameType::Management,
            management_subtype::ACTION,
            &body,
        )
        .await;
    }

    pub async fn when_chip_transmits_ftm_request(
        &mut self,
        sender_idx: usize,
        receiver_idx: usize,
    ) {
        let da = MacAddress::new(self.chips[receiver_idx].mac);
        self.transmit_ftm_request(sender_idx, da, FTM_TRIGGER_START).await;
    }

    pub async fn when_chip_transmits_ftm_stop_request(
        &mut self,
        sender_idx: usize,
        receiver_idx: usize,
    ) {
        let da = MacAddress::new(self.chips[receiver_idx].mac);
        self.transmit_ftm_request(sender_idx, da, FTM_TRIGGER_STOP).await;
    }

    pub async fn then_chip_receives_ftm_measurement_rtt_ps(
        &mut self,
        chip_idx: usize,
        expected_rtt_ps: u64,
        tolerance_ps: u64,
    ) {
        self.then_chip_receives_ftm_responses_with_responder(
            chip_idx,
            expected_rtt_ps,
            tolerance_ps,
            None,
            None,
        )
        .await;
    }

    pub async fn when_chip_transmits_qos_cf_ack_with_ftm_bytes(
        &mut self,
        sender_idx: usize,
        receiver_idx: usize,
    ) {
        let da = MacAddress::new(self.chips[receiver_idx].mac);
        let body = [category::PUBLIC, public_action::FTM_REQUEST, FTM_TRIGGER_START, 0];
        self.transmit_3addr_station_frame(
            sender_idx,
            da,
            FrameType::Data,
            u8::from(DataSubType::QosCfAck),
            &body,
        )
        .await;
    }

    pub async fn then_chip_receives_data_subtype(
        &mut self,
        receiver_idx: usize,
        expected_subtype: DataSubType,
    ) {
        let chip = &mut self.chips[receiver_idx];
        let timeout = tokio::time::sleep(std::time::Duration::from_secs(3));
        tokio::pin!(timeout);

        loop {
            tokio::select! {
                Some(bytes) = chip.stream_rx.recv() => {
                    if let Ok(msg) = HwsimMsg::decode_full(&bytes)
                        && usize::try_from(msg.nl_hdr.nlmsg_len) == Ok(bytes.len())
                    {
                        if msg.hwsim_hdr.hwsim_cmd != HwsimCmd::Frame {
                            continue;
                        }
                        if let Ok(frame) = HwsimFrame::parse(&msg) {
                            assert!(
                                frame.ieee80211.is_data(),
                                "Expected data frame, got fc={:#06x}",
                                frame.ieee80211.get_fc()
                            );
                            assert_eq!(
                                frame.ieee80211.stype(),
                                u8::from(expected_subtype),
                                "Expected data subtype {:?}, got {}",
                                expected_subtype,
                                frame.ieee80211.stype()
                            );
                            return;
                        }
                    }
                }
                () = &mut timeout => {
                    panic!("Timeout waiting for data frame with subtype {:?} on chip {}", expected_subtype, chip.id);
                }
            }
        }
    }

    pub async fn when_global_stats_are_captured(&mut self) {
        self.baseline_stats = Some(self.wifi_client.get_global_stats_proto().await.unwrap());
    }

    pub async fn when_chip_transmits_malformed_packet(&mut self, chip_idx: usize) {
        self.chips[chip_idx].sink_tx.send(bytes::Bytes::from(vec![0x00, 0x01])).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    pub async fn then_client_errors_increased_by(&self, expected_increase: i32) {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let final_stats = self.wifi_client.get_global_stats_proto().await.unwrap();
        assert_eq!(
            final_stats.client_errors(),
            self.baseline_stats.as_ref().unwrap().client_errors() + expected_increase
        );
    }

    pub async fn then_frame_errors_increased_by(&self, expected_increase: i32) {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let final_stats = self.wifi_client.get_global_stats_proto().await.unwrap();
        assert_eq!(
            final_stats.frame_errors(),
            self.baseline_stats.as_ref().unwrap().frame_errors() + expected_increase
        );
    }

    pub async fn when_ap_is_deleted(&mut self, ap_id: u32) {
        self.ap_client.destroy_ap(ap_id).await.unwrap();
    }

    pub async fn when_chip_is_deleted_closing_test_channels(&mut self, chip_id: u32) {
        self.wifi_client.delete(ChipId(chip_id)).await.expect("Failed to delete chip");
        self.chips.retain(|c| c.id != chip_id);
    }

    #[cfg(target_os = "linux")]
    pub fn when_gateway_downlink_stream_closed(&mut self) {
        self.gateway_downlink_tx = None;
    }

    pub async fn then_chip_is_not_found(&self, chip_id: u32) {
        let chip = self.wifi_client.read(ChipId(chip_id)).await;
        assert!(chip.is_err());
    }

    pub async fn then_initial_chip_count_is(&self, expected: usize) {
        let actual =
            self.wifi_client.initial_chip_count().await.expect("Failed to read initial_chip_count");
        assert_eq!(actual, expected, "unexpected initial_chips entry count");
    }

    pub fn then_error_stats_are_empty(&self) {
        assert_eq!(self.error_stats.snapshot(), &[]);
    }

    pub fn then_error_stats_equal(&self, expected: &[(u32, u32)]) {
        assert_eq!(self.error_stats.snapshot().as_slice(), expected);
    }

    pub fn then_chip_has_no_pending_tx_info(&mut self, chip_idx: usize) {
        while let Ok(bytes) = self.chips[chip_idx].stream_rx.try_recv() {
            if let Ok(hwsim_msg) = HwsimMsg::decode_full(&bytes) {
                assert_ne!(
                    hwsim_msg.hwsim_hdr.hwsim_cmd,
                    HwsimCmd::TxInfoFrame,
                    "Unexpected TxInfoFrame on chip {}",
                    self.chips[chip_idx].id
                );
            }
        }
    }

    pub async fn then_global_client_errors_increased_by(&self, expected_increase: i32) {
        let baseline = self.baseline_stats.as_ref().unwrap();
        let final_stats = self.wifi_client.get_global_stats_proto().await.unwrap();
        assert_eq!(final_stats.client_errors(), baseline.client_errors() + expected_increase);
        assert_eq!(final_stats.frame_errors(), baseline.frame_errors());
        assert_eq!(final_stats.other_errors(), baseline.other_errors());
    }

    pub async fn when_chip_sends_hwsim_add_mac_addr(&mut self, chip_idx: usize, mac: [u8; 6]) {
        let radio_mac = self.chips[chip_idx].mac;
        let bytes = build_hwsim_mac_addr_cmd(HwsimCmd::AddMacAddr, Some(radio_mac), Some(mac));
        self.when_chip_sends_hwsim_bytes(chip_idx, bytes).await;
    }

    pub async fn when_chip_sends_hwsim_del_mac_addr(&mut self, chip_idx: usize, mac: [u8; 6]) {
        let radio_mac = self.chips[chip_idx].mac;
        let bytes = build_hwsim_mac_addr_cmd(HwsimCmd::DelMacAddr, Some(radio_mac), Some(mac));
        self.when_chip_sends_hwsim_bytes(chip_idx, bytes).await;
    }

    pub async fn when_chip_sends_malformed_hwsim_add_mac_addr(&mut self, chip_idx: usize) {
        let radio_mac = self.chips[chip_idx].mac;
        let bytes = build_hwsim_mac_addr_cmd(HwsimCmd::AddMacAddr, Some(radio_mac), None);
        self.when_chip_sends_hwsim_bytes(chip_idx, bytes).await;
    }

    pub async fn given_two_chips_with_drained_rx(&mut self) {
        let _ = self.given_a_chip(1).await;
        let _ = self.given_a_chip(2).await;
        self.when_chip_rx_is_drained(0).await;
        self.when_chip_rx_is_drained(1).await;
    }

    pub async fn when_chip_rx_is_drained(&mut self, chip_idx: usize) {
        while self.chips[chip_idx].stream_rx.try_recv().is_ok() {}
    }

    pub async fn then_chip_receives_tx_ack(&mut self, chip_idx: usize) {
        let acked = recv_next_tx_info_ack(&mut self.chips[chip_idx]).await;
        assert!(acked, "Expected TxInfoFrame ACK (HWSIM_TX_STAT_ACK set), but frame was NACKed");
    }

    pub async fn then_chip_receives_tx_nack(&mut self, chip_idx: usize) {
        let acked = recv_next_tx_info_ack(&mut self.chips[chip_idx]).await;
        assert!(
            !acked,
            "Expected TxInfoFrame NACK (HWSIM_TX_STAT_ACK cleared), but frame was ACKed"
        );
    }

    async fn when_chip_sends_hwsim_bytes(&mut self, sender_idx: usize, bytes: Vec<u8>) {
        self.chips[sender_idx].sink_tx.send(Bytes::from(bytes)).await.unwrap();
    }

    async fn when_chip_sends_ieee80211(
        &mut self,
        sender_idx: usize,
        ieee: &Ieee80211,
        dst_hwsim: [u8; 6],
        freq: u32,
    ) {
        let src_mac = self.chips[sender_idx].mac;
        let msg = wifi::create_hwsim_msg_from_frame(
            ieee,
            &MacAddress::new(dst_hwsim),
            freq,
            Some(&MacAddress::new(src_mac)),
        )
        .unwrap();
        self.when_chip_sends_hwsim_bytes(sender_idx, msg.encode_to_vec().unwrap()).await;
    }

    pub async fn when_chip_sends_beacon(&mut self, chip_idx: usize, freq: u32) {
        let mac = self.chips[chip_idx].mac;
        let beacon = build_p2p_mgmt_frame(management_subtype::BEACON, BROADCAST_MAC, mac, mac, &[]);
        self.when_chip_sends_ieee80211(chip_idx, &beacon, BROADCAST_MAC, freq).await;
    }

    pub async fn when_chip_sends_p2p_go_beacon_from(
        &mut self,
        chip_idx: usize,
        go_mac: [u8; 6],
        freq: u32,
    ) {
        let body = build_p2p_mgmt_with_fixed_params_body(P2P_GROUP_CAP_GO);
        let beacon =
            build_p2p_mgmt_frame(management_subtype::BEACON, BROADCAST_MAC, go_mac, go_mac, &body);
        self.when_chip_sends_ieee80211(chip_idx, &beacon, BROADCAST_MAC, freq).await;
    }

    pub async fn when_chip_sends_p2p_data_from(
        &mut self,
        sender_idx: usize,
        src_mac: [u8; 6],
        dst_mac: [u8; 6],
        bssid: [u8; 6],
        payload: &[u8],
        freq: u32,
    ) {
        let hwsim_mac = self.chips[sender_idx].mac;
        let bytes = crate::hwsim_helper::build_ibss_data_hwsim(
            src_mac, dst_mac, bssid, hwsim_mac, freq, payload,
        );
        self.when_chip_sends_hwsim_bytes(sender_idx, bytes.to_vec()).await;
    }

    pub async fn when_chip_sends_p2p_listen_probe_ch11(&mut self, chip_idx: usize, listen_ch: u8) {
        let mac = self.chips[chip_idx].mac;
        let [c0, c1, c2] = P2P_LISTEN_COUNTRY;
        let body = build_p2p_ie(&[
            P2P_ATTR_LISTEN_CHANNEL,
            P2P_LISTEN_CH_ATTR_LEN,
            0,
            c0,
            c1,
            c2,
            P2P_OPERATING_CLASS_24GHZ,
            listen_ch,
        ]);
        let listen_probe = build_p2p_mgmt_frame(
            management_subtype::PROBE_REQUEST,
            BROADCAST_MAC,
            mac,
            BROADCAST_MAC,
            &body,
        );
        self.when_chip_sends_ieee80211(
            chip_idx,
            &listen_probe,
            BROADCAST_MAC,
            WIFI_CHANNEL_11_FREQ_MHZ,
        )
        .await;
    }

    pub async fn when_chip_sends_scan_probe_request(
        &mut self,
        chip_idx: usize,
        ssid: &[u8],
        freq: u32,
    ) {
        let mac = self.chips[chip_idx].mac;
        self.when_chip_sends_scan_probe_from_mac(chip_idx, mac, ssid, freq).await;
    }

    pub async fn when_chip_sends_scan_probe_from_mac(
        &mut self,
        chip_idx: usize,
        src_mac: [u8; 6],
        ssid: &[u8],
        freq: u32,
    ) {
        let ssid_body = [&[tags::SSID, u8::try_from(ssid.len()).unwrap()][..], ssid].concat();
        let scan_probe = build_p2p_mgmt_frame(
            management_subtype::PROBE_REQUEST,
            BROADCAST_MAC,
            src_mac,
            BROADCAST_MAC,
            &ssid_body,
        );
        self.when_chip_sends_ieee80211(chip_idx, &scan_probe, BROADCAST_MAC, freq).await;
    }

    pub async fn when_chip_sends_p2p_probe_response(
        &mut self,
        chip_idx: usize,
        dst: [u8; 6],
        group_cap: u8,
        freq: u32,
    ) {
        let mac = self.chips[chip_idx].mac;
        let body = build_p2p_mgmt_with_fixed_params_body(group_cap);
        let probe_resp =
            build_p2p_mgmt_frame(management_subtype::PROBE_RESPONSE, dst, mac, mac, &body);
        self.when_chip_sends_ieee80211(chip_idx, &probe_resp, dst, freq).await;
    }

    pub async fn when_chip_sends_p2p_public_action(
        &mut self,
        sender_idx: usize,
        dst: [u8; 6],
        p2p_action_subtype: u8,
        freq: u32,
    ) {
        let src = self.chips[sender_idx].mac;
        let body = [
            &[category::PUBLIC, public_action::VENDOR_SPECIFIC][..],
            &p2p::OUI,
            &[p2p::OUI_TYPE, p2p_action_subtype],
        ]
        .concat();
        let action = build_p2p_mgmt_frame(management_subtype::ACTION, dst, src, dst, &body);
        self.when_chip_sends_ieee80211(sender_idx, &action, dst, freq).await;
    }

    pub async fn then_chip_reachability_at(
        &mut self,
        sender_idx: usize,
        dst_mac: [u8; 6],
        now_ms: u64,
        freq: u32,
        expected_ack: bool,
    ) {
        self.given_mock_clock_millis(now_ms);
        let src_mac = self.chips[sender_idx].mac;
        let eth = Self::create_ethernet_frame(&src_mac, &dst_mac, b"Probe");
        let msg = wrap_ethernet_in_hwsim(&eth, &P2P_TEST_BSSID, &dst_mac, &src_mac, freq).unwrap();
        self.when_chip_sends_hwsim_bytes(sender_idx, msg).await;
        let acked = recv_next_tx_info_ack(&mut self.chips[sender_idx]).await;
        assert_eq!(acked, expected_ack, "t={now_ms}ms freq={freq}MHz");
    }

    pub async fn when_chip_sends_hosted_ap_qos_data_pm0(&mut self, sender_idx: usize, freq: u32) {
        let src_mac = self.chips[sender_idx].mac;
        let frame = Ieee80211ToAp {
            version: 0,
            ftype: FrameType::Data,
            stype: u8::from(DataSubType::QosData),
            destination: MacAddress::new(AP_BSSID),
            source: MacAddress::new(src_mac),
            bssid: MacAddress::new(AP_BSSID),
            duration_id: 0,
            seq_ctrl: 1,
            qos_ctrl: Some([0, 0]),
            protected: 0,
            order: 0,
            more_frags: 0,
            retry: 0,
            pm: 0,
            more_data: 0,
            payload: [&LLC_SNAP_IPV4_HEADER[..], &HOSTED_AP_QOS_DATA_PAYLOAD].concat(),
        };
        let ieee: Ieee80211 = frame.try_into().unwrap();
        self.when_chip_sends_ieee80211(sender_idx, &ieee, AP_BSSID, freq).await;
    }

    pub async fn when_chip_sends_to_ap_ethernet(
        &mut self,
        sender_idx: usize,
        dst_mac: [u8; 6],
        payload: &[u8],
        freq: u32,
    ) {
        let src_mac = self.chips[sender_idx].mac;
        let eth = Self::create_ethernet_frame(&src_mac, &dst_mac, payload);
        let to_ds_msg = wrap_ethernet_in_hwsim(&eth, &AP_BSSID, &AP_BSSID, &src_mac, freq).unwrap();
        self.when_chip_sends_hwsim_bytes(sender_idx, to_ds_msg).await;
    }

    pub async fn when_chip_sends_intrabss_action(
        &mut self,
        sender_idx: usize,
        dst_mac: [u8; 6],
        bssid: [u8; 6],
        freq: u32,
    ) {
        let src_mac = self.chips[sender_idx].mac;
        let body = [category::PUBLIC, public_action::VENDOR_SPECIFIC];
        let action =
            build_p2p_mgmt_frame(management_subtype::ACTION, dst_mac, src_mac, bssid, &body);
        self.when_chip_sends_ieee80211(sender_idx, &action, dst_mac, freq).await;
    }

    pub async fn then_chip_receives_intrabss_action(
        &mut self,
        receiver_idx: usize,
        expected_src: [u8; 6],
        expected_bssid: [u8; 6],
    ) {
        let deadline = Self::dl_3s();
        let chip = &mut self.chips[receiver_idx];
        loop {
            let ieee = Self::recv_next_ieee80211(chip, deadline, "intra-BSS Action frame").await;
            if ieee.is_mgmt() && ieee.stype() == management_subtype::ACTION {
                assert_eq!(ieee.get_source(), MacAddress::new(expected_src));
                assert_eq!(ieee.get_bssid(), Some(MacAddress::new(expected_bssid)));
                return;
            }
        }
    }

    pub async fn then_other_errors_increased_by(&mut self, expected_increase: i32) {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let final_stats = self.wifi_client.get_global_stats_proto().await.unwrap();
        assert_eq!(
            final_stats.other_errors(),
            self.baseline_stats.as_ref().unwrap().other_errors() + expected_increase
        );
    }

    pub async fn then_hostapd_frames_tx_increased_by(&mut self, expected_increase: i32) {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let final_stats = self.wifi_client.get_global_stats_proto().await.unwrap();
        assert_eq!(
            final_stats.hostapd_frames_tx(),
            self.baseline_stats.as_ref().unwrap().hostapd_frames_tx() + expected_increase
        );
        // refresh baseline since test_hostapd_and_network_tx_stats does sequential
        // checks
        self.baseline_stats = Some(final_stats);
    }

    pub async fn then_network_packets_tx_increased_by(&mut self, expected_increase: i32) {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let final_stats = self.wifi_client.get_global_stats_proto().await.unwrap();
        assert_eq!(
            final_stats.network_packets_tx(),
            self.baseline_stats.as_ref().unwrap().network_packets_tx() + expected_increase
        );
        self.baseline_stats = Some(final_stats);
    }

    pub async fn then_max_upload_throughput_is_greater_than(&mut self, expected_min: f32) {
        let final_stats = self.wifi_client.get_global_stats_proto().await.unwrap();
        assert!(
            final_stats.max_upload_throughput() > expected_min,
            "max_upload_throughput {} is not greater than {}",
            final_stats.max_upload_throughput(),
            expected_min
        );
    }

    pub async fn then_p2p_tx_count_is(&self, chip_idx: usize, expected: u64) {
        use netsim_model::ChipClient;
        let stats = self.wifi_client.read_statistics().await.unwrap();
        let chip_id = self.chips[chip_idx].id;
        let chip_stats = stats.iter().find(|s| s.id == chip_id).unwrap();
        assert_eq!(chip_stats.p2p_tx_count, expected);
    }

    pub async fn then_p2p_rx_count_is(&self, chip_idx: usize, expected: u64) {
        use netsim_model::ChipClient;
        let stats = self.wifi_client.read_statistics().await.unwrap();
        let chip_id = self.chips[chip_idx].id;
        let chip_stats = stats.iter().find(|s| s.id == chip_id).unwrap();
        assert_eq!(chip_stats.p2p_rx_count, expected);
    }

    pub async fn given_default_open_ap(&mut self) {
        let ap_config = ap_actor::ApConfig {
            ssid: "AndroidWifi".to_string(),
            bssid: ap_actor::expected_default_ap_bssid(),
            channel: 1,
            beacon_interval: 50,
            wpa_passphrase: None,
            ..Default::default()
        };
        self.ap_client
            .create_ap(Some(0), ap_config)
            .await
            .expect("Failed to create default open AP (ID 0)");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    pub async fn given_raw_chip(&mut self, id_val: u32, sta_mac: [u8; 6]) {
        let chip = self.create_chip_channels(id_val, id_val, sta_mac).await;
        self.raw_chips.insert(id_val, chip);
    }

    pub async fn given_raw_chip_registered_with_nullfunc(
        &mut self,
        id_val: u32,
        sta_mac: [u8; 6],
        hwsim_addr: [u8; 6],
        bssid: [u8; 6],
        freq: u32,
    ) {
        self.given_raw_chip(id_val, sta_mac).await;
        self.when_raw_chip_sends_nullfunc(id_val, hwsim_addr, bssid, freq).await;
        self.when_raw_chip_rx_drained(id_val);
    }

    pub async fn given_raw_chip_associated_to_ap(
        &mut self,
        id_val: u32,
        sta: [u8; 6],
        hw: [u8; 6],
        bssid: [u8; 6],
        freq: u32,
    ) {
        self.given_raw_chip(id_val, sta).await;
        let stype = management_subtype::ASSOCIATION_REQUEST;
        let ieee = build_p2p_mgmt_frame(stype, bssid, sta, bssid, &Self::assoc_request_payload());
        let [bssid, hw] = [bssid, hw].map(MacAddress::new);
        let msg = create_hwsim_msg_from_frame(&ieee, &bssid, freq, Some(&hw)).unwrap();
        let chip = self.raw_chips.get_mut(&id_val).expect("Chip not found");
        chip.sink_tx.send(Bytes::from(msg.encode_to_vec().unwrap())).await.expect("send AssocReq");
        let deadline = Self::dl_3s();
        while {
            let rx = Self::recv_next_ieee80211(chip, deadline, "AssocRsp").await;
            !rx.is_mgmt() || rx.stype() != management_subtype::ASSOCIATION_RESPONSE
        } {}
    }

    pub async fn given_raw_chip_registered_with_data(
        &mut self,
        id_val: u32,
        sta_mac: [u8; 6],
        hwsim_addr: [u8; 6],
        dst_mac: [u8; 6],
        bssid: [u8; 6],
        freq: u32,
    ) {
        self.given_raw_chip(id_val, sta_mac).await;
        self.when_raw_chip_sends_to_ds_data(
            id_val,
            hwsim_addr,
            dst_mac,
            bssid,
            freq,
            b"RegisterChip",
        )
        .await;
        self.when_raw_chip_rx_drained(id_val);
    }

    pub fn when_raw_chip_rx_drained(&mut self, id_val: u32) {
        if let Some(chip) = self.raw_chips.get_mut(&id_val) {
            while chip.stream_rx.try_recv().is_ok() {}
        }
    }

    pub async fn when_raw_chip_sends_3addr_data(
        &mut self,
        chip_id: ChipId,
        freq: u32,
        spec: &Raw3AddrDataFrame<'_>,
    ) {
        let chip = self.raw_chips.get_mut(&chip_id.0).expect("Chip not found");
        let dir_bits = match spec.direction {
            FrameDirection::ToAp => FC_TO_DS_BIT,
            FrameDirection::FromAp => FC_FROM_DS_BIT,
        };
        let fc_flags = dir_bits | if spec.protected { FC_PROTECTED_BIT } else { 0 };
        let ieee80211 = build_3addr_ieee_frame(
            [
                MacAddress::new(spec.addrs[0]),
                MacAddress::new(spec.addrs[1]),
                MacAddress::new(spec.addrs[2]),
            ],
            FrameType::Data,
            u8::from(DataSubType::Data),
            fc_flags,
            spec.payload,
        );
        let hwsim_tx = MacAddress::new(chip.mac);
        let msg = create_hwsim_msg_from_frame(
            &ieee80211,
            &MacAddress::new(spec.addrs[0]),
            freq,
            Some(&hwsim_tx),
        )
        .expect("Failed to wrap 3-addr Data frame");
        chip.sink_tx.send(Bytes::from(msg.encode_to_vec().unwrap())).await.unwrap();
        assert!(
            recv_next_tx_info_ack(chip).await,
            "Expected ACK on Data frame from chip {chip_id}"
        );
    }

    pub async fn then_raw_chip_receives_exact_data(
        &mut self,
        chip_id: ChipId,
        expected: &Raw3AddrDataFrame<'_>,
    ) {
        let (expected_to_ds, expected_from_ds) = match expected.direction {
            FrameDirection::ToAp => (true, false),
            FrameDirection::FromAp => (false, true),
        };
        let chip = self.raw_chips.get_mut(&chip_id.0).expect("Chip not found");
        let deadline = Self::dl_3s();
        while let Ok(Some(bytes)) = tokio::time::timeout_at(deadline, chip.stream_rx.recv()).await {
            let Some(frame) = Self::decode_rx_hwsim_frame(&bytes) else {
                continue;
            };
            if frame.ieee80211.is_data() {
                assert_eq!(
                    frame.ieee80211.is_to_ds(),
                    expected_to_ds,
                    "ToDS mismatch on chip {chip_id}"
                );
                assert_eq!(
                    frame.ieee80211.is_from_ds(),
                    expected_from_ds,
                    "FromDS mismatch on chip {chip_id}"
                );
                assert_eq!(
                    frame.ieee80211.needs_decryption(),
                    expected.protected,
                    "Protected bit mismatch on chip {chip_id}"
                );
                assert_eq!(
                    frame.ieee80211.get_addr1(),
                    MacAddress::new(expected.addrs[0]),
                    "Addr1 mismatch on chip {chip_id}"
                );
                assert_eq!(
                    frame.ieee80211.get_addr2(),
                    MacAddress::new(expected.addrs[1]),
                    "Addr2 mismatch on chip {chip_id}"
                );
                assert_eq!(
                    frame.ieee80211.get_addr3(),
                    MacAddress::new(expected.addrs[2]),
                    "Addr3 mismatch on chip {chip_id}"
                );
                assert_eq!(
                    frame.ieee80211.get_payload(),
                    expected.payload,
                    "Payload mismatch on chip {chip_id}"
                );
                return;
            }
        }
        panic!("Timeout waiting for Data frame on raw chip {chip_id}");
    }

    pub async fn when_raw_chip_sends_nullfunc(
        &mut self,
        id_val: u32,
        hwsim_addr: [u8; 6],
        bssid: [u8; 6],
        freq: u32,
    ) {
        let chip = self.raw_chips.get_mut(&id_val).expect("Chip not found");
        let sta_mac = chip.mac;
        let nullfunc =
            crate::hwsim_helper::build_to_ds_nullfunc_hwsim(sta_mac, hwsim_addr, bssid, freq);
        chip.sink_tx.send(nullfunc).await.expect("Failed to send NullFunc");
        assert!(
            recv_next_tx_info_ack(chip).await,
            "Expected TxInfoFrame ACK on NullFunc from chip {id_val}"
        );
    }

    fn decode_rx_hwsim_frame(bytes: &[u8]) -> Option<HwsimFrame> {
        let msg = HwsimMsg::decode_full(bytes).ok()?;
        (msg.hwsim_hdr.hwsim_cmd == HwsimCmd::Frame).then(|| HwsimFrame::parse(&msg).ok()).flatten()
    }

    pub async fn when_raw_chip_probes(&mut self, chip_id: ChipId, hwsim_addr: [u8; 6], freq: u32) {
        let chip = self.raw_chips.get_mut(&chip_id.0).expect("Chip not found");
        let bcast = MacAddress::new(BROADCAST_MAC);
        let ieee = build_p2p_mgmt_frame(
            management_subtype::PROBE_REQUEST,
            BROADCAST_MAC,
            chip.mac,
            BROADCAST_MAC,
            &[tags::SSID, 0],
        );
        let hwsim = MacAddress::new(hwsim_addr);
        let msg = wifi::create_hwsim_msg_from_frame(&ieee, &bcast, freq, Some(&hwsim)).unwrap();
        chip.sink_tx.send(Bytes::from(msg.encode_to_vec().unwrap())).await.unwrap();
        assert!(recv_next_tx_info_ack(chip).await, "Expected ACK on ProbeReq from {chip_id}");
    }

    pub async fn then_raw_chip_gets_mgmt_with_freq(
        &mut self,
        chip_id: ChipId,
        subtype: u8,
        bssid: [u8; 6],
        freq: u32,
        forbidden: Option<[u8; 6]>,
        skip_freq: Option<u32>,
    ) {
        let chip = self.raw_chips.get_mut(&chip_id.0).expect("Chip not found");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(800);
        while let Ok(Some(bytes)) = tokio::time::timeout_at(deadline, chip.stream_rx.recv()).await {
            let Some(f) = Self::decode_rx_hwsim_frame(&bytes)
                .filter(|f| f.ieee80211.is_mgmt() && f.ieee80211.stype() == subtype)
            else {
                continue;
            };
            if let Some(bad) = forbidden {
                assert_ne!(f.ieee80211.get_bssid(), Some(MacAddress::new(bad)));
            }
            if f.ieee80211.get_bssid() == Some(MacAddress::new(bssid)) {
                if skip_freq.is_some() && f.attrs.freq == skip_freq {
                    continue;
                }
                assert_eq!(f.attrs.freq, Some(freq));
                return;
            }
        }
        panic!("Timeout waiting for mgmt {subtype} on {chip_id}");
    }

    pub async fn then_raw_chip_gets_no_mgmt(
        &mut self,
        chip_id: ChipId,
        subtype: u8,
        forbidden: [u8; 6],
        ms: u64,
    ) {
        let chip = self.raw_chips.get_mut(&chip_id.0).expect("Chip not found");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(ms);
        while let Ok(Some(bytes)) = tokio::time::timeout_at(deadline, chip.stream_rx.recv()).await {
            if let Some(f) = Self::decode_rx_hwsim_frame(&bytes)
                .filter(|f| f.ieee80211.is_mgmt() && f.ieee80211.stype() == subtype)
            {
                assert_ne!(f.ieee80211.get_bssid(), Some(MacAddress::new(forbidden)));
            }
        }
    }

    pub async fn when_raw_chip_sends_hosted_null_frame(
        &mut self,
        id: ChipId,
        hwsim_addr: [u8; 6],
        bssid: [u8; 6],
        stype: DataSubType,
        protected: bool,
    ) -> bool {
        let chip = self.raw_chips.get_mut(&id.0).expect("Chip not found");
        let bssid_mac = MacAddress::new(bssid);
        let null_frame = Ieee80211ToAp {
            version: 0,
            ftype: FrameType::Data,
            stype: u8::from(stype),
            destination: bssid_mac,
            source: MacAddress::new(chip.mac),
            bssid: bssid_mac,
            duration_id: 0,
            seq_ctrl: 0,
            qos_ctrl: (stype == DataSubType::QosNodata).then_some(QOS_CTRL_EMPTY),
            protected: u8::from(protected),
            order: 0,
            more_frags: 0,
            retry: 0,
            pm: 0,
            more_data: 0,
            payload: vec![],
        };
        let ieee: Ieee80211 = null_frame.try_into().unwrap();
        let hwsim_mac = MacAddress::new(hwsim_addr);
        let msg = create_hwsim_msg_from_frame(
            &ieee,
            &bssid_mac,
            WIFI_CHANNEL_1_FREQ_MHZ,
            Some(&hwsim_mac),
        )
        .unwrap();
        chip.sink_tx.send(Bytes::from(msg.encode_to_vec().unwrap())).await.unwrap();
        recv_next_tx_info_ack(chip).await
    }

    pub async fn when_raw_chip_sends_to_ds_ethernet(
        &mut self,
        id_val: u32,
        hwsim_addr: [u8; 6],
        bssid: [u8; 6],
        freq: u32,
        eth: &[u8],
    ) {
        let chip = self.raw_chips.get_mut(&id_val).expect("Chip not found");
        let uplink = crate::hwsim_helper::build_to_ds_data_hwsim(eth, bssid, hwsim_addr, freq);
        chip.sink_tx.send(uplink).await.expect("Failed to send ToDS data");
        assert!(
            recv_next_tx_info_ack(chip).await,
            "Expected TxInfoFrame ACK on ToDS data from chip {id_val}"
        );
    }

    pub async fn when_raw_chip_sends_to_ds_data(
        &mut self,
        id_val: u32,
        hwsim_addr: [u8; 6],
        dst_mac: [u8; 6],
        bssid: [u8; 6],
        freq: u32,
        payload: &[u8],
    ) {
        let chip_mac = self.raw_chips.get(&id_val).expect("Chip not found").mac;
        let eth = Self::create_ethernet_frame(&chip_mac, &dst_mac, payload);
        self.when_raw_chip_sends_to_ds_ethernet(id_val, hwsim_addr, bssid, freq, &eth).await;
    }

    pub async fn when_raw_chip_sends_ibss_data(
        &mut self,
        id_val: u32,
        hwsim_addr: [u8; 6],
        dst_mac: [u8; 6],
        bssid: [u8; 6],
        freq: u32,
        payload: &[u8],
    ) {
        let chip = self.raw_chips.get_mut(&id_val).expect("Chip not found");
        let ibss = crate::hwsim_helper::build_ibss_data_hwsim(
            chip.mac, dst_mac, bssid, hwsim_addr, freq, payload,
        );
        chip.sink_tx.send(ibss).await.expect("Failed to send IBSS data");
        assert!(
            !recv_next_tx_info_ack(chip).await,
            "Expected unacked TxInfoFrame on multi-peer unknown-unicast flood from chip {id_val}"
        );
    }

    pub fn when_gateway_injects_downlink(
        &self,
        src_mac: &[u8; 6],
        dst_mac: &[u8; 6],
        payload: &[u8],
    ) {
        let eth = Self::create_ethernet_frame(src_mac, dst_mac, payload);
        self.when_gateway_injects_downlink_ethernet(eth);
    }

    pub fn when_gateway_injects_downlink_ethernet(&self, eth: Vec<u8>) {
        let gw = self.mock_gateway.as_ref().expect("MockGateway not configured");
        gw.inject_downlink_ethernet(eth);
    }

    pub async fn when_witness_chip_observes_beacons(
        &mut self,
        id_val: u32,
        expected_bssid: [u8; 6],
        expected_rx_hwsim: [u8; 6],
        count: usize,
    ) {
        for _ in 0..count {
            self.then_raw_chip_receives_beacon(id_val, expected_bssid, expected_rx_hwsim).await;
        }
    }

    pub async fn then_raw_chip_receives_beacon(
        &mut self,
        id_val: u32,
        expected_bssid: [u8; 6],
        expected_rx_hwsim: [u8; 6],
    ) {
        let chip = self.raw_chips.get_mut(&id_val).expect("Chip not found");
        let timeout = tokio::time::sleep(std::time::Duration::from_millis(800));
        tokio::pin!(timeout);

        loop {
            tokio::select! {
                Some(bytes) = chip.stream_rx.recv() => {
                    if let Ok(hwsim_msg) = netsim_packets::HwsimMsg::decode_full(&bytes)
                        && hwsim_msg.hwsim_hdr.hwsim_cmd == netsim_packets::HwsimCmd::Frame
                        && let Ok(frame) = netsim_packets::HwsimFrame::parse(&hwsim_msg)
                        && frame.ieee80211.is_mgmt()
                        && frame.ieee80211.stype() == netsim_packets::management_subtype::BEACON
                    {
                        assert_eq!(
                            frame.ieee80211.get_bssid(),
                            Some(MacAddress::new(expected_bssid)),
                            "Beacon BSSID mismatch on chip {id_val}"
                        );
                        assert_eq!(
                            frame.attrs.receiver,
                            Some(MacAddress::new(expected_rx_hwsim)),
                            "Beacon receiver hwsim mismatch on chip {id_val}"
                        );
                        return;
                    }
                }
                () = &mut timeout => {
                    panic!("Timeout waiting for AP Beacon on chip {id_val}");
                }
            }
        }
    }

    pub async fn then_raw_chip_receives_downlink(
        &mut self,
        id_val: u32,
        expected_payload: &[u8],
        expected_dst_mac: [u8; 6],
        expected_rx_hwsim: [u8; 6],
        expected_freq: Option<u32>,
    ) {
        let chip = self.raw_chips.get_mut(&id_val).expect("Chip not found");
        let timeout = tokio::time::sleep(std::time::Duration::from_millis(800));
        tokio::pin!(timeout);

        loop {
            tokio::select! {
                Some(bytes) = chip.stream_rx.recv() => {
                    if let Ok(hwsim_msg) = netsim_packets::HwsimMsg::decode_full(&bytes)
                        && hwsim_msg.hwsim_hdr.hwsim_cmd == netsim_packets::HwsimCmd::Frame
                        && let Ok(frame) = netsim_packets::HwsimFrame::parse(&hwsim_msg)
                        && let Ok(eth) = crate::hwsim_helper::unwrap_hwsim_to_ethernet(&bytes)
                        && eth.len() >= expected_payload.len()
                        && eth.windows(expected_payload.len()).any(|w| w == expected_payload)
                    {
                        let mut dst_mac = [0u8; 6];
                        dst_mac.copy_from_slice(&eth[0..6]);
                        assert_eq!(
                            dst_mac, expected_dst_mac,
                            "Downlink destination MAC mismatch on chip {id_val}"
                        );
                        assert_eq!(
                            frame.attrs.receiver,
                            Some(MacAddress::new(expected_rx_hwsim)),
                            "Downlink receiver hwsim mismatch on chip {id_val}"
                        );
                        if let Some(freq) = expected_freq {
                            assert_eq!(
                                frame.attrs.freq,
                                Some(freq),
                                "Downlink frequency mismatch on chip {id_val}"
                            );
                        }
                        return;
                    }
                }
                () = &mut timeout => {
                    panic!(
                        "Timeout waiting for downlink payload {:?} on chip {id_val}",
                        std::str::from_utf8(expected_payload).unwrap_or("<binary>")
                    );
                }
            }
        }
    }

    pub async fn then_raw_chip_receives_ibss_data(
        &mut self,
        id_val: u32,
        expected_payload: &[u8],
        expected_dst_mac: [u8; 6],
        expected_rx_hwsim: [u8; 6],
        expected_freq: u32,
    ) {
        let chip = self.raw_chips.get_mut(&id_val).expect("Chip not found");
        let timeout = tokio::time::sleep(std::time::Duration::from_millis(800));
        tokio::pin!(timeout);

        loop {
            tokio::select! {
                Some(bytes) = chip.stream_rx.recv() => {
                    if let Ok(hwsim_msg) = netsim_packets::HwsimMsg::decode_full(&bytes)
                        && hwsim_msg.hwsim_hdr.hwsim_cmd == netsim_packets::HwsimCmd::Frame
                        && let Ok(frame) = netsim_packets::HwsimFrame::parse(&hwsim_msg)
                        && frame.ieee80211.is_data()
                        && !frame.ieee80211.is_to_ap()
                        && !frame.ieee80211.is_from_ds()
                        && frame.ieee80211.get_payload() == expected_payload
                    {
                        assert_eq!(
                            frame.ieee80211.get_destination(),
                            MacAddress::new(expected_dst_mac),
                            "IBSS destination MAC mismatch on chip {id_val}"
                        );
                        assert_eq!(
                            frame.attrs.receiver,
                            Some(MacAddress::new(expected_rx_hwsim)),
                            "IBSS receiver hwsim mismatch on chip {id_val}"
                        );
                        assert_eq!(
                            frame.attrs.freq,
                            Some(expected_freq),
                            "IBSS frequency mismatch on chip {id_val}"
                        );
                        return;
                    }
                }
                () = &mut timeout => {
                    panic!(
                        "Timeout waiting for IBSS payload {:?} on chip {id_val}",
                        std::str::from_utf8(expected_payload).unwrap_or("<binary>")
                    );
                }
            }
        }
    }

    pub async fn then_raw_chip_receives_no_frames(&mut self, id_val: u32) {
        let _ = self.wifi_client.list().await.expect("Failed to list chips");
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        let chip = self.raw_chips.get_mut(&id_val).expect("Chip not found");
        assert!(
            chip.stream_rx.try_recv().is_err(),
            "Expected no frames on chip {id_val}, but found a frame"
        );
    }

    pub fn given_mock_clock_millis(&self, millis: u64) {
        self.mock_clock.store(millis);
    }

    #[cfg(target_os = "linux")]
    pub fn when_gateway_sends_downlink_frame(&self, frame: &[u8]) {
        let tx = self
            .gateway_downlink_tx
            .as_ref()
            .expect("gateway_downlink_tx must be configured; call new_with_tap_gateway()");
        tx.send(Bytes::copy_from_slice(frame))
            .expect("sending downlink frame into gateway should succeed");
    }

    pub async fn then_chip_receives_ethernet_frame(
        &mut self,
        receiver_idx: usize,
        expected_frame: &[u8],
    ) {
        let chip = &mut self.chips[receiver_idx];
        let timeout = tokio::time::sleep(std::time::Duration::from_secs(3));
        tokio::pin!(timeout);

        loop {
            tokio::select! {
                maybe_pkt = chip.stream_rx.recv() => {
                    let bytes = maybe_pkt.expect("chip stream_rx closed unexpectedly");
                    if let Ok(eth) = crate::hwsim_helper::unwrap_hwsim_to_ethernet(&bytes) {
                        assert_eq!(eth, expected_frame);
                        return;
                    }
                }
                () = &mut timeout => {
                    panic!(
                        "Timed out waiting for downlink Ethernet frame on chip {}",
                        chip.id
                    );
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub async fn then_max_download_throughput_is(&self, expected_mbps: f32) {
        let stats = self.wifi_client.get_global_stats_proto().await.unwrap();
        assert!(
            (stats.max_download_throughput() - expected_mbps).abs() < 1e-6,
            "expected max_download_throughput {} Mbps, got {}",
            expected_mbps,
            stats.max_download_throughput()
        );
    }

    pub async fn given_a_chip_with_randomized_mac(
        &mut self,
        id_val: u32,
        randomized_mac: [u8; 6],
        hw_mac: [u8; 6],
    ) -> u32 {
        let created_id = self.given_a_chip(id_val).await;
        let idx = self.chips.len() - 1;
        self.chips[idx].mac = randomized_mac;

        let dst_mac = [0x00, 0x00, 0x00, 0x00, 0x00, 0xFE];
        let outgoing_eth = Self::create_ethernet_frame(&randomized_mac, &dst_mac, b"DualMapInit");
        let hwsim_packet =
            wrap_ethernet_in_hwsim(&outgoing_eth, &AP_BSSID, &AP_BSSID, &hw_mac, 2412)
                .expect("Failed to wrap dual-mapping init packet");

        self.chips[idx]
            .sink_tx
            .send(Bytes::from(hwsim_packet))
            .await
            .expect("Failed to send dual-mapping init packet");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        loop {
            if self.shared_keys.get_station_bssid(&MacAddress::new(randomized_mac)).is_some() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "Timed out waiting for randomized MAC mapping in SharedKeyStore"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        created_id
    }

    pub fn then_shared_keys_maps_mac_to_bssid(&self, mac: [u8; 6], expected_bssid: [u8; 6]) {
        let mapped = self.shared_keys.get_station_bssid(&MacAddress::new(mac));
        assert_eq!(
            mapped,
            Some(MacAddress::new(expected_bssid)),
            "Expected MAC {mac:02X?} to map to BSSID {expected_bssid:02X?}"
        );
    }

    pub async fn when_chip_sends_mgmt_with_hwsim(
        &mut self,
        chip_idx: usize,
        stype: u8,
        sta_mac: [u8; 6],
        hw_mac: [u8; 6],
        target_bssid: [u8; 6],
        body: &[u8],
    ) {
        let fc = (u16::from(stype) << FC_SUBTYPE_SHIFT)
            | ((FrameType::Management as u16) << FC_TYPE_SHIFT);
        let header = MacHeader3Addr::new(
            FrameControl::new(fc),
            0,
            MacAddress::new(target_bssid),
            MacAddress::new(sta_mac),
            MacAddress::new(target_bssid),
            SequenceControl::new(0),
        );
        let raw = [header.as_bytes(), body].concat();
        let ieee = Ieee80211::decode(&raw).expect("Failed to decode management frame");
        let msg = wifi::create_hwsim_msg_from_frame(
            &ieee,
            &MacAddress::new(target_bssid),
            WIFI_CHANNEL_1_FREQ_MHZ,
            Some(&MacAddress::new(hw_mac)),
        )
        .expect("Failed to wrap management frame in HwsimMsg");
        self.chips[chip_idx]
            .sink_tx
            .send(Bytes::from(msg.encode_to_vec().unwrap()))
            .await
            .expect("Failed to send management frame");
    }

    pub async fn when_chip_sends_nodata_with_hwsim(
        &mut self,
        chip_idx: usize,
        sta_mac: [u8; 6],
        hw_mac: [u8; 6],
        target_bssid: [u8; 6],
    ) {
        let bytes = crate::hwsim_helper::build_to_ds_nullfunc_hwsim(
            sta_mac,
            hw_mac,
            target_bssid,
            WIFI_CHANNEL_1_FREQ_MHZ,
        );
        self.chips[chip_idx].sink_tx.send(bytes).await.expect("Failed to send NullData frame");
    }

    pub async fn then_chip_receives_mgmt_from_bssid(
        &mut self,
        chip_idx: usize,
        expected_stype: u8,
        expected_bssid: [u8; 6],
    ) {
        let _ = self.recv_mgmt_from_bssid(chip_idx, expected_stype, expected_bssid).await;
    }

    pub async fn then_chip_receives_assoc_resp_status(
        &mut self,
        chip_idx: usize,
        expected_bssid: [u8; 6],
        expected_status: u16,
    ) {
        self.then_chip_receives_mgmt_assoc_resp_status(
            chip_idx,
            management_subtype::ASSOCIATION_RESPONSE,
            expected_bssid,
            expected_status,
        )
        .await;
    }

    pub async fn then_chip_receives_reassoc_resp_status(
        &mut self,
        chip_idx: usize,
        expected_bssid: [u8; 6],
        expected_status: u16,
    ) {
        self.then_chip_receives_mgmt_assoc_resp_status(
            chip_idx,
            management_subtype::REASSOCIATION_RESPONSE,
            expected_bssid,
            expected_status,
        )
        .await;
    }

    async fn then_chip_receives_mgmt_assoc_resp_status(
        &mut self,
        chip_idx: usize,
        expected_stype: u8,
        expected_bssid: [u8; 6],
        expected_status: u16,
    ) {
        let ieee = self.recv_mgmt_from_bssid(chip_idx, expected_stype, expected_bssid).await;
        let payload = ieee.get_payload();
        let (fixed, _) = AssociationResponseFixedFields::read_from_prefix(&payload)
            .expect("Invalid mgmt assoc/reassoc response fixed fields");
        assert_eq!(
            fixed.status.get(),
            expected_status,
            "Unexpected mgmt subtype {expected_stype} status from {expected_bssid:02X?}"
        );
    }

    async fn recv_mgmt_from_bssid(
        &mut self,
        chip_idx: usize,
        expected_stype: u8,
        expected_bssid: [u8; 6],
    ) -> Ieee80211 {
        let chip = &mut self.chips[chip_idx];
        let timeout = tokio::time::sleep(std::time::Duration::from_secs(3));
        tokio::pin!(timeout);

        loop {
            tokio::select! {
                Some(bytes) = chip.stream_rx.recv() => {
                    if let Some(ieee) = crate::hwsim_helper::unwrap_hwsim_to_ieee80211(&bytes)
                        && ieee.is_mgmt()
                        && ieee.stype() == expected_stype
                        && ieee.get_bssid() == Some(MacAddress::new(expected_bssid))
                    {
                        return ieee;
                    }
                }
                () = &mut timeout => {
                    panic!(
                        "Timed out waiting for mgmt subtype {expected_stype} from BSSID {expected_bssid:02X?} on chip {}",
                        chip.id
                    );
                }
            }
        }
    }

    pub async fn then_station_removed_from_shared_keys(&self, mac: [u8; 6]) {
        let sta_mac = MacAddress::new(mac);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while self.shared_keys.has_station(&sta_mac) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "Timed out waiting for station {mac:02X?} to be removed from SharedKeyStore"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    pub fn then_hwsim_alias_maps_to(
        &self,
        hw_mac: [u8; 6],
        expected_sta: [u8; 6],
        expected_bssid: [u8; 6],
    ) {
        assert_eq!(
            self.shared_keys.resolve_hwsim_alias(&MacAddress::new(hw_mac)),
            Some(MacAddress::new(expected_sta)),
            "Expected hwsim_addr {hw_mac:02X?} alias to resolve to {expected_sta:02X?}"
        );
        self.then_shared_keys_maps_mac_to_bssid(hw_mac, expected_bssid);
    }

    pub fn then_slirp_gateway_delivers_downlink_to_mac(
        &self,
        chip_idx: usize,
        hw_mac: [u8; 6],
        payload: &str,
    ) {
        use wifi_actor::Clock as _;
        let now = self.mock_clock.now();
        let chip_id = self.chips[chip_idx].id;
        let randomized_mac = self.chips[chip_idx].mac;
        let mut medium = wifi::Medium::new(
            wifi_actor::SharedKeyStoreAdapter(self.shared_keys.clone()),
            wifi::WifiStats::new(),
            Arc::new(wifi::DebugArgs::default()),
        );
        medium.add(chip_id);
        let reg_eth = Self::create_ethernet_frame(&randomized_mac, &AP_BSSID, b"Reg");
        let reg_hwsim = wrap_ethernet_in_hwsim(&reg_eth, &AP_BSSID, &AP_BSSID, &hw_mac, 2412)
            .expect("Failed to wrap station registration packet");
        medium
            .resolve_tx_packet_for_testing(chip_id, &Bytes::from(reg_hwsim), now)
            .expect("Failed to resolve station registration packet");

        let gateway = wifi_actor::SlirpGateway::new(None);
        let incoming_eth = Self::create_ethernet_frame(&AP_BSSID, &hw_mac, payload.as_bytes());
        wifi_actor::GatewayTrait::handle_incoming(
            &gateway,
            ChipId(0),
            Bytes::from(incoming_eth),
            &mut medium,
            now,
        );
        let out_queue: Vec<_> = medium.drain_guest_packets().collect();
        assert!(
            !out_queue.is_empty(),
            "SlirpGateway::handle_incoming dropped downlink packet addressed to hw_mac {hw_mac:02X?}"
        );
        let (target_chip_id, delivered_hwsim) = &out_queue[0];
        assert_eq!(*target_chip_id, chip_id);
        let unwrapped = crate::hwsim_helper::unwrap_hwsim_to_ethernet(delivered_hwsim)
            .expect("Failed to unwrap SlirpGateway downlink HWSIM packet");
        assert!(
            unwrapped.windows(payload.len()).any(|w| w == payload.as_bytes()),
            "Delivered SlirpGateway downlink frame did not contain expected payload"
        );
    }

    pub async fn when_wifi_client_lists_chips(&self) -> Vec<ChipId> {
        self.wifi_client
            .list()
            .await
            .expect("Failed to list chips via WifiClient")
            .into_iter()
            .map(|c| ChipId(c.id))
            .collect()
    }

    pub async fn when_rf_state_is_set(&self, chip_id: u32, enabled: bool) {
        self.wifi_client
            .set_rf_state(ChipId(chip_id), enabled)
            .await
            .expect("Failed to set RF state via WifiClient");
    }

    pub async fn when_chip_is_reset(&self, chip_id: u32) {
        self.wifi_client.reset(ChipId(chip_id)).await.expect("Failed to reset chip");
    }

    pub async fn then_chip_rf_state_is(&self, chip_id: u32, expected: bool) {
        let chip = self.wifi_client.read(ChipId(chip_id)).await.expect("Failed to read chip");
        assert_eq!(chip.enabled, expected, "Unexpected chip.enabled state");
        if let Some(netsim_model::ChipVariant::Wifi(wifi)) = chip.variant {
            assert_eq!(wifi.radio.state, Some(expected), "Unexpected Wifi radio.state");
        } else {
            panic!("Expected Wifi chip variant");
        }
    }

    pub async fn then_chip_rf_state_is_default(&self, chip_id: u32) {
        let chip = self.wifi_client.read(ChipId(chip_id)).await.expect("Failed to read chip");
        assert!(chip.enabled, "Expected chip.enabled == true after reset");
        if let Some(netsim_model::ChipVariant::Wifi(wifi)) = chip.variant {
            assert_eq!(wifi.radio.state, None, "Expected Wifi radio.state == None after reset");
        } else {
            panic!("Expected Wifi chip variant");
        }
    }

    pub async fn then_chip_counters_are_non_zero(&self, chip_id: u32) {
        let stats = self.wifi_client.read_statistics().await.expect("Failed to read statistics");
        let chip_stats = stats.iter().find(|s| s.id == chip_id).expect("Chip stats not found");
        assert!(chip_stats.tx_count > 0, "Expected tx_count > 0 before reset");
        assert!(chip_stats.rx_count > 0, "Expected rx_count > 0 before reset");
        assert!(chip_stats.p2p_tx_count > 0, "Expected p2p_tx_count > 0 before reset");
        assert!(chip_stats.p2p_rx_count > 0, "Expected p2p_rx_count > 0 before reset");
    }

    pub async fn then_chip_counters_are_zero(&self, chip_id: u32) {
        let stats = self.wifi_client.read_statistics().await.expect("Failed to read statistics");
        let chip_stats = stats.iter().find(|s| s.id == chip_id).expect("Chip stats not found");
        assert_eq!(chip_stats.rx_count, 0, "Expected rx_count == 0 after reset");
        assert_eq!(chip_stats.tx_count, 0, "Expected tx_count == 0 after reset");
        assert_eq!(chip_stats.p2p_rx_count, 0, "Expected p2p_rx_count == 0 after reset");
        assert_eq!(chip_stats.p2p_tx_count, 0, "Expected p2p_tx_count == 0 after reset");
    }

    pub async fn given_chip_registers_virtual_macs(
        &mut self,
        chip_idx: usize,
        peer_idx: usize,
        macs_and_freqs: &[([u8; 6], u32)],
    ) {
        let hwsim_mac = self.chips[chip_idx].mac;
        let peer_mac = self.chips[peer_idx].mac;
        for (i, (sa_mac, freq)) in macs_and_freqs.iter().enumerate() {
            let tag = format!("RegVirtualMac{i}");
            let eth = Self::create_ethernet_frame(sa_mac, &peer_mac, tag.as_bytes());
            let msg = wrap_ethernet_in_hwsim(&eth, &AP_BSSID, &peer_mac, &hwsim_mac, *freq)
                .expect("Failed to wrap frame with custom SA on channel");
            self.chips[chip_idx]
                .sink_tx
                .send(Bytes::from(msg))
                .await
                .expect("Failed to transmit frame with custom SA on channel");
            self.then_chip_receives_payload(peer_idx, &tag).await;
        }
    }

    pub async fn when_chip_sends_udp_to_host(
        &mut self,
        chip_idx: usize,
        host_port: u16,
        payload: &[u8],
    ) {
        use netsim_packets::{
            ArpPacket, EthernetFrame, arp_op, ether_type, test_utils::PacketBuilder,
        };

        let client_mac = self.chips[chip_idx].mac;
        let client_ip = [10, 0, 2, 15];
        let gateway_ip = [10, 0, 2, 2];

        // Resolve the SLIRP gateway MAC via ARP (and announce Guest MAC -> IP).
        let arp_req = PacketBuilder::new([0xff; 6], client_mac, ether_type::ARP)
            .arp(arp_op::REQUEST, client_mac, client_ip, [0; 6], gateway_ip)
            .build();
        let arp_hwsim = wrap_ethernet_in_hwsim(&arp_req, &AP_BSSID, &AP_BSSID, &client_mac, 2412)
            .expect("Failed to wrap ARP request in HWSIM");
        self.chips[chip_idx]
            .sink_tx
            .send(Bytes::from(arp_hwsim))
            .await
            .expect("Failed to send ARP request to sink_tx");
        let gateway_mac = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let msg_bytes =
                    self.chips[chip_idx].stream_rx.recv().await.expect("stream_rx closed");
                if let Ok(eth_frame) = crate::hwsim_helper::unwrap_hwsim_to_ethernet(&msg_bytes)
                    && let Some((eth, eth_payload)) = EthernetFrame::parse(&eth_frame)
                    && eth.ethertype.get() == ether_type::ARP
                    && let Some(arp) = ArpPacket::parse(eth_payload)
                    && arp.opcode.get() == arp_op::REPLY
                    && arp.sender_protocol_addr == gateway_ip
                {
                    return arp.sender_hardware_addr.bytes;
                }
            }
        })
        .await
        .expect("Timed out waiting for SLIRP gateway ARP reply");

        let eth_frame = PacketBuilder::new(gateway_mac, client_mac, 0x0800)
            .ipv4(client_ip, gateway_ip, 17)
            .udp(12345, host_port)
            .payload(payload);

        let hwsim_msg = wrap_ethernet_in_hwsim(&eth_frame, &AP_BSSID, &AP_BSSID, &client_mac, 2412)
            .expect("Failed to wrap UDP frame in HWSIM");

        self.chips[chip_idx]
            .sink_tx
            .send(Bytes::from(hwsim_msg))
            .await
            .expect("Failed to send UDP frame to sink_tx");
    }

    pub async fn then_chip_receives_udp_reply_handling_arp(
        &mut self,
        chip_idx: usize,
        expected_reply: &[u8],
    ) {
        use netsim_packets::test_utils::PacketBuilder;

        let client_mac = self.chips[chip_idx].mac;
        let chip = &mut self.chips[chip_idx];
        let timeout = tokio::time::sleep(std::time::Duration::from_secs(3));
        tokio::pin!(timeout);

        loop {
            tokio::select! {
                Some(msg_bytes) = chip.stream_rx.recv() => {
                    if let Ok(eth_frame) = crate::hwsim_helper::unwrap_hwsim_to_ethernet(&msg_bytes)
                        && eth_frame.len() >= 14
                    {
                        let eth_type = u16::from_be_bytes([eth_frame[12], eth_frame[13]]);
                        if eth_type == 0x0806 && eth_frame.len() >= 32 {
                            let mut slirp_mac = [0u8; 6];
                            slirp_mac.copy_from_slice(&eth_frame[22..28]);
                            let mut slirp_ip = [0u8; 4];
                            slirp_ip.copy_from_slice(&eth_frame[28..32]);
                            let client_ip = [10, 0, 2, 15];

                            let arp_reply = PacketBuilder::new(slirp_mac, client_mac, 0x0806)
                                .arp(2, client_mac, client_ip, slirp_mac, slirp_ip)
                                .payload(&[]);

                            let hwsim_msg = wrap_ethernet_in_hwsim(
                                &arp_reply,
                                &AP_BSSID,
                                &AP_BSSID,
                                &client_mac,
                                2412,
                            )
                            .expect("Failed to wrap ARP reply");

                            chip.sink_tx
                                .send(Bytes::from(hwsim_msg))
                                .await
                                .expect("Failed to send ARP reply");
                        } else if eth_frame
                            .windows(expected_reply.len())
                            .any(|w| w == expected_reply)
                        {
                            return;
                        }
                    }
                }
                () = &mut timeout => {
                    panic!("Guest chip {} did not receive UDP reply from Host via Slirp", chip.id);
                }
            }
        }
    }

    pub fn given_station_ptk(&self, sta_mac: [u8; 6], tk: &[u8; 16]) {
        self.shared_keys.add_session(MacAddress::new(sta_mac), tk.to_vec());
    }

    pub async fn when_infra_transmits_mdns(&mut self, payload: &str) {
        self.when_infra_transmits_unicast_to_mac(MDNS_MULTICAST_MAC, payload).await;
    }

    async fn recv_raw_chip_dhcp_reply(
        &mut self,
        id_val: u32,
        expected_xid: u32,
        expected_msg_type: u8,
    ) -> [u8; 4] {
        let chip = self.raw_chips.get_mut(&id_val).expect("Chip not found");
        let timeout_fut = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let bytes = chip.stream_rx.recv().await.expect("stream_rx closed");
                if let Ok(eth) = crate::hwsim_helper::unwrap_hwsim_to_ethernet(&bytes)
                    && let Some(dhcp) = extract_dhcp_from_ethernet(&eth)
                    && get_dhcp_msg_type(dhcp) == Some(expected_msg_type)
                {
                    let xid_bytes: [u8; 4] = dhcp[DHCP_XID_OFFSET..DHCP_XID_OFFSET + 4]
                        .try_into()
                        .expect("slice length 4");
                    let xid = u32::from_be_bytes(xid_bytes);
                    if xid == expected_xid
                        && let Ok(yiaddr) =
                            dhcp[DHCP_YIADDR_OFFSET..DHCP_YIADDR_OFFSET + 4].try_into()
                    {
                        return yiaddr;
                    }
                }
            }
        });
        timeout_fut.await.unwrap_or_else(|_| {
            panic!("Timeout waiting for DHCP message type {expected_msg_type} on chip {id_val}");
        })
    }

    pub async fn when_raw_chip_acquires_dhcp_lease(
        &mut self,
        id_val: u32,
        hwsim_addr: [u8; 6],
        ap_bssid: [u8; 6],
        freq: u32,
    ) -> std::net::Ipv4Addr {
        let xid = DHCP_XID_PREFIX | (id_val & 0xFFFF);
        let sta_mac = self.raw_chips.get(&id_val).expect("Chip not found").mac;

        let disc_eth = build_dhcp_packet(&sta_mac, xid, DHCPDISCOVER, None);
        self.when_raw_chip_sends_to_ds_ethernet(id_val, hwsim_addr, ap_bssid, freq, &disc_eth)
            .await;
        let offered_ip = self.recv_raw_chip_dhcp_reply(id_val, xid, DHCPOFFER).await;

        let req_eth = build_dhcp_packet(&sta_mac, xid, DHCPREQUEST, Some(offered_ip));
        self.when_raw_chip_sends_to_ds_ethernet(id_val, hwsim_addr, ap_bssid, freq, &req_eth).await;
        let ack_ip = self.recv_raw_chip_dhcp_reply(id_val, xid, DHCPACK).await;

        std::net::Ipv4Addr::from(ack_ip)
    }

    pub fn then_leases_are_valid_and_distinct(&self, leases: &[std::net::Ipv4Addr]) {
        assert!(!leases.is_empty(), "Lease list must not be empty");
        let mut unique_leases = std::collections::HashSet::new();
        for lease in leases {
            let octets = lease.octets();
            assert_eq!(
                octets[0..3],
                SLIRP_SUBNET_PREFIX,
                "Lease {lease} does not match expected subnet 10.0.2.0/24"
            );
            assert!(
                octets[3] != 0 && octets[3] != 255,
                "Host octet {} is network or broadcast address",
                octets[3]
            );
            assert!(unique_leases.insert(*lease), "Duplicate DHCP lease detected: {lease}");
        }
    }

    pub async fn then_raw_chip_receives_encrypted_m2u_frame(
        &mut self,
        id_val: u32,
        tk: &[u8; 16],
        expected_payload: &str,
    ) {
        let chip = self.raw_chips.get_mut(&id_val).expect("Chip not found");
        let chip_mac = chip.mac;
        let expected_bytes = expected_payload.as_bytes();
        let timeout_fut = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let bytes = chip.stream_rx.recv().await.expect("stream_rx closed");
                if let Ok(hwsim_msg) = netsim_packets::HwsimMsg::decode_full(&bytes)
                    && hwsim_msg.hwsim_hdr.hwsim_cmd == netsim_packets::HwsimCmd::Frame
                    && let Ok(frame) = netsim_packets::HwsimFrame::parse(&hwsim_msg)
                {
                    let ieee = frame.ieee80211;
                    if ieee.is_data()
                        && ieee.needs_decryption()
                        && ieee.get_destination() == MacAddress::new(chip_mac)
                        && let Some(decrypted) = decrypt_ccmp_frame(&ieee, tk)
                        && decrypted.windows(expected_bytes.len()).any(|w| w == expected_bytes)
                    {
                        return;
                    }
                }
            }
        });
        timeout_fut.await.unwrap_or_else(|_| {
            panic!("Timeout waiting for encrypted M2U frame on chip {id_val}");
        });
    }

    pub async fn when_host_emits_mdns_datagram(&self, payload: &[u8]) {
        let target = self.host_mdns_addr.expect("Host mDNS forwarder not configured");
        let sender = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind host mDNS sender socket");
        sender.send_to(payload, target).await.expect("Failed to send host mDNS UDP datagram");
    }

    async fn recv_raw_chip_data_frame(&mut self, chip_id: ChipId) -> (Ieee80211, [u8; 6]) {
        let chip = self.raw_chips.get_mut(&chip_id.0).expect("Chip not found");
        let chip_mac = chip.mac;
        let frame = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let bytes = chip.stream_rx.recv().await.expect("stream_rx closed");
                if let Ok(hwsim_msg) = HwsimMsg::decode_full(&bytes)
                    && hwsim_msg.hwsim_hdr.hwsim_cmd == HwsimCmd::Frame
                    && let Ok(frame) = HwsimFrame::parse(&hwsim_msg)
                {
                    let ieee = frame.ieee80211;
                    assert_eq!(
                        ieee.get_fc() & FC_PROTOCOL_VERSION_MASK,
                        0,
                        "Received malformed 802.11 frame (fc={:#06x}); expected valid wireless frame",
                        ieee.get_fc()
                    );
                    if ieee.is_data()
                        && (ieee.needs_decryption() || !ieee.is_eapol().unwrap_or(false))
                    {
                        return ieee;
                    }
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("Timeout waiting for 802.11 Data frame on chip {}", chip_id.0));
        (frame, chip_mac)
    }

    pub async fn then_raw_chip_receives_host_mdns_frame(
        &mut self,
        chip_id: ChipId,
        expected_payload: &[u8],
    ) {
        let (ieee, chip_mac) = self.recv_raw_chip_data_frame(chip_id).await;
        assert!(!ieee.needs_decryption(), "Expected plaintext frame on open AP");
        assert_host_mdns_80211_frame(&ieee, chip_mac, AP_BSSID, expected_payload);
    }

    pub async fn then_raw_chip_receives_encrypted_host_mdns_frame(
        &mut self,
        chip_id: ChipId,
        tk: &[u8; 16],
        expected_payload: &[u8],
    ) {
        let (ieee, chip_mac) = self.recv_raw_chip_data_frame(chip_id).await;
        assert!(ieee.needs_decryption(), "Expected CCMP-protected frame on WPA2 AP");
        assert_eq!(ieee.get_bssid(), Some(MacAddress::new(AP_BSSID)));
        assert_eq!(ieee.get_destination(), MacAddress::new(chip_mac));

        let decrypted =
            decrypt_ccmp_frame(&ieee, tk).expect("Failed to decrypt WPA2 host mDNS frame");
        let decrypted_ieee =
            Ieee80211::decode(&decrypted).expect("Failed to decode decrypted 802.11 frame");
        assert_host_mdns_80211_frame(&decrypted_ieee, chip_mac, AP_BSSID, expected_payload);
    }

    pub async fn then_host_mdns_stats_clean(&self) {
        let stats = self.wifi_client.get_global_stats_proto().await.unwrap();
        assert_eq!(stats.other_errors(), 0);
        assert_eq!(stats.mdns_count(), 0);
    }

    pub async fn given_an_ap_with_ftm(
        &mut self,
        ftm_responder_enabled: bool,
        position: Position,
    ) -> [u8; 6] {
        let ap_config = ap_actor::ApConfig {
            ftm_responder_enabled,
            position: ap_actor::to_ap_position(position),
            ..Self::base_ap_config(AP_BSSID)
        };
        self.ap_client.create_ap(Some(TEST_AP_ID.0), ap_config).await.expect("Failed to create AP");
        AP_BSSID
    }

    pub async fn given_ftm_ap_is_disabled(&mut self) {
        self.ap_client
            .update_ap_config(TEST_AP_ID.0, None, None, None, Some(false))
            .await
            .expect("Failed to disable FTM AP");
    }

    pub async fn when_chip_transmits_ftm_request_to_ap(
        &mut self,
        chip_idx: usize,
        bssid: [u8; 6],
        trigger: u8,
    ) {
        self.transmit_ftm_request(chip_idx, MacAddress::new(bssid), trigger).await;
    }

    pub async fn when_chip_transmits_truncated_ftm_request_to_ap(
        &mut self,
        chip_idx: usize,
        ap_bssid: [u8; 6],
    ) {
        let da = MacAddress::new(ap_bssid);
        let sa = MacAddress::new(self.chips[chip_idx].mac);
        let body = [category::PUBLIC, public_action::FTM_REQUEST];
        self.transmit_ftm_action_frame(chip_idx, [da, sa, da], 0, &body).await;
    }

    pub async fn when_chip_transmits_protected_action_frame_to_ap(
        &mut self,
        chip_idx: usize,
        ap_bssid: [u8; 6],
    ) {
        let da = MacAddress::new(ap_bssid);
        let sa = MacAddress::new(self.chips[chip_idx].mac);
        let body = [category::PUBLIC, public_action::FTM_REQUEST, FTM_TRIGGER_START];
        self.transmit_ftm_action_frame(chip_idx, [da, sa, da], FC_PROTECTED_BIT, &body).await;
    }

    pub async fn when_chip_transmits_broadcast_ftm_request_to_ap(
        &mut self,
        chip_idx: usize,
        ap_bssid: [u8; 6],
        trigger: u8,
    ) {
        let sa = MacAddress::new(self.chips[chip_idx].mac);
        let addrs = [MacAddress::new(BROADCAST_MAC), sa, MacAddress::new(ap_bssid)];
        let body = [category::PUBLIC, public_action::FTM_REQUEST, trigger];
        self.transmit_ftm_action_frame(chip_idx, addrs, 0, &body).await;
    }

    pub async fn when_chip_transmits_from_ds_ftm_request_to_ap(
        &mut self,
        chip_idx: usize,
        ap_bssid: [u8; 6],
        trigger: u8,
    ) {
        let sta_mac = MacAddress::new(self.chips[chip_idx].mac);
        let bssid = MacAddress::new(ap_bssid);
        let body = [category::PUBLIC, public_action::FTM_REQUEST, trigger];
        self.transmit_ftm_action_frame(chip_idx, [bssid, bssid, sta_mac], FC_FROM_DS_BIT, &body)
            .await;
    }

    pub async fn when_chip_transmits_spoofed_ftm_request_to_ap(
        &mut self,
        sender_idx: usize,
        spoofed_source_idx: usize,
        ap_bssid: [u8; 6],
        trigger: u8,
    ) {
        let spoofed_sa = MacAddress::new(self.chips[spoofed_source_idx].mac);
        let bssid = MacAddress::new(ap_bssid);
        let body = [category::PUBLIC, public_action::FTM_REQUEST, trigger];
        self.transmit_ftm_action_frame(sender_idx, [bssid, spoofed_sa, bssid], 0, &body).await;
    }

    pub async fn then_chip_receives_tx_info_ack(&mut self, chip_idx: usize) {
        let acked = recv_tx_info_acked(&mut self.chips[chip_idx], "TxInfoFrame ACK").await;
        assert!(acked, "Expected TxInfoFrame ACK flag");
    }

    pub async fn then_chip_receives_ap_tx_info_ack(&mut self, chip_idx: usize, ap_bssid: [u8; 6]) {
        let acked = recv_tx_info_acked_skipping_ap_background(
            &mut self.chips[chip_idx],
            Some(ap_bssid),
            "TxInfoFrame ACK",
        )
        .await;
        assert!(acked, "Expected TxInfoFrame ACK flag");
    }

    pub async fn then_chip_receives_tx_info_nack(&mut self, chip_idx: usize) {
        let acked = recv_tx_info_acked(&mut self.chips[chip_idx], "TxInfoFrame NACK").await;
        assert!(
            !acked,
            "Expected TxInfoFrame NACK (HWSIM_TX_STAT_ACK cleared), but frame was ACKed"
        );
    }

    pub async fn then_chip_receives_ap_tx_info_nack(&mut self, chip_idx: usize, ap_bssid: [u8; 6]) {
        let acked = recv_tx_info_acked_skipping_ap_background(
            &mut self.chips[chip_idx],
            Some(ap_bssid),
            "TxInfoFrame NACK",
        )
        .await;
        assert!(
            !acked,
            "Expected TxInfoFrame NACK (HWSIM_TX_STAT_ACK cleared), but frame was ACKed"
        );
    }

    pub async fn then_chip_receives_nothing_except_ap_beacons(
        &mut self,
        chip_idx: usize,
        ap_bssid: [u8; 6],
    ) {
        self.assert_chip_receives_nothing_within(
            chip_idx,
            1000,
            Some(ApFrameFilter::BeaconsOnly(ap_bssid)),
        )
        .await;
    }

    /// Asserts that `chip_idx` receives no frames for 1 s other than beacons and
    /// unencrypted, unsolicited IPv6 Router Advertisements from `ap_bssid`.
    pub async fn then_chip_receives_nothing_except_ap_background(
        &mut self,
        chip_idx: usize,
        ap_bssid: [u8; 6],
    ) {
        self.assert_chip_receives_nothing_within(
            chip_idx,
            1000,
            Some(ApFrameFilter::Background(ap_bssid)),
        )
        .await;
    }

    pub async fn then_chip_receives_beacon(&mut self, chip_idx: usize) {
        let hwsim_msg = recv_next_hwsim_msg(&mut self.chips[chip_idx], "beacon frame").await;
        assert_eq!(
            hwsim_msg.hwsim_hdr.hwsim_cmd,
            HwsimCmd::Frame,
            "Expected Frame command for beacon"
        );
        let hwsim_frame = HwsimFrame::parse(&hwsim_msg).expect("Failed to parse HwsimFrame");
        assert!(hwsim_frame.ieee80211.is_mgmt(), "Expected management frame for beacon");
        assert_eq!(
            hwsim_frame.ieee80211.stype(),
            management_subtype::BEACON,
            "Expected BEACON subtype"
        );
    }

    pub async fn then_chip_receives_ftm_responses_from_ap(
        &mut self,
        chip_idx: usize,
        ap_bssid: [u8; 6],
        expected_rtt_ps: u64,
        tolerance_ps: u64,
    ) {
        self.then_chip_receives_ftm_responses_with_responder(
            chip_idx,
            expected_rtt_ps,
            tolerance_ps,
            Some(ap_bssid),
            Some(ap_bssid),
        )
        .await;
    }

    async fn recv_ftm_measurement_frame(
        &mut self,
        chip_idx: usize,
        context: &str,
        expected_responder_mac: Option<[u8; 6]>,
        skip_ap_background: Option<[u8; 6]>,
    ) -> FineTimingMeasurement {
        let station_mac = self.chips[chip_idx].mac;
        let chip = &mut self.chips[chip_idx];

        let hwsim_msg =
            recv_next_hwsim_msg_skipping_ap_background(chip, skip_ap_background, context).await;
        assert_eq!(
            hwsim_msg.hwsim_hdr.hwsim_cmd,
            HwsimCmd::Frame,
            "Expected Frame command for {context}"
        );
        let hwsim_frame = HwsimFrame::parse(&hwsim_msg).expect("Failed to parse HwsimFrame");
        let (mac, ftm) = decode_ftm_response(&hwsim_frame.data, context);
        assert_eq!(mac.addr1.bytes, station_mac, "{context} Destination should be station");
        if let Some(resp_mac) = expected_responder_mac {
            assert_eq!(mac.addr2.bytes, resp_mac, "{context} Source should be responder");
        }
        ftm
    }

    pub async fn then_chip_receives_ftm_responses_from_peer(
        &mut self,
        chip_idx: usize,
        responder_idx: usize,
        expected_rtt_ps: u64,
        tolerance_ps: u64,
    ) {
        let responder_mac = self.chips[responder_idx].mac;
        self.then_chip_receives_ftm_responses_with_responder(
            chip_idx,
            expected_rtt_ps,
            tolerance_ps,
            Some(responder_mac),
            None,
        )
        .await;
    }

    async fn then_chip_receives_ftm_responses_with_responder(
        &mut self,
        chip_idx: usize,
        expected_rtt_ps: u64,
        tolerance_ps: u64,
        expected_responder_mac: Option<[u8; 6]>,
        skip_ap_background: Option<[u8; 6]>,
    ) {
        let ftm1 = self
            .recv_ftm_measurement_frame(
                chip_idx,
                "FTM frame 1",
                expected_responder_mac,
                skip_ap_background,
            )
            .await;
        assert_eq!(ftm1.dialog_token, 1, "Expected initial FTM dialog_token = 1");
        assert_eq!(ftm1.follow_up_dialog_token, 0, "Expected initial FTM follow_up = 0");
        assert_eq!(ftm1.tod, [0u8; 6], "Initial FTM frame should have zero TOD");
        assert_eq!(ftm1.toa, [0u8; 6], "Initial FTM frame should have zero TOA");

        let ftm2 = self
            .recv_ftm_measurement_frame(
                chip_idx,
                "FTM frame 2",
                expected_responder_mac,
                skip_ap_background,
            )
            .await;
        assert_eq!(ftm2.dialog_token, 0, "Expected measurement FTM dialog_token = 0");
        assert_eq!(ftm2.follow_up_dialog_token, 1, "Expected measurement FTM follow_up = 1");

        let t1 = decode_timestamp_48bit(&ftm2.tod);
        assert!(t1 > 0, "Expected non-zero FTM t1 timestamp, got {t1}");
        let t4 = decode_timestamp_48bit(&ftm2.toa);
        let elapsed_ps =
            t4.checked_sub(t1).unwrap_or_else(|| panic!("FTM t4 ({t4} ps) preceded t1 ({t1} ps)"));
        let rtt = elapsed_ps.checked_sub(SIFS_DURATION_PICOSECONDS).unwrap_or_else(|| {
            panic!("FTM elapsed {elapsed_ps} ps smaller than SIFS {SIFS_DURATION_PICOSECONDS} ps")
        });
        let diff = rtt.abs_diff(expected_rtt_ps);
        assert!(
            diff <= tolerance_ps,
            "RTT {rtt} ps too far from expected {expected_rtt_ps} ps (diff: {diff} ps)"
        );
    }

    pub async fn send_mac_addr(&mut self, id: u32, cmd: HwsimCmd, tx: [u8; 6], rx: [u8; 6]) {
        let msg = Bytes::from(build_hwsim_mac_addr_cmd(cmd, Some(tx), Some(rx)));
        self.raw_chips.get_mut(&id).expect("Chip not found").sink_tx.send(msg).await.unwrap();
    }

    pub async fn then_station_appears_in_list(&self, addr: MacAddress) -> wifi::Station {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let list = self.wifi_client.list_stations().await.expect("list_stations failed");
                if let Some(station) = list.into_iter().find(|s| s.addr == addr) {
                    return station;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("Timeout waiting for station {addr} in list_stations"))
    }

    pub async fn given_raw_chip_with_vif(&mut self, id: u32, primary: [u8; 6], vif: [u8; 6]) {
        self.given_raw_chip(id, vif).await;
        self.send_mac_addr(id, HwsimCmd::AddMacAddr, primary, vif).await;
        self.then_station_appears_in_list(MacAddress::new(primary)).await;
    }

    pub async fn when_ap_is_patched(&self, ap_id: u32, pos: Position, ch: u8) {
        self.ap_client.update_ap(ap_id, None, Some(pos)).await.unwrap();
        self.ap_client.update_ap_config(ap_id, None, Some(ch), None, None).await.unwrap();
    }

    pub async fn then_station_not_in_list(&self, addr: MacAddress) {
        let stations = self.wifi_client.list_stations().await.expect("list_stations failed");
        assert!(!stations.iter().any(|s| s.addr == addr), "Unexpected station {addr}");
    }

    pub async fn then_chip_receives_signal_dbm(&mut self, chip_idx: usize, payload: &[u8]) -> i32 {
        let chip = &mut self.chips[chip_idx];
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let pkt = chip.stream_rx.recv().await.expect("Stream closed waiting for HWSIM");
                let msg = HwsimMsg::decode_full(&pkt).expect("Failed to decode HwsimMsg");
                if msg.hwsim_hdr.hwsim_cmd == HwsimCmd::Frame {
                    let attrs = HwsimAttrSet::parse(&msg.attributes).unwrap();
                    if attrs
                        .frame
                        .as_deref()
                        .is_some_and(|f| f.windows(payload.len()).any(|w| w == payload))
                    {
                        return attrs.signal.expect("Expected HWSIM_ATTR_SIGNAL").cast_signed();
                    }
                }
            }
        })
        .await
        .expect("Timeout waiting for Frame with HWSIM_ATTR_SIGNAL")
    }

    pub async fn then_chip_receives_acked_tx_rates(
        &mut self,
        chip_idx: usize,
        cookie: u64,
    ) -> Vec<TxRate> {
        let chip = &mut self.chips[chip_idx];
        let chip_id = chip.id;
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let pkt =
                    chip.stream_rx.recv().await.expect("Stream closed waiting for TxInfoFrame");
                let msg = HwsimMsg::decode_full(&pkt).expect("Failed to decode HwsimMsg");
                if msg.hwsim_hdr.hwsim_cmd == HwsimCmd::TxInfoFrame
                    && let Ok(attrs) = HwsimAttrSet::parse(&msg.attributes)
                    && attrs.cookie == Some(cookie)
                {
                    let flags = attrs.flags.expect("Expected HWSIM_ATTR_FLAGS");
                    assert_ne!(flags & HWSIM_TX_STAT_ACK, 0, "Expected HWSIM_TX_STAT_ACK");
                    return attrs.tx_info.expect("Expected HWSIM_ATTR_TX_INFO");
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!("Timeout waiting for TxInfoFrame cookie {cookie} on chip {chip_id}")
        })
    }
}

fn decrypt_ccmp_frame(ieee: &Ieee80211, tk: &[u8; 16]) -> Option<Vec<u8>> {
    let store = ap_actor::SharedKeyStore::new();
    store.add_session(ieee.get_source(), tk.to_vec());
    store.try_decrypt(ieee)
}

fn assert_host_mdns_80211_frame(
    ieee: &Ieee80211,
    expected_dst: [u8; 6],
    expected_bssid: [u8; 6],
    expected_payload: &[u8],
) {
    assert_eq!(ieee.get_fc() & FC_PROTOCOL_VERSION_MASK, 0, "Expected 802.11 protocol version 0");
    assert!(ieee.is_from_ds(), "Expected FromDS=1 on host-forwarded mDNS frame");
    assert!(ieee.is_qos_data(), "Expected QoS Data frame, got fc={:#06x}", ieee.get_fc());
    assert_eq!(ieee.get_bssid(), Some(MacAddress::new(expected_bssid)));
    assert_eq!(ieee.get_destination(), MacAddress::new(expected_dst));
    assert_eq!(ieee.get_source(), MacAddress::new(MDNS_SRC_MAC));

    let eth = ieee.to_ieee8023().expect("Expected LLC/SNAP-encapsulated Ethernet payload");
    let (_eth_hdr, ip_bytes) = EthernetFrame::parse(&eth).expect("Valid Ethernet header");
    let (ipv4, udp_bytes) = Ipv4Header::parse(ip_bytes).expect("Valid IPv4 header");
    assert_eq!(ipv4.source_addr, SLIRP_GATEWAY_IPV4);
    assert_eq!(ipv4.dest_addr, MDNS_IPV4_ADDR);
    let (udp, udp_payload) = UdpHeader::parse(udp_bytes).expect("Valid UDP header");
    assert_eq!(udp.source_port.get(), MDNS_PORT);
    assert_eq!(udp.dest_port.get(), MDNS_PORT);
    assert_eq!(udp_payload, expected_payload);
}

pub const MDNS_MULTICAST_MAC: [u8; 6] = [0x01, 0x00, 0x5E, 0x00, 0x00, 0xFB];
pub const MDNS_IPV6_MULTICAST_MAC: [u8; 6] = [0x33, 0x33, 0x00, 0x00, 0x00, 0xFB];
const MDNS_SRC_MAC: [u8; 6] = [0x02, 0x15, 0xB2, 0x00, 0x00, 0x01];
const MDNS_IPV4_ADDR: [u8; 4] = [224, 0, 0, 251];
const SLIRP_GATEWAY_IPV4: [u8; 4] = [10, 0, 2, 2];
const MDNS_PORT: u16 = 5353;
const FC_PROTOCOL_VERSION_MASK: u16 = 0x0003;
const DHCP_CLIENT_PORT: u16 = 68;
const DHCP_OP_BOOTREQUEST: u8 = 1;
const DHCP_HTYPE_ETHERNET: u8 = 1;
const DHCP_HLEN_ETHERNET: u8 = 6;
const DHCP_XID_OFFSET: usize = 4;
const DHCP_FLAGS_OFFSET: usize = 10;
const DHCP_BROADCAST_FLAG: u16 = 0x8000;
const DHCP_YIADDR_OFFSET: usize = 16;
const DHCP_CHADDR_OFFSET: usize = 28;
const DHCP_FIXED_HEADER_LEN: usize = 236;
const DHCP_MAGIC_COOKIE: [u8; 4] = [99, 130, 83, 99];
const DHCP_MIN_HEADER_LEN: usize = DHCP_FIXED_HEADER_LEN + DHCP_MAGIC_COOKIE.len();
const DHCP_MIN_BOOTP_PACKET_LEN: usize = 300;
const DHCP_OPT_PAD: u8 = 0;
const DHCP_OPT_REQUESTED_IP: u8 = 50;
const DHCP_OPT_MSG_TYPE: u8 = 53;
const DHCP_OPT_END: u8 = 255;
const DHCPDISCOVER: u8 = 1;
const DHCPOFFER: u8 = 2;
const DHCPREQUEST: u8 = 3;
const DHCPACK: u8 = 5;
const DHCP_XID_PREFIX: u32 = 0x5814_0000;
const SLIRP_SUBNET_PREFIX: [u8; 3] = [10, 0, 2];

fn build_dhcp_packet(
    src_mac: &[u8; 6],
    xid: u32,
    msg_type: u8,
    requested_ip: Option<[u8; 4]>,
) -> Vec<u8> {
    let mut dhcp = vec![0u8; DHCP_FIXED_HEADER_LEN];
    dhcp[0] = DHCP_OP_BOOTREQUEST;
    dhcp[1] = DHCP_HTYPE_ETHERNET;
    dhcp[2] = DHCP_HLEN_ETHERNET;
    dhcp[DHCP_XID_OFFSET..DHCP_XID_OFFSET + 4].copy_from_slice(&xid.to_be_bytes());
    dhcp[DHCP_FLAGS_OFFSET..DHCP_FLAGS_OFFSET + 2]
        .copy_from_slice(&DHCP_BROADCAST_FLAG.to_be_bytes());
    dhcp[DHCP_CHADDR_OFFSET..DHCP_CHADDR_OFFSET + 6].copy_from_slice(src_mac);

    dhcp.extend_from_slice(&DHCP_MAGIC_COOKIE);
    dhcp.extend_from_slice(&[DHCP_OPT_MSG_TYPE, 1, msg_type]);

    if let Some(ip) = requested_ip {
        dhcp.extend_from_slice(&[DHCP_OPT_REQUESTED_IP, 4, ip[0], ip[1], ip[2], ip[3]]);
    }

    dhcp.push(DHCP_OPT_END);

    if dhcp.len() < DHCP_MIN_BOOTP_PACKET_LEN {
        dhcp.resize(DHCP_MIN_BOOTP_PACKET_LEN, 0);
    }

    PacketBuilder::new([0xFF; 6], *src_mac, ether_type::IPV4)
        .ipv4([0; 4], [255; 4], IP_P_UDP)
        .udp(DHCP_CLIENT_PORT, DHCP_SERVER_PORT)
        .payload(&dhcp)
}

fn extract_dhcp_from_ethernet(eth_bytes: &[u8]) -> Option<&[u8]> {
    let (eth, eth_payload) = EthernetFrame::parse(eth_bytes)?;
    if eth.ethertype.get() != ether_type::IPV4 {
        return None;
    }
    let (ip, ip_payload) = Ipv4Header::parse(eth_payload)?;
    if ip.protocol != IP_P_UDP {
        return None;
    }
    let (udp, udp_payload) = UdpHeader::parse(ip_payload)?;
    if udp.dest_port.get() == DHCP_CLIENT_PORT || udp.source_port.get() == DHCP_CLIENT_PORT {
        return Some(udp_payload);
    }
    None
}

fn get_dhcp_msg_type(dhcp: &[u8]) -> Option<u8> {
    if dhcp.len() < DHCP_MIN_HEADER_LEN {
        return None;
    }
    if dhcp[DHCP_FIXED_HEADER_LEN..DHCP_MIN_HEADER_LEN] != DHCP_MAGIC_COOKIE {
        return None;
    }
    let mut idx = DHCP_MIN_HEADER_LEN;
    while idx < dhcp.len() {
        let opt = dhcp[idx];
        if opt == DHCP_OPT_END {
            break;
        }
        if opt == DHCP_OPT_PAD {
            idx += 1;
            continue;
        }
        if idx + 1 >= dhcp.len() {
            break;
        }
        let len = dhcp[idx + 1] as usize;
        if idx + 2 + len > dhcp.len() {
            break;
        }
        if opt == DHCP_OPT_MSG_TYPE && len >= 1 {
            return Some(dhcp[idx + 2]);
        }
        idx += 2 + len;
    }
    None
}

const NLMSG_MIN_TYPE: u16 = 0x10;

fn encode_hwsim_msg(hwsim_cmd: HwsimCmd, hwsim_version: u8, attributes: Vec<u8>) -> Vec<u8> {
    let nlmsg_len = u32::try_from(NlMsgHdr::SIZE + HwsimMsgHdr::SIZE + attributes.len()).unwrap();
    let msg = HwsimMsg {
        nl_hdr: NlMsgHdr {
            nlmsg_len,
            nlmsg_type: NLMSG_MIN_TYPE,
            nlmsg_flags: 0,
            nlmsg_seq: 0,
            nlmsg_pid: 0,
        },
        hwsim_hdr: HwsimMsgHdr { hwsim_cmd, hwsim_version, reserved: 0 },
        attributes,
    };
    msg.encode_to_vec().unwrap()
}

fn build_hwsim_mac_addr_cmd(
    hwsim_cmd: HwsimCmd,
    transmitter: Option<[u8; 6]>,
    receiver: Option<[u8; 6]>,
) -> Vec<u8> {
    let mut builder = HwsimAttrSet::builder();
    if let Some(tx) = &transmitter {
        builder.transmitter(tx);
    }
    if let Some(rx) = &receiver {
        builder.receiver(rx);
    }
    let attributes = builder.build().unwrap().attributes;
    encode_hwsim_msg(hwsim_cmd, 1, attributes)
}

const MOCK_GATEWAY_STREAM_ID: ChipId = ChipId(u32::MAX - 1);

#[derive(Clone, Debug)]
pub struct MockGateway {
    pub outgoing_packets: Arc<std::sync::Mutex<Vec<(ChipId, Bytes)>>>,
    incoming_tx: Arc<std::sync::Mutex<Option<mpsc::UnboundedSender<Bytes>>>>,
    incoming_rx: Arc<std::sync::Mutex<Option<mpsc::UnboundedReceiver<Bytes>>>>,
}

impl MockGateway {
    pub fn new() -> Self {
        let (incoming_tx, incoming_rx) = mpsc::unbounded_channel();
        Self {
            outgoing_packets: Arc::new(std::sync::Mutex::new(Vec::new())),
            incoming_tx: Arc::new(std::sync::Mutex::new(Some(incoming_tx))),
            incoming_rx: Arc::new(std::sync::Mutex::new(Some(incoming_rx))),
        }
    }

    fn inject_downlink_ethernet(&self, eth_frame: Vec<u8>) {
        self.incoming_tx
            .lock()
            .unwrap()
            .as_ref()
            .expect("MockGateway incoming channel closed")
            .send(Bytes::from(eth_frame))
            .expect("Failed to inject downlink Ethernet frame into MockGateway");
    }

    pub fn clear(&self) {
        self.outgoing_packets.lock().unwrap().clear();
    }

    pub async fn wait_for_packet_count(&self, expected: usize) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        loop {
            if self.outgoing_packets.lock().unwrap().len() == expected {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "Timed out waiting for MockGateway packet count == {expected}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    pub async fn assert_no_packets_within(&self, wait_ms: u64) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(wait_ms);
        while std::time::Instant::now() < deadline {
            assert!(
                self.outgoing_packets.lock().unwrap().is_empty(),
                "MockGateway unexpectedly received a packet"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    pub fn close_incoming(&self) {
        let _ = self.incoming_tx.lock().unwrap().take();
    }
}

#[async_trait::async_trait]
impl wifi_actor::GatewayTrait for MockGateway {
    async fn send_80211(
        &self,
        chip_id: ChipId,
        ieee80211: &Ieee80211,
    ) -> Result<usize, wifi_actor::WifiError> {
        let bytes = ieee80211.encode_to_vec().map_err(wifi_actor::WifiError::frame)?;
        let len = bytes.len();
        self.outgoing_packets.lock().unwrap().push((chip_id, Bytes::from(bytes)));
        Ok(len)
    }

    fn should_handle(&self, chip_id: ChipId) -> bool {
        chip_id == MOCK_GATEWAY_STREAM_ID
    }

    fn handle_incoming(
        &self,
        _chip_id: ChipId,
        packet: Bytes,
        medium: &mut wifi_actor::WifiMedium,
        now: std::time::Duration,
    ) {
        medium
            .process_ieee8023_response(&packet, now)
            .expect("MockGateway failed to process IEEE 802.3 downlink response");
    }

    async fn on_start(&mut self, ctx: &mut actor_framework::DynContext<WifiActor>) {
        let rx = self.incoming_rx.lock().unwrap().take();
        if let Some(rx) = rx {
            ctx.add_stream(MOCK_GATEWAY_STREAM_ID, Box::pin(UnboundedReceiverStream::new(rx)));
        }
    }

    async fn on_chip_create(
        &mut self,
        _chip_id: netsim_model::ChipId,
        _ctx: &mut actor_framework::DynContext<WifiActor>,
    ) {
    }

    async fn on_chip_remove(
        &mut self,
        _chip_id: netsim_model::ChipId,
        _ctx: &mut actor_framework::DynContext<WifiActor>,
    ) {
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct TapDownlinkHarness {
    inner: wifi_actor::TapGateway,
    downlink_rx: Option<mpsc::UnboundedReceiver<Bytes>>,
}

#[cfg(target_os = "linux")]
impl TapDownlinkHarness {
    fn new() -> (Self, mpsc::UnboundedSender<Bytes>) {
        let (downlink_tx, downlink_rx) = mpsc::unbounded_channel();
        (
            Self {
                inner: wifi_actor::TapGateway::new("test-tap0".to_string()),
                downlink_rx: Some(downlink_rx),
            },
            downlink_tx,
        )
    }
}

#[cfg(target_os = "linux")]
const TAP_FLAG: u32 = 0x8000_0000;
#[cfg(target_os = "linux")]
const ETHERNET_HEADER_LEN: usize = 14;

#[cfg(target_os = "linux")]
#[async_trait::async_trait]
impl wifi_actor::GatewayTrait for TapDownlinkHarness {
    async fn send_80211(
        &self,
        _chip_id: netsim_model::ChipId,
        ieee80211: &netsim_packets::Ieee80211,
    ) -> Result<usize, wifi_actor::WifiError> {
        if ieee80211.is_qos_nodata() {
            return Ok(0);
        }
        let payload_len = ieee80211
            .to_ieee8023()
            .map(|eth| eth.len().saturating_sub(ETHERNET_HEADER_LEN))
            .unwrap_or_else(|_| ieee80211.get_payload().len());
        Ok(payload_len)
    }

    fn should_handle(&self, chip_id: netsim_model::ChipId) -> bool {
        self.inner.should_handle(chip_id)
    }

    fn handle_incoming(
        &self,
        chip_id: netsim_model::ChipId,
        packet: Bytes,
        medium: &mut wifi_actor::WifiMedium,
        now: std::time::Duration,
    ) {
        self.inner.handle_incoming(chip_id, packet, medium, now);
    }

    async fn on_start(&mut self, _ctx: &mut actor_framework::DynContext<WifiActor>) {}

    async fn on_chip_create(
        &mut self,
        chip_id: netsim_model::ChipId,
        ctx: &mut actor_framework::DynContext<WifiActor>,
    ) {
        if let Some(rx) = self.downlink_rx.take() {
            ctx.add_stream(
                netsim_model::ChipId(chip_id.0 | TAP_FLAG),
                Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(rx)),
            );
        }
    }

    async fn on_chip_remove(
        &mut self,
        _chip_id: netsim_model::ChipId,
        _ctx: &mut actor_framework::DynContext<WifiActor>,
    ) {
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}
