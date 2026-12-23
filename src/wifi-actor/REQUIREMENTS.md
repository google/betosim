# Requirements: WiFi Actor

WiFi-Actor - `mac80211_hwsim` Medium Simulator, Station Switch, and L2/L3 Gateway Router

## 1. Introduction

### 1.1 Purpose

WiFi-Actor is a user-space microservice in the `netsim` network simulator
responsible for orchestrating IEEE 802.11 wireless medium simulation and packet
routing for virtual Wi-Fi radios (`ChipKind::WIFI`).

It acts as the:

- **`mac80211_hwsim` Transport Endpoint**: Decodes incoming Generic Netlink
  `HwsimMsg` frames from guest Android Virtual Devices (AVDs), returns
  immediate `HWSIM_CMD_TX_INFO_FRAME` transmission acknowledgments, and
  encapsulates outbound IEEE 802.11 frames into `HwsimMsg` deliveries.
- **Wireless Medium (`Medium`)**: Tracks virtual stations (`Station`) by 802.11
  MAC address and hardware `hwsim` transmitter address, manages radio enablement
  state, decrypts/encrypts frames using session keys shared with `ap-actor`
  (`SharedKeyStore`), and routes frames across peer stations, virtual Access
  Points, and external gateways.
- **Infrastructure Gateway Bridge**: Converts infrastructure (`ToDS` / `FromDS`)
  IEEE 802.11 data frames to and from IEEE 802.3 Ethernet frames via a
  pluggable `GatewayTrait` backend (`SlirpGateway` by default, or `TapGateway`
  on Linux when `--wifi-tap` is configured).
- **Ranging & Discovery Offload**: Intercepts `HWSIM_CMD_START_PMSR` Peer
  Measurement requests and IEEE 802.11 Public Action Fine Timing Measurement
  (FTM) requests to synthesize distance-based Round-Trip Time (RTT) responses,
  and optionally reflects host IPv4 mDNS multicast traffic into the simulated
  medium.

### 1.2 Scope

The WiFi-Actor component handles the logic for:

- **Chip Lifecycle Management**: Creating, reading, updating (including radio
  enable/disable), resetting, listing, and deleting Wi-Fi chips via `WifiClient`
  (`ChipClient`).
- **`mac80211_hwsim` Framing & TX Acknowledgments**: Parsing Netlink attributes
  (`HWSIM_ATTR_FRAME`, `HWSIM_ATTR_ADDR_TRANSMITTER`, `HWSIM_ATTR_FREQ`,
  `HWSIM_ATTR_TX_INFO`, `HWSIM_ATTR_SIGNAL`), building TX status notifications,
  and wrapping delivered frames with receiver address, frequency, and signal
  attributes.
- **Station Table & Medium Switching**: Learning station MAC-to-chip mappings
  (including dual mapping of randomized 802.11 SA and hardware `hwsim` MAC),
  unicast/multicast/broadcast station-to-station delivery (Wi-Fi Direct / P2P
  and Wi-Fi Aware / NAN), AP reflection (`ToDS` to `FromDS`), and multicast-to-unicast
  (M2U) conversion for infrastructure mDNS traffic.
- **WPA2/WPA3 Data-Plane Crypto Integration**: Decrypting incoming protected
  frames and re-encrypting outgoing infrastructure data frames per recipient station
  using PTK/GTK keys stored in `ap_actor::SharedKeyStore`.
- **Infrastructure Gateways**: Bridging `ToDS`/`FromDS` data frames to
  `slirp-actor` (`SlirpGateway`) or Linux `/dev/net/tun` (`TapGateway` in
  single-interface or range-pool mode).
- **Host mDNS Forwarder**: Joining IPv4 multicast group `224.0.0.251:5353` on
  the host and injecting wrapped Ethernet/802.11 mDNS frames into the wireless
  medium when `forward_host_mdns` is enabled.
- **Wi-Fi RTT (FTM & PMSR)**: Computing Time-of-Flight (ToF) and RTT from 3D
  device positions (`netsim_model::Position`) in `ftm.rs` and `pmsr.rs`.
- **Telemetry & Statistics**: Recording per-chip TX/RX and P2P frame counters,
  global `WifiIpcStats` counters, upload/download throughput Mbps, and
  protocol-level `WifiApi` action frame counters (NAN, P2P, RTT, Easy Connect /
  DPP).

The following are **out of scope**:

- **IEEE 802.11 AP Management & WPA Handshakes**: Beacon generation, Probe
  Responses, Association, and EAPOL/SAE key negotiation are owned by
  `ap-actor` (see `src/ap-actor/REQUIREMENTS.md`).
- **User-Space TCP/IP Stack & NAT/DHCP**: L3/L4 protocol processing, DHCP
  leases, DNS proxying, and NAT are owned by `slirp-actor` and `slirp`.
- **RF Physics & Channel Interference**: Detailed multipath fading, CSMA/CA
  backoff contention, and co-channel interference modeling.

### 1.3 Definitions and Acronyms (Glossary)

| Term | Definition |
| :--- | :--- |
| **`mac80211_hwsim`** | Linux kernel driver for simulating IEEE 802.11 radios over Generic Netlink. |
| **STA** | Station (emulated guest Wi-Fi client interface mapped to a `ChipId`). |
| **AP** | Access Point managed by `ap-actor`. |
| **BSSID** | Basic Service Set Identifier (MAC address of an Access Point). |
| **ToDS / FromDS** | IEEE 802.11 Frame Control direction bits (Station-to-AP vs. AP-to-Station). |
| **M2U** | Multicast-to-Unicast conversion on infrastructure links. |
| **FTM** | Fine Timing Measurement (IEEE 802.11mc / 802.11-2020 RTT ranging protocol). |
| **PMSR** | Peer Measurement (`NL80211_CMD_PEER_MEASUREMENT_*` / `HWSIM_CMD_START_PMSR`). |
| **NAN** | Neighbor Awareness Networking (Wi-Fi Aware). |
| **P2P** | Wi-Fi Direct Peer-to-Peer networking. |
| **DPP** | Device Provisioning Protocol (Wi-Fi Easy Connect). |
| **PTK / GTK** | Pairwise Transient Key (unicast) / Group Temporal Key (multicast/broadcast). |

## 2. Overall Description

### 2.1 Product Perspective

WiFi-Actor sits at the center of the Wi-Fi simulation subsystem inside `netsim`:

- **Upstream (`device-actor`)**: `DeviceActor` creates and controls Wi-Fi
  chips through `WifiClient` (implementing `netsim_model::ChipClient`) and
  receives `NotifyChipRemoved` callbacks when a chip is deleted or its guest
  packet transport closes.
- **Guest Transport (`PacketStream` / `PacketSink`)**: Connected AVDs exchange
  `HwsimMsg` packets with `WifiActor` over per-chip streams registered on
  creation.
- **Peer Control Plane (`ap-actor`)**: `WifiActor` registers a bidirectional
  frame channel with `ApClient` on startup (`AP_SUBSCRIPTION_ID`) and shares an
  `Arc<SharedKeyStore>` so `Medium` can validate active BSSIDs, map stations to
  associated BSSIDs, and decrypt/encrypt WPA2/WPA3 data frames.
- **Downstream Network Stack (`slirp-actor` or Linux TAP)**: Infrastructure data
  frames are converted to IEEE 802.3 Ethernet and forwarded through
  `GatewayTrait` to `SlirpGateway` (registered under `SLIRP_ID`) or
  `TapGateway`.

### 2.2 User Characteristics

- **App & System Developers (Emulator Users)**: Run Android applications and
  system services (`WifiManager`, `WifiP2pManager`, `WifiAwareManager`,
  `WifiRttManager`, `NsdManager`) on Cuttlefish or Android Emulator virtual
  devices expecting transparent internet access, multi-device discovery, and
  ranging.
- **Test Engineers**: Write automated integration and Mobly/BDD tests that
  toggle Wi-Fi chip state, move devices in 3D space, or inspect radio
  statistics via the `netsim` CLI, gRPC, or WebSocket APIs.

### 2.3 User Needs

- **UN-001 (Connectivity)**: Emulated Android devices must seamlessly connect
  to virtual APs and exchange IPv4/IPv6 traffic with the external network or
  peer devices.
- **UN-002 (Multi-Device Direct Discovery)**: Multiple AVDs must discover and
  communicate with each other via Wi-Fi Direct (P2P), Wi-Fi Aware (NAN), and
  mDNS service discovery.
- **UN-003 (Spatial Ranging)**: Moving devices in `netsim` must produce
  deterministic, distance-accurate RTT ranging results over both FTM Action
  frames and `mac80211_hwsim` PMSR commands.
- **UN-004 (Controllability & Observability)**: Tests must be able to enable,
  disable, or reset individual Wi-Fi chips and query detailed frame, throughput,
  and Android Wi-Fi API telemetry.

### 2.4 Constraints

- Must execute asynchronously within `actor-framework` without blocking the
  actor event loop on guest sink backpressure or network I/O.
- `TapGateway` uses Linux-specific `/dev/net/tun` ioctls (`TUNSETIFF`) and
  `AsyncFd`; non-Linux targets (`macos`, `windows`) must compile cleanly and
  fall back to `SlirpGateway`.
- Must handle MAC address randomization and `mac80211_hwsim` transmitter
  addresses where the 802.11 source MAC (`Addr2`) differs from
  `HWSIM_ATTR_ADDR_TRANSMITTER`.

### 2.5 Assumptions and Dependencies

- Guest virtual devices use a `mac80211_hwsim`-compatible framing format.
- `ap-actor` populates `SharedKeyStore` with active AP BSSIDs and negotiated
  PTK/GTK cipher sessions during station association and 4-Way Handshake.
- Device 3D positions (`pose.position`) are maintained and updated via
  `ChipUpdate` from `device-actor`.

## 3. Standards and References

- **IEEE 802.11-2020**: Wireless LAN Medium Access Control (MAC) and Physical
  Layer (PHY) Specifications (Frame formats, ToDS/FromDS addressing, Fine
  Timing Measurement).
- **Linux `mac80211_hwsim` & `nl80211`**:
  [Kernel Documentation](https://docs.kernel.org/networking/mac80211_hwsim.html)
- **RFC 6762**: Multicast DNS (`224.0.0.251:5353`, MAC `01:00:5E:00:00:FB`).
- **Wi-Fi Alliance Specifications**: Wi-Fi Direct (P2P), Wi-Fi Aware (NAN), and
  Wi-Fi Easy Connect (DPP) Public Action Vendor-Specific frame formats (OUI
  `50:6F:9A`).

## 4. Functional Requirements

> [!IMPORTANT] All functional requirements listed below are mandatory (Priority
> P0) and implemented in `src/wifi-actor/`.

### 4.1 Chip Lifecycle (CRUD)

- **RQ-LIFE-01 (Chip Creation)**: The system shall create a Wi-Fi chip with an
  explicit `ChipId`, requiring both a `PacketStream` and `PacketSink`, spawning
  a dedicated outbound sink task, registering the inbound stream with the actor
  context, registering the client in `Medium`, and notifying the active
  gateway (`on_chip_create`). Creating a duplicate `ChipId` or omitting the ID
  or transport channels shall return `WifiError::Internal`.
- **RQ-LIFE-02 (Chip Read & List)**: The system shall support reading a single
  chip by `ChipId` (returning `ChipError::ChipNotFound` via `WifiClient` when
  absent) and listing all active Wi-Fi chips.
- **RQ-LIFE-03 (Chip Update & Radio State Sync)**: The system shall apply
  `ChipUpdate` patches (including pose/position and radio state) and synchronize
  `Medium` client enablement (`set_enabled`) with both `ChipUpdate.enabled` and
  `WifiUpdate.radio.state`.
- **RQ-LIFE-04 (Chip Reset)**: The system shall support resetting a chip
  (`WifiReq::Reset`), restoring its `Chip` model to its initial creation state
  and resetting its `Medium` station entries, enablement flag (`true`), and
  per-chip TX/RX counters to zero. Single-device reset preserves `KeyStore`
  station state because `ap-actor` and the guest are not notified (global reset
  also resets `ap-actor`); `Medium` tracks only key-store-backed detached MACs
  (`KeyStore::has_station_state`, pruned when cleared from `KeyStore`) so a
  subsequent chip removal or final `del_mac_addr` still clears them unless
  re-inserted, while a post-reset `add_mac_addr`/`del_mac_addr` scan pair keeps
  them intact.
- **RQ-LIFE-05 (Chip Deletion & Teardown)**: When a chip is deleted via
  `handle_delete` or when its guest `PacketStream` or `PacketSink` task closes,
  the system shall remove the chip and its stations from `Medium`, clear its
  pruned stations and any `hwsim` aliases targeting them from `KeyStore`
  (preserving shared aliases pointing to surviving peers), notify the gateway
  (`on_chip_remove`), and asynchronously notify `DeviceActor` via
  `DeviceClient::notify_chip_removed`.

### 4.2 `mac80211_hwsim` Transport & Frame Processing

- **RQ-HWSIM-01 (Frame Validation & Parsing)**: The system shall parse incoming
  `HwsimMsg` frames (`HwsimCmd::Frame`), extracting the Netlink attributes
  (`HWSIM_ATTR_FRAME`, `HWSIM_ATTR_ADDR_TRANSMITTER`, `HWSIM_ATTR_FREQ`,
  `HWSIM_ATTR_RX_RATE`, `HWSIM_ATTR_SIGNAL`, `HWSIM_ATTR_COOKIE`,
  `HWSIM_ATTR_TX_INFO`, `HWSIM_ATTR_TX_INFO_FLAGS`) and decoding the embedded
  IEEE 802.11 header (`Ieee80211`).
- **RQ-HWSIM-02 (Conditional TX Info Acknowledgment)**: For every valid incoming
  `HwsimMsg` frame, the system shall construct and enqueue an immediate
  `HwsimCmd::TxInfoFrame` acknowledgment (`ack_frame`) back to the transmitting
  chip with the first TX rate count populated and increment the sender's TX
  counter. `HWSIM_TX_STAT_ACK` shall be set only when one of the following
  conditions holds:
  - The frame is routed to an AP or Slirp gateway (`InfraTarget::Ap` or
    `InfraTarget::Slirp`), or is an unencrypted or successfully decrypted empty
    hosted-AP `ToDS` Null or QoS Null frame (`DataSubType::Nodata` or
    `DataSubType::QosNodata`) from an enabled client whose uplink port is
    unblocked or that is associated with that BSSID.
  - The frame is multicast/broadcast from an enabled client.
  - The frame is `ToDS` infrastructure traffic whose BSSID is a hosted AP
    (`via_infra_ap && ieee80211.is_to_ap()`) from an enabled client, ACKed by
    the hosted AP even when an addressed peer is off-channel, disabled,
    self-addressed, or absent.
  - The frame is a non-flooded (or single-target) unicast frame delivered to an
    enabled peer whose active frequency matches `HWSIM_ATTR_FREQ`.

  Peer reachability evaluates timed frequency windows in priority order
  (`scan > p2p_action > p2p_listen > radio_freq`) with bounded TTLs:
  - `80` ms for scan and non-channel-11 P2P search probes.
  - `308` ms for `p2p_find` channel-11 (`2462` MHz) Search probes.
  - `500` ms for Public Action frames (P2P, GAS, FTM, NAN, DPP) and unicast
    P2P Probe Requests.
  - `1,000` ms for standalone non-GO P2P Probe Responses.

  Once an unassociated client records any timed activity without a home
  `radio_freq`, expired timed windows fall back to unreachable (`Idle`) rather
  than wildcard-ACKing. Hosted-AP transmissions update `radio_freq` and clear
  any `scan` window without clearing active P2P windows. A NACKed P2P Action
  transmission (any Public Action frame or unicast P2P Probe Request carrying
  `HWSIM_ATTR_FREQ`) clears `p2p_action` so any unexpired `p2p_listen` window
  remains active; other NACKed frames leave `p2p_action` intact.
- **RQ-HWSIM-03 (Outbound `HwsimMsg` Encapsulation)**: When delivering an IEEE
  802.11 frame to a target station, the system shall encapsulate it into a
  `HwsimCmd::Frame` message populated with `HWSIM_ATTR_ADDR_RECEIVER` (set to
  the target station's `hwsim_addr`), `HWSIM_ATTR_FREQ` (preferring the non-zero
  originating AP channel center frequency carried on `ApDownlinkFrame` when
  present, otherwise `SharedKeyStore::get_bssid_freq` on infrastructure downlink
  and hosted-AP reflected frames, falling back to `dest.freq` or incoming
  `HWSIM_ATTR_FREQ` when unset), `HWSIM_ATTR_RX_RATE`,
  and `HWSIM_ATTR_SIGNAL` (defaulting to `-50` dBm).

### 4.3 Wireless Medium, Station Management & Routing

- **RQ-MED-01 (Station Learning & Dual MAC Mapping)**: On valid chip frames,
  `Medium` shall upsert a `Station` entry keyed by `Addr2` (`client_id`,
  `hwsim_addr`, frequency). For hosted BSSIDs (excluding undecrypted protected
  frames), `Medium` shall learn open-AP BSSIDs on Slirp or empty ToDS
  Null/QoS-Null (`set_station_bssid`, open APs only), update BSSID-scoped
  `hwsim_addr` aliases on open ports over unencrypted BSSIDs or CCMP-decrypted
  frames (excluding controlled-port Null/QoS-Null) while protecting associated
  bindings, stage AssocReq/ReassocReq aliases, and clear key-store station state
  and aliases targeting pruned stations on `del_mac_addr` and `add_mac_addr`
  eviction.
- **RQ-MED-02 (WPA2/WPA3 Frame Decryption, Controlled Port & Re-Encryption)**:
  On rx, `Medium` shall decrypt via `try_decrypt`; on hosted BSSIDs, drop
  undecrypted Data, non-ToDS or non-payload Data (while ACKing valid empty ToDS
  Null/QoS-Null frames when the uplink port is unblocked or the station is
  associated with that BSSID), blocked non-EAPOL data, and unencrypted non-EAPOL
  data on secure BSSIDs. On downlink/delivery (`tx`), `Medium` shall encrypt
  payload-bearing infrastructure data frames via
  `SharedKeyStore::try_encrypt` (falling back to the original encrypted frame
  for GTK multicast traffic when keys are not directly re-encrypted), while
  management frames (e.g. Beacons, Probe Responses) remain unencrypted per
  IEEE 802.11.
- **RQ-MED-03 (Peer-to-Peer & Multicast Station Routing)**: Frames addressed to
  a known station MAC or a multicast/broadcast MAC shall be delivered across
  `Medium` (`transmit`) to matching enabled stations preserving `frame.attrs.freq`
  (or stamping the hosted AP's channel frequency on hosted-AP `ToDS` reflection),
  letting the receiving guest's `mac80211_hwsim` filter off-channel RX without
  breaking passive-listen protocols (5 GHz SoftAP/P2P GO beacons, passive P2P
  Listen `remain_on_channel`, Wi-Fi Aware NAN Discovery Windows). Unicast TX ACK
  gating uses `is_reachable_on_freq` (with `0` MHz treated as unset); hosted-AP
  `ToDS` reflection deduplicates non-M2U multicast per `(client_id, hwsim_addr)`
  when the AP frequency is known. P2P TX/RX counters increment for
  non-infrastructure payload data frames between distinct chips. Non-hosted
  `ToDS=1` frames whose `Addr1` BSSID is a known guest radio station route
  exclusively to that guest AP station without peer bypass or frame mutation.
  Guest-hosted `FromDS=1` multicast frames are deduplicated per receiving radio
  and not looped back to the guest AP.
- **RQ-MED-04 (AP Management & EAPOL Routing)**: Management/control frames
  addressed to an active AP BSSID (or broadcast/multicast) and ToDS EAPOL data
  frames (`is_eapol` and `is_to_ap`) on a hosted BSSID to it or PAE
  (`01:80:C2:00:00:03`) route to `ap-actor` (`InfraTarget::Ap`); other hosted
  EAPOL frames drop.
  Downlink frames emitted by `ap-actor` on `AP_SUBSCRIPTION_ID` shall be
  delivered via `Medium::handle_ap_frame` / `route_infra_packet` to enabled
  stations: periodic Beacons are delivered to all enabled stations stamped with
  `ap_freq` (so `mac80211_hwsim` passive-only scans on 5 GHz / NO-IR / DFS
  channels discover APs while the guest kernel drops off-channel beacons by
  `HWSIM_ATTR_FREQ`), while non-Beacon downlink frames (Probe Responses,
  Auth/Assoc, EAPOL, Data) are delivered only to stations reachable on the AP's
  channel (`can_receive_infra_on_freq`, or matching `dest.freq == ap_freq` for
  known unicast replies such as post-passive-scan Auth/Assoc/EAPOL M1). Non-M2U
  multicast frames are deduplicated per `(client_id, hwsim_addr)` when the AP
  frequency is known.
- **RQ-MED-05 (AP Reflection & Infrastructure M2U)**: When
  `simulate_ap_reflection` is enabled, `ToDS` frames on a hosted `KeyStore`
  BSSID that also target stations shall be reflected as `FromDS` frames.
  Multicast mDNS frames (`01:00:5E:00:00:FB` / `33:33:00:00:00:FB`) and
  unknown-unicast flooded frames on hosted infrastructure networks shall undergo
  Multicast-to-Unicast (M2U) destination MAC rewriting per recipient station so
  protected networks encrypt each copy with the recipient's pairwise key (PTK);
  guest-hosted `FromDS=1` frames are preserved without M2U rewriting.
- **RQ-MED-06 (Unknown Unicast Flooding & `hwsim_addr` Fallback)**: When an
  infrastructure frame targets an unknown unicast MAC, `resolve_targets` shall
  first fall back to matching `station.hwsim_addr` (preserving DHCP replies)
  and, if still unmatched in `route_infra_packet`, flood the frame across
  matching-channel enabled stations via M2U.
- **RQ-MED-07 (Disabled Chip Filtering)**: When a chip is disabled in `Medium`
  (`enabled == false`), station-to-station transmissions from or to that chip
  shall be dropped, and infrastructure downlink deliveries to that chip shall
  be suppressed.

### 4.4 External Network Gateways (Slirp & TAP)

- **RQ-GW-01 (Pluggable Gateway Selection)**: `WifiActor` shall route
  non-EAPOL, payload-bearing `ToDS` data frames (`InfraTarget::Slirp`) through
  the configured `GatewayTrait` implementation (`TapGateway` on Linux when
  `wifi_tap` is provided; `SlirpGateway` otherwise, with automatic fallback to
  `SlirpGateway` on non-Linux platforms). QoS Null/NoData frames
  (`is_qos_nodata`) shall be silently dropped without error.
- **RQ-GW-02 (`SlirpGateway` Uplink & Downlink Bridging)**: `SlirpGateway`
  shall register a single L2 port (`SLIRP_ID`) with `SlirpActor` on startup,
  convert uplink 802.11 data frames to IEEE 802.3 Ethernet frames via
  `wifi::ieee80211_to_ethernet`, and route downlink Ethernet frames into `FromAp`
  QoS 802.11 data frames via `Medium::handle_downlink_ethernet` using the
  destination station's associated BSSID from `KeyStore` (or all active BSSIDs
  for broadcast/multicast).
- **RQ-GW-03 (`TapGateway` Single & Pool Allocation)**: On Linux, `TapGateway`
  shall parse `--wifi-tap` configuration via `TapGateway::parse_config` as
  either the `"cvd-etap"` shortcut (expanding to pattern `"cvd-etap-%02d"` over
  pool range `6..=10`), a format pattern containing `%` (`%02d` or `%d`,
  allocating one TAP interface per chip from pool range `6..=10` in
  `on_chip_create` and releasing it in `on_chip_remove`), or a static single
  interface name shared across chips.
- **RQ-GW-04 (`TapGateway` Non-Blocking `/dev/net/tun` I/O)**: On Linux,
  `TapGateway` shall open `/dev/net/tun` with `IFF_TAP | IFF_NO_PI` and
  `O_NONBLOCK`, wrap the descriptor in `tokio::io::unix::AsyncFd`, stream
  inbound Ethernet frames into `WifiActor` (`TAP_FLAG | chip_id`), and write
  outbound IEEE 802.3 frames converted from guest `ToDS` 802.11 packets.

### 4.5 Host mDNS Multicast Reflection

- **RQ-MDNS-01 (Host Multicast Socket Subscription)**: When
  `forward_host_mdns` is true, `WifiActor` shall spawn `run_mdns_forwarder` on
  startup (`MDNS_SUBSCRIPTION_ID`), binding a UDP socket with `SO_REUSEADDR` /
  `SO_REUSEPORT` to `0.0.0.0:5353`, joining IPv4 multicast group `224.0.0.251`,
  and disabling IPv4 multicast loopback (`set_multicast_loop_v4(false)`).
- **RQ-MDNS-02 (mDNS Frame Synthesis & 802.11 Injection)**: For each IPv4 UDP
  packet received from the host multicast socket, the forwarder shall
  synthesize an IEEE 802.3 Ethernet + IPv4 (with valid header checksum) + UDP
  (`5353 -> 5353`) frame addressed to `01:00:5E:00:00:FB` and forward it via
  `MDNS_SUBSCRIPTION_ID` into `WifiActor`, which shall convert the Ethernet
  frame into `FromAp` QoS IEEE 802.11 frames (`Medium::process_ieee8023_response`)
  for delivery to simulated stations without attributing the packet to
  `hostapd_frames_rx` AP telemetry.

### 4.6 Ranging: FTM & PMSR

- **RQ-RNG-01 (IEEE 802.11mc FTM Action Frame Ranging)**: When a station
  transmits an unencrypted Public Action `FTM_REQUEST` frame (`category::PUBLIC`,
  `public_action::FTM_REQUEST`, with `ToDS=0` and `FromDS=0`) to a hosted AP
  BSSID (`InfraTarget::Ap`, intercepted via `Medium::handle_guest_packet` /
  `Medium::complete_ap_ftm` before `ApActor` forwarding) or a valid non-truncated
  `FtmRequest` to a known peer station MAC (`InfraTarget::None`):
  - For station-to-AP FTM action frames (`is_ftm_action_frame`):
    - If an AP-targeted (`InfraTarget::Ap`) FTM request has a
      multicast/broadcast destination (`da.is_multicast()`), `Medium`
      acknowledges according to `acked` and suppresses responses, `ApActor`
      forwarding, and peer forwarding.
    - If the initiator chip is disabled (`!acked`), the target AP is disabled
      (`!ap_state.is_enabled()`), or the request source MAC is owned by another
      chip (`Medium::get_station_chip_id(&src) != Some(chip_id)`), `Medium`
      enqueues an unacknowledged `TxInfoFrame` (NACK) and suppresses `ApActor`
      forwarding and responses.
    - If the target AP has `ftm_responder_enabled == false`, the initiator
      client is missing from `Medium`, the FTM request is truncated (missing
      `trigger`), or `trigger == 0`, `Medium` acknowledges the request
      (`TxInfoFrame` ACK) and emits no FTM responses without forwarding to
      `ApActor`.
    - If the target AP is enabled with `ftm_responder_enabled == true` and
      `trigger != 0`, `Medium` acknowledges the request, computes the 3D
      Euclidean distance (`f64`) and one-way time of flight (`distance / c`)
      between the `Medium` client position and `ap_state.config.position`,
      builds the initial + measurement `FINE_TIMING_MEASUREMENT` Action frames
      via `netsim_packets::build_ftm_response_frames`, and queues them as
      `HwsimMsg` frames (`transmit_from_infra`) without forwarding to `ApActor`.
  - For station-to-station FTM requests:
    - If either the initiator or responder client is disabled, or the responder
      is not reachable on the request's `HWSIM_ATTR_FREQ`
      (`Client::is_reachable_on_freq`), `Medium` enqueues an unacknowledged
      `TxInfoFrame` (NACK) and emits no FTM response frames.
    - If both clients are enabled, the responder is reachable on
      `HWSIM_ATTR_FREQ`, and `trigger == 0`, `Medium` acknowledges the request
      (`TxInfoFrame` ACK) and terminates the burst with no response frames.
    - If both clients are enabled, the responder is reachable on
      `HWSIM_ATTR_FREQ`, and `trigger != 0`, `Medium` acknowledges the request,
      computes the 3D Euclidean distance (`f64`) and one-way time of flight
      (`distance / c`) between the `Medium` client positions, builds two
      `FINE_TIMING_MEASUREMENT` Action frames via
      `netsim_packets::build_ftm_response_frames` (an initial frame with
      `dialog_token = 1`, `follow_up = 0`, zero timestamps, followed by a
      measurement frame with `dialog_token = 0`, `follow_up = 1`, and 48-bit
      `TOD`/`TOA` in 1 ps units encoding `TOA - TOD = 2 * ToF + SIFS`), and
      queues them to the initiator as `HwsimMsg` frames (`transmit_from_infra`).
- **RQ-RNG-02 (`mac80211_hwsim` PMSR Command Ranging)**: When a guest sends
  `HwsimCmd::StartPmsr`, `Medium` intercepts it on the fast path, resolves each
  enabled peer via `Medium` stations (with `hwsim_addr` fallback) and `Medium`
  client state, computes 3D distance/RTT, and queues `HwsimCmd::ReportPmsr`
  (`HWSIM_ATTR_PMSR_RESULT`, NUL-terminated `LCI`/`CIVICLOC` when requested and
  present, `NO_RESPONSE` on invalid or disabled peers, or empty `PEERS` on
  rejected requests). `HwsimCmd::AbortPmsr` is ignored as a silent no-op without
  recording client errors.

### 4.7 Observability & Telemetry

- **RQ-OBS-01 (Per-Chip Radio Statistics)**: `WifiReq::GetStatistics` shall
  return a `NetsimRadioStats` entry (`RadioKind::Wifi`) for every active chip
  containing `tx_count`, `rx_count`, `p2p_tx_count`, and `p2p_rx_count`.
- **RQ-OBS-02 (Global IPC, Error & Frame Counters)**: `WifiStats`
  (`WifiReq::GetGlobalStats`) shall track and serialize to `ProtoWifiIpcStats`:
  `hwsim_frames_rx`, `hwsim_frames_tx`, `network_packets_tx`,
  `network_packets_rx`, `hostapd_frames_tx`, `hostapd_frames_rx`,
  `wmedium_frames_tx`, `wmedium_unicast_frames_tx`, `mgmt_frames_rx`,
  `mdns_packet_count`, and categorized error counts (`hostapd_errors`,
  `network_errors`, `client_errors`, `frame_errors`, `tx_errors`,
  `other_errors`), saturating `u64` counters at `i32::MAX`.
- **RQ-OBS-03 (Upload & Download Throughput Windowing)**: `WifiStats` shall
  accumulate upload and download payload bytes over 5,000 ms sliding windows
  driven by an injectable `Clock` trait (`SystemClock` in production,
  `MockClock` in tests) and report `throughput_upload_mbps` and
  `throughput_download_mbps`.
- **RQ-OBS-04 (Protocol Action Frame API Telemetry)**: `Medium::parse_action_frame`
  shall inspect management Action frames (`NAN`, `P2P`, `DPP`, `FTM`, `GAS`)
  and increment the 18 `WifiApi` counters mapped into `WifiApiStats`
  (`WifiAwareSessionStats`, `WifiP2pManagerStats`, `WifiRttManagerStats`, and
  `WifiEasyConnectStats`), tracking active P2P group owners to distinguish
  `CreateGroup` from `Connect`.

## 5. Non-Functional Requirements

- **RQ-NFR-PERF (Fast-Path Packet Processing)**: Standard data frames shall
  avoid unnecessary full Netlink PDL decoding on the PMSR fast path by checking
  the `hwsim_cmd` byte at offset 16 first, and pop/drain `Medium` outbound
  queues without intermediate per-packet `Vec` allocations.
- **RQ-NFR-ISOLATION (Non-Blocking Per-Chip Sinks)**: Each chip's `PacketSink`
  shall be driven by an isolated spawned task fed by an unbounded channel so a
  slow or stalled guest cannot block packet routing for other chips.
- **RQ-NFR-PORTABILITY (Cross-Platform Compilation)**: `wifi-actor` shall build
  and pass unit and integration tests on Linux and macOS, gating `/dev/net/tun`
  and `nix`/`libc` dependencies behind `#[cfg(target_os = "linux")]`.

## 6. Verification

### 6.1 Automated Tests

Unit and integration tests are located in `src/wifi-actor/src/` and
`src/wifi-actor/tests/`:

- **Integration Test Suite (`src/wifi-actor/tests/`)**:
  - `mod.rs`: End-to-end chip creation, peer unicast delivery, radio disablement
    packet drop, chip deletion, and `DeviceAction::NotifyChipRemoved`
    verification (`test_full_lifecycle_and_messaging`).
  - `lifecycle_test.rs`: Chip creation, deletion, stream/sink closure
    notifications, `ChipClient` trait conformance, and radio state updates.
  - `packet_routing_test.rs`: P2P unicast, broadcast, infrastructure routing,
    Slirp uplink/downlink, mDNS peer and infrastructure discovery, management
    frame forwarding to AP, AP reflection, disabled client packet dropping,
    unknown unicast flooding, DHCP M2U race prevention, P2P transparent proxy,
    open/secure mDNS M2U and DHCP, and 802.1X controlled-port/PAE routing.
  - `gateway_test.rs`: Pluggable `GatewayTrait` injection and `ToDS` data frame
    routing to a custom gateway (`test_gateway_routing`).
  - `slirp_dual_mapping_test.rs`: Dual MAC registration (`Addr2` and
    `hwsim_addr`) ensuring Slirp downlink frames addressed to `hwsim_addr` are
    not dropped (`test_slirp_does_not_drop_with_dual_mapping`).
  - `ftm_test.rs`: Station-to-AP FTM interception (`Medium::complete_ap_ftm`,
    Euclidean RTT delivery, disabled initiator/AP NACK, disabled responder /
    `Trigger = 0` / truncated 26-byte request ACK without `ApActor` forwarding,
    undecrypted Protected Action and `FromDS=1` passthrough without FTM
    responses or flooding, broadcast suppression, and spoofed-source MAC NACK),
    station-to-station FTM interception, `HwsimMsg` response delivery with SIFS
    turnaround, `Trigger = 0` burst termination, disabled-initiator/responder
    and off-channel peer NACK handling, non-management frame filtering, and
    non-finite position clamping.
  - `pmsr_test.rs`: `HWSIM_CMD_START_PMSR` -> `HWSIM_CMD_REPORT_PMSR` 3D
    distance/RTT (`test_pmsr_interception`) and `HWSIM_CMD_ABORT_PMSR` silent
    no-op (`test_abort_pmsr_is_silent_noop`).
  - `stats_test.rs`: Client/TX error counters, hostapd/network TX counters,
    upload/download throughput window calculation with `MockClock`, and P2P
    action frame telemetry in routing.
- **Inline Unit Tests (`src/wifi/src/` and `src/wifi-actor/src/`)**:
  - `src/wifi/src/medium/core.rs`: P2P per-chip counter increments and reset
    (`test_p2p_telemetry_counters`), station pruning across `Medium::remove`,
    `Medium::del_mac_addr`, and `Medium::add_mac_addr` eviction clearing
    `KeyStore` station state while preserving surviving peer `hwsim` aliases
    and preserving live `KeyStore` state on single-device `Medium::reset`
    (`test_remove_clears_key_store_station_and_alias`,
    `test_reset_preserves_key_store_station_and_alias`,
    `test_reset_then_remove_clears_detached_key_store_station_and_alias`,
    `test_reset_then_del_mac_addr_clears_detached_key_store_station_and_alias`,
    `test_reset_then_scan_add_and_del_mac_addr_preserves_detached_station`,
    `test_reset_then_scan_after_external_key_clear_retires_detached_station`,
    `test_reset_then_mismatched_hwsim_del_mac_addr_preserves_detached_station`,
    `test_reset_then_peer_takeover_prevents_old_client_remove_clearing_key_store`,
    `test_repeated_resets_with_unassociated_macs_do_not_grow_detached_stations`,
    `test_reset_prunes_detached_stations_cleared_from_key_store`,
    `test_del_mac_addr_clears_key_store_station_and_alias`,
    `test_remove_preserves_surviving_peer_shared_hwsim_alias`,
    `test_add_mac_addr_eviction_clears_key_store_station_and_alias`), and
    NAN/P2P/DPP/FTM/GAS action frame telemetry parsing
    (`test_parse_action_frame`).
  - `src/wifi/src/medium/rx.rs`: Hosted NullFunc learning, data/EAPOL gating, and hwsim aliases.
  - `src/wifi-actor/src/key_store.rs`: Adapter forwarding for `has_station_state` and `remove_station`
    (`test_remove_station_clears_target_and_preserves_peer_alias`).
  - `src/wifi-actor/src/mdns_forwarder.rs`: IPv4 header checksum calculation
    (`test_ipv4_header_checksum_calculation`) and Ethernet/IPv4/UDP mDNS frame
    synthesis (`test_create_mdns_frame`).
  - `src/wifi/src/ftm.rs`: Truncated Action/FTM request rejection, non-mgmt
    frame rejection (`test_is_ftm_action_frame_rejects_non_mgmt_action_subtype`),
    300m RTT computation (`test_handle_ftm_request_positive_distance_computes_rtt`),
    `f64` Euclidean distance and ToF calculation, zero/non-finite distance clamping,
    and `FtmInvalidDistance` error telemetry.
  - `src/wifi/src/pmsr.rs`: Kernel-layout `handle_start_pmsr` parsing/encoding, 3D
    distance/RTT, NUL-terminated LCI/Civic, failure reporting, and
    malformed/unsupported request handling (`hwsim_addr` fallback tested in
    `src/wifi/src/medium/rx.rs`).
  - `src/wifi-actor/src/tap_gateway.rs` (Linux): Single vs. range-pool config parsing,
    zero-padded interface name formatting, pool allocation/release, and pool
    exhaustion error handling.

### 6.2 Traceability & BDD Coverage Mapping

| Requirement ID | Requirement Summary | Automated Unit / Integration Tests (`src/wifi/` & `src/wifi-actor/`) | Related Epic & BDD Feature Files (`src/reqs/`) | Coverage |
| :--- | :--- | :--- | :--- | :--- |
| **RQ-LIFE-01** | Chip Creation & Stream Registration | `lifecycle_test.rs::test_create_chip`, `mod.rs::test_full_lifecycle_and_messaging` | `bdd/wifi/WifiManager/wifi_state.feature` | **Full** |
| **RQ-LIFE-02** | Chip Read & List | `lifecycle_test.rs::test_create_chip`, `lifecycle_test.rs::test_wifi_client_implements_chip_client` | `bdd/core/observables.feature` | **Partial** (Read tested; List untested) |
| **RQ-LIFE-03** | Chip Update & Radio State Sync | `lifecycle_test.rs::test_update_chip_state`, `mod.rs::test_full_lifecycle_and_messaging` | `bdd/wifi/WifiManager/wifi_state.feature` (`REQ-WIFI-01`) | **Full** |
| **RQ-LIFE-04** | Chip Reset | `src/wifi/src/medium/core.rs::test_p2p_telemetry_counters`, `src/wifi/src/medium/core.rs::test_reset_preserves_key_store_station_and_alias`, `src/wifi/src/medium/core.rs::test_reset_then_remove_clears_detached_key_store_station_and_alias`, `src/wifi/src/medium/core.rs::test_reset_then_del_mac_addr_clears_detached_key_store_station_and_alias`, `src/wifi/src/medium/core.rs::test_reset_then_scan_add_and_del_mac_addr_preserves_detached_station`, `src/wifi/src/medium/core.rs::test_reset_then_scan_after_external_key_clear_retires_detached_station`, `src/wifi/src/medium/core.rs::test_reset_then_mismatched_hwsim_del_mac_addr_preserves_detached_station`, `src/wifi/src/medium/core.rs::test_reset_then_peer_takeover_prevents_old_client_remove_clearing_key_store`, `src/wifi/src/medium/core.rs::test_repeated_resets_with_unassociated_macs_do_not_grow_detached_stations`, `src/wifi/src/medium/core.rs::test_reset_prunes_detached_stations_cleared_from_key_store`, `ftm_test.rs::test_reset_restores_initial_position_for_ftm` | `bdd/wifi/WifiManager/wifi_state.feature` | **Full** |
| **RQ-LIFE-05** | Chip Deletion & Disconnect Notification | `lifecycle_test.rs::test_delete_chip`, `lifecycle_test.rs::test_sink_closure_notification`, `lifecycle_test.rs::test_broken_sink_map_err_disconnect_removes_chip_without_panic`, `mod.rs::test_full_lifecycle_and_messaging`, `src/wifi/src/medium/core.rs::test_remove_clears_key_store_station_and_alias`, `src/wifi/src/medium/core.rs::test_remove_preserves_surviving_peer_shared_hwsim_alias`, `src/wifi-actor/src/key_store.rs::test_remove_station_clears_target_and_preserves_peer_alias` | `bdd/wifi/WifiManager/wifi_state.feature` | **Full** |
| **RQ-HWSIM-01** | `HwsimMsg` Validation & Parsing | `stats_test.rs::test_client_error_stat`, `packet_routing_test.rs::test_p2p_wifi_direct_flow` | `epics/wifi.md` | **Full** |
| **RQ-HWSIM-02** | Conditional `TxInfoFrame` Ack | `packet_routing_test.rs::test_hwsim_tx_stat_ack_conditional`, `packet_routing_test.rs::test_p2p_action_survives_hosted_ap_traffic_within_ttl`, `packet_routing_test.rs::test_hosted_ap_tods_reflection_acks_during_peer_p2p_listen`, `packet_routing_test.rs::test_non_tods_hosted_bssid_frame_nacks_for_off_channel_peer`, `packet_routing_test.rs::test_non_p2p_hw_scan_clears_listen_and_expires_to_radio_freq`, `packet_routing_test.rs::test_non_go_p2p_probe_response_listen_expires_after_1000ms`, `packet_routing_test.rs::test_nacked_p2p_action_restores_unexpired_listen_then_expires`, `packet_routing_test.rs::test_p2p_go_probe_response_clears_listen`, `multiclient_nullfunc_test.rs::test_to_ds_qos_nullfunc_acks_and_learns_bssid_for_unicast_downlink`, `multiclient_nullfunc_test.rs::test_undecrypted_protected_to_ds_nullfunc_is_nacked`, `src/wifi/src/medium/rx.rs::test_resolve_tx_packet_hosted_to_ds_qos_nodata_registers_bssid_and_acks`, `src/wifi/src/medium/rx.rs::test_resolve_tx_packet_secure_ap_unassociated_plaintext_nodata_nacked`, `src/wifi/src/medium/rx.rs::test_resolve_tx_packet_enterprise_open_unassociated_nodata_nacked`, `src/wifi/src/medium/rx.rs::test_resolve_tx_packet_secure_ap_associated_qos_nodata_acks_without_hijack`, `src/wifi/src/medium/rx.rs::test_resolve_tx_packet_open_ap_cross_bssid_nodata_nacked`, `src/wifi/src/medium/tx.rs::test_classify_tx_activity_branches`, `src/wifi/src/medium/tx.rs::test_classify_tx_activity_hosted_ap_branches`, `src/wifi/src/medium/tx.rs::test_transmit_nacks_off_channel_unicast_while_preserving_sender_freq`, `src/wifi/src/medium/tx.rs::test_transmit_acks_p2p_social_channel_2462_listen`, `src/wifi/src/medium/tx.rs::test_transmit_acks_hosted_ap_tods_to_off_channel_peer_with_ap_freq`, `src/wifi/src/medium/tx.rs::test_transmit_acks_and_drops_hosted_ap_tods_to_disabled_peer`, `src/wifi/src/medium/tx.rs::test_transmit_hosted_ap_tods_self_unicast_and_empty_targets_ack`, `src/wifi/src/medium/tx.rs::test_transmit_acks_and_delivers_zero_freq_unicast`, `src/wifi/src/medium/types.rs::test_unassociated_client_is_unreachable_after_timed_window_expires`, `src/wifi/src/medium/types.rs::test_record_tx_hosted_ap_updates_radio_freq_without_clearing_p2p_windows`, `src/wifi/src/medium/types.rs::test_record_tx_hosted_ap_clears_scan_window`, `src/wifi/src/medium/tx.rs::test_ack_frame_hosted_ap_tods_nack_preserves_p2p_action`, `src/wifi/src/medium/tx.rs::test_ack_frame_nack_without_freq_preserves_p2p_action`, `packet_routing_test.rs::test_p2p_wifi_direct_flow`, `stats_test.rs::test_tx_error_stat` | `epics/wifi.md` | **Full** |
| **RQ-HWSIM-03** | Outbound `HwsimMsg` Encapsulation | `packet_routing_test.rs::test_p2p_wifi_direct_flow`, `packet_routing_test.rs::test_infra_flow_real`, `packet_routing_test.rs::test_ap_probe_response_stamps_ap_freq_and_isolates_bands`, `packet_routing_test.rs::test_ap_channel_update_restamps_beacons_and_isolates_stations`, `packet_routing_test.rs::test_unseen_station_receives_passive_beacons_stamped_with_ap_freq`, `src/wifi/src/medium/tx.rs::test_route_infra_packet_stamps_ap_channel_freq_over_nonzero_station_freq`, `src/wifi/src/medium/tx.rs::test_route_infra_packet_falls_back_to_station_freq_when_ap_freq_unset`, `src/wifi/src/medium/tx.rs::test_handle_ap_frame_uses_carried_freq_after_bssid_removal`, `src/wifi/src/medium/tx.rs::test_handle_ap_frame_prefers_carried_freq_over_updated_bssid`, `src/wifi/src/medium/tx.rs::test_handle_ap_frame_treats_zero_carried_freq_as_unset`, `src/wifi/src/medium/tx.rs::test_transmit_hosted_ap_tods_reflection_uses_ap_freq`, `src/lifecycle.rs::test_on_typed_stream_ap_downlink_forwards_carried_freq` (`ap-actor`: `lifecycle_test.rs::test_ap_lifecycle_updates_shared_key_store_bssid_freq`, `src/service.rs::test_delete_deauth_carries_ap_freq_and_clears_key_store`, `src/service.rs::test_channel_update_preserves_queued_deauth_freq`, `src/service.rs::test_combined_channel_update_and_force_disconnect_uses_prior_freq`, `src/service.rs::test_reset_after_default_ap_channel_update_preserves_queued_deauth_freq`, `src/service.rs::test_delayed_frame_preserves_freq_after_channel_update`, `src/service.rs::test_beacon_carries_ap_channel_freq`, `src/service.rs::test_broadcast_probe_response_carries_ap_channel_freq`, `src/service.rs::test_unicast_probe_response_carries_ap_channel_freq`, `association_test.rs::test_delayed_eapol_m1_carries_ap_channel_freq`) | `epics/wifi.md` | **Full** |
| **RQ-MED-01** | Station Learning & Dual MAC Mapping | `slirp_dual_mapping_test.rs::test_slirp_does_not_drop_with_dual_mapping`, `multiclient_nullfunc_test.rs::test_colliding_hwsim_stations_receive_distinct_encrypted_m2u_frames`, `src/wifi/src/medium/rx.rs::test_resolve_tx_packet_control_frame_preserves_hwsim_alias`, `src/wifi/src/medium/rx.rs::test_resolve_tx_packet_unhosted_assoc_req_preserves_hwsim_alias`, `src/wifi/src/medium/rx.rs::test_resolve_tx_packet_broadcast_assoc_req_preserves_hwsim_alias`, `src/wifi/src/medium/rx.rs::test_handle_guest_packet_hosted_reassoc_req_queues_hwsim_addr`, `src/wifi/src/medium/rx.rs::test_resolve_tx_packet_hosted_eapol_updates_alias_for_managed_sta`, `src/wifi/src/medium/rx.rs::test_resolve_tx_packet_hosted_eapol_ignores_unmanaged_sta`, `src/wifi/src/medium/rx.rs::test_handle_guest_packet_hosted_assoc_req_queues_hwsim_addr`, `src/wifi/src/medium/rx.rs::test_resolve_tx_packet_undecrypted_protected_nodata_preserves_state`, `src/wifi-actor/src/lifecycle.rs::test_pipelined_reset_before_assoc_promotes_hwsim_alias`, `src/ap-actor/tests/association_test.rs::test_assoc_req_hwsim_alias_staging_guards`, `src/wifi/src/medium/core.rs::test_del_mac_addr_clears_key_store_station_and_alias`, `src/wifi/src/medium/core.rs::test_add_mac_addr_eviction_clears_key_store_station_and_alias` | `bdd/wifi/WifiManager/wifi_ap.feature` | **Full** |
| **RQ-MED-02** | WPA2/WPA3 Decryption, Controlled Port & Re-Encryption | `packet_routing_test.rs::test_secure_network_dhcp_broadcast`, `packet_routing_test.rs::test_dhcp_m2u_race_condition`, `packet_routing_test.rs::test_secure_ap_beacons_remain_plaintext`, `packet_routing_test.rs::test_secure_ap_probe_responses_remain_plaintext`, `packet_routing_test.rs::test_controlled_port_drops_uplink_data_while_blocked`, `packet_routing_test.rs::test_authorized_wpa2_station_drops_undecrypted_protected_uplink_with_wrong_ptk`, `packet_routing_test.rs::test_controlled_port_delivers_encrypted_uplink_data_once_authorized`, `packet_routing_test.rs::test_controlled_port_drops_plaintext_uplink_data_on_secure_ap_when_authorized`, `src/wifi/src/medium/rx.rs::test_resolve_tx_packet_drops_hosted_non_payload_data_with_body`, `src/wifi/src/medium/rx.rs::test_resolve_tx_packet_drops_empty_hosted_cf_ack_to_broadcast`, `src/wifi/src/medium/rx.rs::test_determine_routes_ignores_non_payload_data_for_slirp` | `bdd/wifi/WifiManager/wifi_auth.feature` (`REQ-WIFI-03`, `REQ-WIFI-04`) | **Full** |
| **RQ-MED-03** | P2P & Multicast Station Routing | `packet_routing_test.rs::test_p2p_wifi_direct_flow`, `packet_routing_test.rs::test_broadcast_flow_real`, `packet_routing_test.rs::test_p2p_transparent_proxy`, `packet_routing_test.rs::test_p2p_data_frame_with_ftm_bytes_not_intercepted`, `src/wifi/src/medium/tx.rs::test_transmit_delivers_peer_broadcast_with_sender_freq_for_passive_listen`, `src/wifi/src/medium/tx.rs::test_transmit_nacks_off_channel_unicast_while_preserving_sender_freq`, `src/wifi/src/medium/tx.rs::test_transmit_acks_p2p_social_channel_2462_listen`, `src/wifi/src/medium/tx.rs::test_transmit_acks_hosted_ap_tods_to_off_channel_peer_with_ap_freq`, `src/wifi/src/medium/tx.rs::test_transmit_deduplicates_hosted_ap_multicast_reflection` | `bdd/wifi/WifiP2pManager/wifi_p2p.feature`, `bdd/wifi/WifiAwareManager/wifi_aware.feature` (`REQ-WIFI-08`..`10`), `bdd/core/p2p.feature` | **Full** |
| **RQ-MED-04** | AP Management & EAPOL Routing | `packet_routing_test.rs::test_station_to_ap_mgmt_stub`, `packet_routing_test.rs::test_infra_flow_real`, `packet_routing_test.rs::test_controlled_port_allows_eapol_uplink_while_blocked`, `packet_routing_test.rs::test_controlled_port_allows_pae_group_eapol_uplink_while_blocked`, `src/wifi/src/medium/rx.rs::test_resolve_tx_packet_drops_hosted_eapol_to_peer`, `src/wifi/src/medium/rx.rs::test_resolve_tx_packet_drops_hosted_eapol_to_broadcast`, `packet_routing_test.rs::test_ap_probe_response_stamps_ap_freq_and_isolates_bands`, `packet_routing_test.rs::test_ap_channel_update_restamps_beacons_and_isolates_stations`, `packet_routing_test.rs::test_unseen_station_receives_passive_beacons_stamped_with_ap_freq`, `src/wifi/src/medium/types.rs::test_can_receive_infra_on_freq_preserves_home_channel_during_p2p_windows`, `src/wifi/src/medium/types.rs::test_can_receive_infra_on_freq_allows_active_scan_and_home_channel`, `src/wifi/src/medium/types.rs::test_can_receive_infra_on_freq_allows_unseen_and_blocks_idle`, `src/wifi/src/medium/types.rs::test_record_tx_ignores_zero_freq`, `src/wifi/src/medium/tx.rs::test_route_infra_packet_isolates_probe_responses_by_channel`, `src/wifi/src/medium/tx.rs::test_handle_ap_frame_gates_off_channel_station_after_bssid_removal`, `src/wifi/src/medium/tx.rs::test_route_infra_packet_delivers_passive_beacons_to_all_enabled_stations`, `src/wifi/src/medium/tx.rs::test_route_infra_packet_delivers_hosted_ap_during_p2p_listen`, `src/wifi/src/medium/tx.rs::test_route_infra_packet_delivers_unicast_auth_resp_after_passive_scan`, `src/wifi/src/medium/tx.rs::test_route_infra_packet_deduplicates_multicast_across_stale_scan_freqs`, `stats_test.rs::test_hostapd_and_network_tx_stats` | `bdd/wifi/WifiManager/wifi_ap.feature`, `wifi_scanning.feature` (`REQ-WIFI-01`, `REQ-WIFI-02`) | **Full** |
| **RQ-MED-05** | AP Reflection & Infrastructure M2U | `packet_routing_test.rs::test_ap_reflection_flow_stub`, `test_open_network_mdns_m2u`, `test_open_network_non_mdns_remains_broadcast`, `test_mdns_discovery_infrastructure_flow` | `bdd/wifi/NsdManager/wifi_service_discovery.feature` (`REQ-WIFI-07`), `bdd/network_services/nsd.feature` | **Full** |
| **RQ-MED-06** | Unknown Unicast Flooding & DHCP Fallback | `packet_routing_test.rs::test_unknown_unicast_flooding`, `test_open_network_dhcp`, `test_secure_network_dhcp_broadcast` | `bdd/wifi/WifiManager/wifi_ap.feature` | **Full** |
| **RQ-MED-07** | Disabled Chip Filtering | `packet_routing_test.rs::test_disabled_client_drop_stub`, `mod.rs::test_full_lifecycle_and_messaging` | `bdd/wifi/WifiManager/wifi_state.feature` | **Full** |
| **RQ-GW-01** | Pluggable Gateway Selection & QoS NoData Drop | `gateway_test.rs::test_gateway_routing`, `packet_routing_test.rs::test_uplink_data_flow_stub` | `bdd/performance/gateway_performance.feature` | **Full** |
| **RQ-GW-02** | `SlirpGateway` 802.11 <-> 802.3 Bridging | `packet_routing_test.rs::test_uplink_data_flow_stub`, `test_uplink_multicast_flow`, `test_downlink_data_flow_stub`, `slirp_dual_mapping_test.rs` | `bdd/wifi/WifiManager/wifi_ap.feature` | **Full** |
| **RQ-GW-03** | `TapGateway` Single & Pool Allocation | `src/tap_gateway.rs::test_new_config_parsing`, `test_format_name`, `test_allocate_next_tap`, `test_allocate_exhausted_pool`, `test_allocate_single_mode` | `N/A` | **Full** |
| **RQ-GW-04** | `TapGateway` `/dev/net/tun` Data Plane | `tests/veth_test.rs::test_udp_guest_to_host` (currently disabled in `tests/mod.rs`) | `bdd/performance/gateway_performance.feature` | **Gap** (Requires `CAP_NET_ADMIN` / root privileges) |
| **RQ-MDNS-01** | Host Multicast Socket Subscription | `N/A` (Live UDP multicast socket loop in `run_mdns_forwarder`) | `bdd/network_services/forward_host_mdns.feature` | **Partial** (Covered by E2E BDD scenario) |
| **RQ-MDNS-02** | Host mDNS Frame Synthesis & 802.11 Injection | `src/mdns_forwarder.rs::test_create_mdns_frame`, `test_mdns_forwarder_isolates_container_source_ip_to_slirp_gateway`, `src/lifecycle.rs::test_on_typed_stream_mdns_without_ap_drops_cleanly`, `test_on_typed_stream_mdns_malformed_packet_records_error_stat`, `packet_routing_test.rs::test_host_mdns_forwarded_to_open_ap_station`, `test_host_mdns_forwarded_to_wpa2_station_encrypted_with_ptk` | `bdd/network_services/forward_host_mdns.feature`, `bdd/wifi/NsdManager/wifi_service_discovery.feature` | **Full** |
| **RQ-RNG-01** | IEEE 802.11mc FTM Action Frame Ranging | `src/wifi/src/ftm.rs` unit tests, `src/wifi/src/medium/rx.rs::test_handle_guest_packet_*_ftm*`, `ftm_test.rs` (`test_station_ranging_to_ap_responder_enabled`, `test_station_ranging_to_ap_responder_disabled`, `test_station_ranging_to_ap_trigger_zero`, `test_station_ranging_to_disabled_ap`, `test_station_truncated_ftm_request_to_ap_does_not_fall_through`, `test_station_ranging_to_ap_initiator_chip_disabled`, `test_station_protected_action_frame_to_ap_emits_no_ftm_responses`, `test_station_broadcast_ftm_request_emits_no_responses`, `test_station_from_ds_ftm_request_emits_no_responses_or_flooding`, `test_station_spoofed_source_mac_ftm_request_to_ap_emits_no_responses`, `test_wifi_actor_ftm_request_interception`, `test_ftm_request_peer_chip_disabled_nacks_and_drops_responses`, `test_ftm_request_initiator_chip_disabled_nacks_and_drops_responses`, `test_ftm_request_off_channel_peer_nacks_and_drops_responses`, `test_ftm_request_trigger_zero_acks_without_responses`, `test_ftm_request_rtt_scales_with_distance`, `test_reset_restores_initial_position_for_ftm`) | `bdd/wifi/WifiRttManager/wifi_ranging.feature` | **Full** |
| **RQ-RNG-02** | `mac80211_hwsim` PMSR Command Ranging | `pmsr_test.rs::test_pmsr_interception`, `pmsr_test.rs::test_abort_pmsr_is_silent_noop`, `src/wifi/src/pmsr.rs` unit tests, `src/wifi/src/medium/rx.rs::test_handle_guest_packet_start_pmsr_hwsim_fallback_and_disabled_skip` | `bdd/wifi/WifiRttManager/wifi_ranging.feature` | **Partial** (LCI/Civicloc station wiring & built-in AP lookup follow behind b/574219862) |
| **RQ-OBS-01** | Per-Chip Radio Statistics (`GetStatistics`) | `stats_test.rs::test_p2p_telemetry_in_routing`, `src/wifi/src/medium/core.rs::test_p2p_telemetry_counters` | `bdd/core/netsim_observables.feature`, `bdd/core/observables.feature` | **Full** |
| **RQ-OBS-02** | Global IPC, Error & Frame Counters | `stats_test.rs::test_client_error_stat`, `test_tx_error_stat`, `test_hostapd_and_network_tx_stats` | `bdd/core/netsim_observables.feature` | **Full** |
| **RQ-OBS-03** | Upload & Download Throughput Windowing | `stats_test.rs::test_throughput_stats` | `bdd/core/netsim_observables.feature` | **Full** |
| **RQ-OBS-04** | Protocol Action Frame API Telemetry (`WifiApi`) | `src/wifi/src/medium/core.rs::test_parse_action_frame`, `stats_test.rs::test_p2p_telemetry_in_routing` | `bdd/core/netsim_observables.feature` | **Full** |

### 6.3 Coverage Gaps

- **RQ-GW-04 (Linux TAP Data-Plane Integration Test)**: `tests/veth_test.rs`
  (`test_udp_guest_to_host`) is currently commented out in `tests/mod.rs`
  because opening `/dev/net/tun` and configuring `veth`/`tap` interfaces
  requires `CAP_NET_ADMIN` privileges unavailable in unprivileged hermetic test
  sandboxes. Only the pure configuration and pool-allocation logic in
  `tap_gateway.rs` runs in standard unit tests.
- **RQ-LIFE-02 (`handle_list` Actor Round-Trip)**:
  There is no integration test in `lifecycle_test.rs` exercising
  `read_count_for_testing` (`handle_list`) end-to-end.
- **RQ-RNG-02 (Station LCI/Civicloc & Built-in AP PMSR Wiring)**: Live station
  `lci`/`civicloc` and built-in AP lookup in `src/wifi/src/pmsr.rs` follow behind
  b/574219862 (b/574221062 / b/543111850).
- **Distance-Based RSSI Attenuation & Roaming (`REQ-WIFI-02`, `REQ-WIFI-05`, `REQ-WIFI-06`)**:
  Outbound `HwsimMsg` frames currently default to a static `-50` dBm signal
  attribute (`create_hwsim_msg_from_frame` in `src/wifi/src/medium/utils.rs`) rather
  than computing path-loss RSSI from 3D `Position` distance. Consequently,
  distance-based scan filtering and RSSI-driven roaming scenarios in
  `wifi_scanning.feature` and `wifi_roaming.feature` remain tagged `@nyi`.
