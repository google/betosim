// Copyright 2025-2026 The Android Open Source Project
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

use actor_framework::{ActorService, DynContext};
use tracing::{error, info, warn};

use crate::{
    ap_actor::{
        ApActor, ApConfig, ApDownlinkFrame, ApId, ApReq, ApResponse, ApState, DEFAULT_AP_ID,
        WIFI_STREAM_ID,
    },
    error::ApError,
};

// 1024 microseconds per Time Unit (TU)
const TU_INTERVAL_US: u128 = 1024;

// Reason Code 3: deauthenticated because sending STA is leaving (or has left) IBSS or ESS.
const DEAUTH_REASON_STA_LEAVING: u16 = 3;

const BAND_24GHZ_BASE_MHZ: u32 = 2407;
const BAND_24GHZ_CH14_MHZ: u32 = 2484;
const BAND_5GHZ_BASE_MHZ: u32 = 5000;
const CHANNEL_SPACING_MHZ: u32 = 5;
const MIN_24GHZ_CHANNEL: u8 = 1;
const MAX_24GHZ_LINEAR_CHANNEL: u8 = 13;
const CHANNEL_14: u8 = 14;
const MIN_5GHZ_CHANNEL: u8 = 32;
const MAX_5GHZ_CHANNEL: u8 = 177;

pub const fn channel_to_freq(channel: u8) -> Option<u32> {
    match channel {
        MIN_24GHZ_CHANNEL..=MAX_24GHZ_LINEAR_CHANNEL => {
            Some(BAND_24GHZ_BASE_MHZ + CHANNEL_SPACING_MHZ * (channel as u32))
        }
        CHANNEL_14 => Some(BAND_24GHZ_CH14_MHZ),
        MIN_5GHZ_CHANNEL..=MAX_5GHZ_CHANNEL => {
            Some(BAND_5GHZ_BASE_MHZ + CHANNEL_SPACING_MHZ * (channel as u32))
        }
        _ => None,
    }
}

impl ActorService for ApActor {
    type Id = ApId;
    type Create = crate::ap_actor::ApConfig;
    type Update = crate::ap_actor::ApActorUpdate;
    type Action = ApReq;
    type ActionResult = ApResponse;

    type Error = ApError;
    type Entity = ApState;
    type TypedStream = ();

    async fn handle_create(
        &mut self,
        id: Option<Self::Id>,
        params: Self::Create,
        _: &mut DynContext<Self>,
    ) -> Result<Self::Id, Self::Error> {
        let id_val = if let Some(i) = id {
            if i.0 >= self.next_ap_id {
                self.next_ap_id = i.0 + 1;
            }
            i
        } else {
            let i = self.next_ap_id;
            self.next_ap_id += 1;
            ApId(i)
        };

        if self.aps.contains_key(&id_val) {
            return Err(ApError::ApAlreadyExists(id_val.0));
        }

        let state = ApState::new(id_val, params);
        if id_val == DEFAULT_AP_ID {
            self.default_ap_config = Some(state.config.clone());
        }
        self.register_ap_station(id_val, &state.config);
        self.aps.insert(id_val, state);

        info!("Created AP with ID: {}", id_val);
        Ok(id_val)
    }

    async fn handle_get(
        &self,
        id: Self::Id,
        _: &mut DynContext<Self>,
    ) -> Result<Option<Self::Entity>, Self::Error> {
        Ok(self.aps.get(&id).cloned())
    }

    async fn handle_update(
        &mut self,
        id: Self::Id,
        patch: Self::Update,
        _: &mut DynContext<Self>,
    ) -> Result<Self::Entity, Self::Error> {
        let ap_state = self.aps.get_mut(&id).ok_or(ApError::ApNotFound(id.0))?;

        let mut station_changed = patch.position.is_some();
        if let Some(pos) = patch.position {
            ap_state.config.position = pos;
        }

        if let Some(ap_u) = patch.ap_update {
            if let Some(ssid) = ap_u.ssid {
                ap_state.config.ssid = ssid;
            }
            for mac_str in ap_u.force_disconnect {
                // Find MAC for this string
                let Ok(mac) = mac_str.parse::<netsim_packets::MacAddr>() else {
                    warn!(
                        code = crate::err::Code::ForceDisconnectInvalidMac as u32,
                        "Invalid MAC address in force_disconnect: {}", mac_str
                    );
                    continue;
                };

                if !ap_state.associations.contains(&mac) {
                    warn!(
                        code = crate::err::Code::ForceDisconnectUnknownMac as u32,
                        "Requested force disconnect for unknown MAC: {}", mac
                    );
                    continue;
                }
                ap_state.clear_station_state(&mac);
                self.shared_keys.remove_station_for_bssid(&mac, &ap_state.config.bssid);
                send_deauth(self.sink.as_ref(), &self.manager, ap_state, mac);
            }
            if let Some(channel) = ap_u.channel {
                ap_state.config.channel = channel;
                self.shared_keys.set_bssid_freq(ap_state.config.bssid, channel_to_freq(channel));
                station_changed = true;
            }
        }

        if let Some(enabled) = patch.enabled {
            ap_state.enabled = enabled;
        }

        if station_changed {
            self.shared_keys.update_ap_station(ap_station_info(id, &ap_state.config));
        }

        Ok(ap_state.clone())
    }

    async fn handle_delete(
        &mut self,
        id: Self::Id,
        _: &mut DynContext<Self>,
    ) -> Result<(), Self::Error> {
        if let Some(mut state) = self.aps.remove(&id) {
            for mac in std::mem::take(&mut state.associations) {
                if self.aps.values().any(|other| {
                    other.config.bssid == state.config.bssid && other.associations.contains(&mac)
                }) {
                    continue;
                }
                send_deauth(self.sink.as_ref(), &self.manager, &mut state, mac);
                self.shared_keys.remove_station_for_bssid(&mac, &state.config.bssid);
            }
            self.shared_keys.remove_ap_station_by_id(id);
            let survivors = self.aps.iter().filter(|(_, ap)| ap.config.bssid == state.config.bssid);
            if let Some((&oid, other)) = survivors.min_by_key(|(oid, _)| oid.0) {
                self.register_ap_station(oid, &other.config);
            } else {
                self.shared_keys.remove_bssid(&state.config.bssid);
            }
            info!("Deleted AP with ID: {}", id);
        } else {
            warn!(
                code = crate::err::Code::DeleteApNotFound as u32,
                "Attempted to delete non-existent AP with ID: {}", id
            );
        }
        Ok(())
    }

    async fn handle_list(
        &mut self,
        _: &mut DynContext<Self>,
    ) -> Result<Vec<Self::Entity>, Self::Error> {
        Ok(self.aps.values().cloned().collect())
    }

    async fn handle_action(
        &mut self,
        id: Option<Self::Id>,
        action: Self::Action,
        ctx: &mut DynContext<Self>,
    ) -> Result<Self::ActionResult, Self::Error> {
        match action {
            ApReq::Register { stream, sink, shared_keys, beacon_interval } => {
                if self.sink.is_some() {
                    return Err(ApError::Internal(
                        "ApActor: Register called more than once!".into(),
                    ));
                }
                info!("Registering AP singleton stream/sink with interval: {:?}", beacon_interval);
                self.sink = Some(sink);
                // Register new ApActor instances in the global shared keys context
                // No longer need Contextual Strangler because shared_keys supports HashSet.
                self.shared_keys = shared_keys;
                for (&ap_id, ap_state) in &self.aps {
                    self.register_ap_station(ap_id, &ap_state.config);
                }

                let tus = (beacon_interval.as_micros() / TU_INTERVAL_US) as u16;
                self.beacon_interval = Some(tus);

                let stream_id = ApId(WIFI_STREAM_ID);
                ctx.add_stream(stream_id, stream);

                ctx.set_interval(beacon_interval);
                Ok(ApResponse::Ok)
            }
            ApReq::Disconnect { mac } => {
                let id = id.ok_or_else(|| {
                    ApError::Internal("ApActor: Disconnect requires an ID".into())
                })?;
                let ap_state = self.aps.get_mut(&id).ok_or(ApError::ApNotFound(id.0))?;

                if ap_state.associations.contains(&mac) {
                    info!("ApActor: Force disconnecting MAC {} from AP {}", mac, id);
                    ap_state.clear_station_state(&mac);
                    self.shared_keys.remove_station_for_bssid(&mac, &ap_state.config.bssid);
                    send_deauth(self.sink.as_ref(), &self.manager, ap_state, mac);
                } else {
                    warn!(
                        code = crate::err::Code::DisconnectUnknownMac as u32,
                        "ApActor: Requested disconnect for unknown MAC {} on AP {}", mac, id
                    );
                }
                Ok(ApResponse::Ok)
            }
            ApReq::Reset => {
                self.handle_reset();
                Ok(ApResponse::Ok)
            }
        }
    }
}

impl ApActor {
    fn register_ap_station(&self, id: ApId, config: &ApConfig) {
        let (is_secure, enterprise) = bssid_mode_flags(config);
        self.shared_keys.register_ap(
            ap_station_info(id, config),
            is_secure,
            enterprise,
            channel_to_freq(config.channel),
        );
    }

    fn handle_reset(&mut self) {
        self.aps.retain(|id, _| *id == DEFAULT_AP_ID);
        let base_config =
            self.default_ap_config.clone().unwrap_or_else(|| ApState::default().config);
        let (is_secure, enterprise) = bssid_mode_flags(&base_config);
        self.shared_keys.reset_with_ap(
            ap_station_info(DEFAULT_AP_ID, &base_config),
            is_secure,
            enterprise,
            channel_to_freq(base_config.channel),
        );
        if let Some(default_ap) = self.aps.get_mut(&DEFAULT_AP_ID) {
            default_ap.reset(base_config);
        } else {
            self.aps.insert(DEFAULT_AP_ID, ApState::new(DEFAULT_AP_ID, base_config));
        }
        self.next_ap_id = DEFAULT_AP_ID.0 + 1;
    }
}

fn ap_station_info(id: ApId, c: &ApConfig) -> crate::shared::ApStationInfo {
    crate::shared::ApStationInfo { id, bssid: c.bssid, position: c.position, channel: c.channel }
}

fn bssid_mode_flags(cfg: &ApConfig) -> (bool, bool) {
    (cfg.wpa_passphrase.is_some(), cfg.enterprise_enabled)
}

fn send_deauth(
    sink: Option<&tokio::sync::mpsc::UnboundedSender<ApDownlinkFrame>>,
    manager: &crate::ieee802_11::Ieee80211Manager,
    ap_state: &mut ApState,
    mac: netsim_packets::MacAddr,
) {
    if let Some(sink) = sink {
        let frame = manager.build_deauth_frame(ap_state, mac, DEAUTH_REASON_STA_LEAVING);
        let downlink =
            ApDownlinkFrame::from_channel(bytes::Bytes::from(frame), ap_state.config.channel);
        if let Err(error) = sink.send(downlink) {
            error!(
                code = crate::err::Code::DeauthSendFailed as u32,
                %error,
                "Failed to send Deauth frame"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    use netsim_packets::{
        FrameControl, Ieee80211, MacAddr, MacHeader3Addr, SequenceControl, management_subtype,
        tags, write_ie,
    };
    use tokio::sync::mpsc;
    use zerocopy::{FromBytes, IntoBytes};

    use super::*;
    use crate::{
        ap_client::ApClient,
        shared::{CCMP_TK_LEN, SharedKeyStore},
    };

    const SHARED_BSSID: MacAddr = MacAddr::new([0x02, 0xAA, 0x00, 0x00, 0x00, 0x03]);
    const TEST_STA: MacAddr = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x11]);
    const OTHER_STA: MacAddr = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x22]);
    const SURVIVOR_AP_ID: ApId = ApId(1);
    const DELETED_AP_ID: ApId = ApId(2);

    #[derive(Debug)]
    struct DeauthFrame {
        da: MacAddr,
        sa: MacAddr,
        bssid: MacAddr,
        reason: u16,
    }

    async fn delete_duplicate_bssid_ap(
        bssid: MacAddr,
        survivor_stas: &[MacAddr],
        deleted_stas: &[MacAddr],
    ) -> (Arc<SharedKeyStore>, Vec<DeauthFrame>) {
        let shared_keys = Arc::new(SharedKeyStore::new());
        let mut actor = ApActor::new(Arc::clone(&shared_keys));
        let config = ApConfig {
            bssid,
            wpa_passphrase: Some("password123".to_string()),
            ..ApConfig::default()
        };
        // Seed associations directly because unicast dispatch in lifecycle.rs stops at the first
        // matching AP in randomized HashMap iteration order.
        for (id, stas) in [(SURVIVOR_AP_ID, survivor_stas), (DELETED_AP_ID, deleted_stas)] {
            let mut ap = ApState::new(id, config.clone());
            ap.associations.extend(stas.iter().copied());
            actor.aps.insert(id, ap);
        }

        let (runner, client) = crate::new();
        let handle = tokio::spawn(runner.run(actor));
        let (tx, mut rx) = mpsc::unbounded_channel();
        client
            .register(
                Box::pin(tokio_stream::pending()),
                tx,
                Arc::clone(&shared_keys),
                Duration::from_secs(10),
            )
            .await
            .unwrap();
        for &sta in survivor_stas.iter().chain(deleted_stas) {
            shared_keys.add_session_for_bssid(sta, bssid, vec![0x42; CCMP_TK_LEN]);
        }
        client.destroy_ap(DELETED_AP_ID.0).await.unwrap();
        handle.abort();
        let _ = handle.await;

        let mut deauths = Vec::new();
        while let Ok(downlink) = rx.try_recv() {
            let raw = &downlink.frame;
            let frame = Ieee80211::decode(raw).expect("valid 802.11 frame");
            if !frame.is_mgmt() || frame.stype() != management_subtype::DEAUTHENTICATION {
                continue;
            }
            let (hdr, rest) = MacHeader3Addr::read_from_prefix(raw).expect("deauth MAC header");
            let reason = u16::from_le_bytes(rest.try_into().expect("2-byte deauth reason code"));
            deauths.push(DeauthFrame { da: hdr.addr1, sa: hdr.addr2, bssid: hdr.addr3, reason });
        }
        (shared_keys, deauths)
    }

    #[test]
    fn test_channel_to_freq_converts_24ghz_5ghz_and_rejects_invalid() {
        let valid = [
            (1, 2412),
            (6, 2437),
            (11, 2462),
            (13, 2472),
            (14, 2484),
            (32, 5160),
            (36, 5180),
            (149, 5745),
            (177, 5885),
        ];
        for (ch, mhz) in valid {
            assert_eq!(channel_to_freq(ch), Some(mhz), "channel {ch}");
        }
        for ch in [0, 15, 31, 178, 255] {
            assert_eq!(channel_to_freq(ch), None, "channel {ch}");
        }
    }

    #[tokio::test]
    async fn test_handle_delete_duplicate_bssid_keeps_shared_station() {
        let (shared_keys, deauths) =
            delete_duplicate_bssid_ap(SHARED_BSSID, &[TEST_STA], &[TEST_STA]).await;

        assert!(deauths.is_empty(), "unexpected deauth frames: {deauths:?}");
        assert_eq!(shared_keys.get_station_bssid(&TEST_STA), Some(SHARED_BSSID));
        assert!(!shared_keys.is_uplink_port_blocked(&TEST_STA, &SHARED_BSSID));
    }

    #[tokio::test]
    async fn test_handle_delete_duplicate_bssid_removes_unshared_station() {
        let (shared_keys, deauths) =
            delete_duplicate_bssid_ap(SHARED_BSSID, &[OTHER_STA], &[TEST_STA]).await;

        let [deauth] = deauths.as_slice() else {
            panic!("expected 1 deauth frame, got {deauths:?}");
        };
        assert_eq!(deauth.da, TEST_STA);
        assert_eq!(deauth.sa, SHARED_BSSID);
        assert_eq!(deauth.bssid, SHARED_BSSID);
        assert_eq!(deauth.reason, DEAUTH_REASON_STA_LEAVING);
        assert!(!shared_keys.has_station(&TEST_STA));
        assert_eq!(shared_keys.get_station_bssid(&OTHER_STA), Some(SHARED_BSSID));
    }

    const CH_1: u8 = 1;
    const CH_11: u8 = 11;
    const CH_36: u8 = 36;
    const FREQ_2412: u32 = 2412;
    const FREQ_2462: u32 = 2462;
    const FREQ_5180: u32 = 5180;
    const FC_PROBE_REQ: u16 = (management_subtype::PROBE_REQUEST as u16) << 4;
    const TEST_BEACON_INTERVAL: Duration = Duration::from_secs(60);
    const TEST_FAST_BEACON_INTERVAL: Duration = Duration::from_millis(10);
    const TEST_RECV_TIMEOUT: Duration = Duration::from_secs(2);

    struct RegisteredAp {
        shared_keys: Arc<SharedKeyStore>,
        client: ApClient,
        to_ap: mpsc::UnboundedSender<bytes::Bytes>,
        rx: mpsc::UnboundedReceiver<ApDownlinkFrame>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl RegisteredAp {
        async fn stop(self) {
            self.handle.abort();
            let _ = self.handle.await;
        }
    }

    async fn start_registered_ap(id: ApId, channel: u8, sta: Option<MacAddr>) -> RegisteredAp {
        let shared_keys = Arc::new(SharedKeyStore::new());
        let mut actor = ApActor::new(Arc::clone(&shared_keys));
        let config = ApConfig { bssid: SHARED_BSSID, channel, ..ApConfig::default() };
        if id == DEFAULT_AP_ID {
            actor.default_ap_config = Some(config.clone());
        }
        let mut ap = ApState::new(id, config);
        if let Some(mac) = sta {
            ap.associations.insert(mac);
        }
        actor.aps.insert(id, ap);
        let (runner, client) = crate::new();
        let handle = tokio::spawn(runner.run(actor));
        let (to_ap, to_ap_rx) = mpsc::unbounded_channel();
        let (downlink_tx, rx) = mpsc::unbounded_channel();
        client
            .register(
                Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(to_ap_rx)),
                downlink_tx,
                Arc::clone(&shared_keys),
                TEST_BEACON_INTERVAL,
            )
            .await
            .unwrap();
        RegisteredAp { shared_keys, client, to_ap, rx, handle }
    }

    fn take_single_deauth(rx: &mut mpsc::UnboundedReceiver<ApDownlinkFrame>) -> ApDownlinkFrame {
        let mut deauths = Vec::new();
        while let Ok(downlink) = rx.try_recv() {
            let frame = Ieee80211::decode(&downlink.frame).expect("valid 802.11 frame");
            if frame.is_mgmt() && frame.stype() == management_subtype::DEAUTHENTICATION {
                deauths.push(downlink);
            }
        }
        let [deauth] = deauths.try_into().expect("expected 1 deauth frame");
        deauth
    }

    async fn recv_first(
        rx: &mut mpsc::UnboundedReceiver<ApDownlinkFrame>,
        pred: fn(&ApDownlinkFrame) -> bool,
    ) -> ApDownlinkFrame {
        tokio::time::timeout(TEST_RECV_TIMEOUT, async {
            loop {
                let item = rx.recv().await.expect("downlink channel closed");
                if pred(&item) {
                    break item;
                }
            }
        })
        .await
        .expect("timed out waiting for downlink frame")
    }

    fn is_mgmt_subtype(downlink: &ApDownlinkFrame, stype: u8) -> bool {
        Ieee80211::decode(&downlink.frame).is_ok_and(|f| f.is_mgmt() && f.stype() == stype)
    }

    fn build_probe_req(da: MacAddr, sa: MacAddr) -> bytes::Bytes {
        let mut raw = MacHeader3Addr::new(
            FrameControl::new(FC_PROBE_REQ),
            0,
            da,
            sa,
            da,
            SequenceControl::new(0),
        )
        .as_bytes()
        .to_vec();
        write_ie(&mut raw, tags::SSID, &[]).unwrap();
        bytes::Bytes::from(raw)
    }

    #[tokio::test]
    async fn test_delete_deauth_carries_ap_freq_and_clears_key_store() {
        let mut ap = start_registered_ap(SURVIVOR_AP_ID, CH_11, Some(TEST_STA)).await;
        ap.client.destroy_ap(SURVIVOR_AP_ID.0).await.unwrap();

        assert_eq!(ap.shared_keys.get_bssid_freq(&SHARED_BSSID), None);
        assert_eq!(take_single_deauth(&mut ap.rx).freq_mhz, Some(FREQ_2462));
        ap.stop().await;
    }

    #[tokio::test]
    async fn test_channel_update_preserves_queued_deauth_freq() {
        let mut ap = start_registered_ap(SURVIVOR_AP_ID, CH_11, Some(TEST_STA)).await;
        ap.client.disconnect(SURVIVOR_AP_ID.0, TEST_STA.to_string()).await.unwrap();
        ap.client.update_ap_config(SURVIVOR_AP_ID.0, None, Some(CH_36), None, None).await.unwrap();

        assert_eq!(ap.shared_keys.get_bssid_freq(&SHARED_BSSID), Some(FREQ_5180));
        assert_eq!(take_single_deauth(&mut ap.rx).freq_mhz, Some(FREQ_2462));
        ap.stop().await;
    }

    #[tokio::test]
    async fn test_combined_channel_update_and_force_disconnect_uses_prior_freq() {
        let mut ap = start_registered_ap(SURVIVOR_AP_ID, CH_11, Some(TEST_STA)).await;
        ap.client
            .update_ap_config(
                SURVIVOR_AP_ID.0,
                None,
                Some(CH_36),
                Some(vec![TEST_STA.to_string()]),
                None,
            )
            .await
            .unwrap();

        assert_eq!(ap.shared_keys.get_bssid_freq(&SHARED_BSSID), Some(FREQ_5180));
        assert_eq!(take_single_deauth(&mut ap.rx).freq_mhz, Some(FREQ_2462));
        ap.stop().await;
    }

    #[tokio::test]
    async fn test_reset_after_default_ap_channel_update_preserves_queued_deauth_freq() {
        let mut ap = start_registered_ap(DEFAULT_AP_ID, CH_1, Some(TEST_STA)).await;
        ap.client.update_ap_config(DEFAULT_AP_ID.0, None, Some(CH_36), None, None).await.unwrap();
        ap.client.disconnect(DEFAULT_AP_ID.0, TEST_STA.to_string()).await.unwrap();
        ap.client.reset().await.unwrap();

        assert_eq!(ap.shared_keys.get_bssid_freq(&SHARED_BSSID), Some(FREQ_2412));
        assert_eq!(take_single_deauth(&mut ap.rx).freq_mhz, Some(FREQ_5180));
        ap.stop().await;
    }

    #[tokio::test]
    async fn test_delayed_frame_preserves_freq_after_channel_update() {
        let shared_keys = Arc::new(SharedKeyStore::new());
        let mut actor = ApActor::new(Arc::clone(&shared_keys));
        let config = ApConfig { bssid: SHARED_BSSID, channel: CH_11, ..ApConfig::default() };
        let mut state = ApState::new(SURVIVOR_AP_ID, config);
        state.delayed_frames.push_back((
            Instant::now(),
            ApDownlinkFrame::from_channel(bytes::Bytes::from_static(b"m1"), CH_11),
        ));
        actor.aps.insert(SURVIVOR_AP_ID, state);
        let (runner, client) = crate::new();
        let handle = tokio::spawn(runner.run(actor));
        client.update_ap_config(SURVIVOR_AP_ID.0, None, Some(CH_36), None, None).await.unwrap();
        let (downlink_tx, mut rx) = mpsc::unbounded_channel();
        client
            .register(
                Box::pin(tokio_stream::pending()),
                downlink_tx,
                Arc::clone(&shared_keys),
                TEST_FAST_BEACON_INTERVAL,
            )
            .await
            .unwrap();

        let delayed = recv_first(&mut rx, |item| item.frame.as_ref() == b"m1").await;
        assert_eq!(delayed.freq_mhz, Some(FREQ_2462));
        handle.abort();
        let _ = handle.await;
    }

    #[tokio::test]
    async fn test_beacon_carries_ap_channel_freq() {
        let mut ap = start_registered_ap(SURVIVOR_AP_ID, CH_36, None).await;
        let beacon =
            recv_first(&mut ap.rx, |item| is_mgmt_subtype(item, management_subtype::BEACON)).await;
        assert_eq!(beacon.freq_mhz, Some(FREQ_5180));
        ap.stop().await;
    }

    #[tokio::test]
    async fn test_broadcast_probe_response_carries_ap_channel_freq() {
        let mut ap = start_registered_ap(SURVIVOR_AP_ID, CH_36, None).await;
        ap.to_ap.send(build_probe_req(MacAddr::BROADCAST, TEST_STA)).unwrap();

        let resp = recv_first(&mut ap.rx, |item| {
            is_mgmt_subtype(item, management_subtype::PROBE_RESPONSE)
        })
        .await;
        assert_eq!(resp.freq_mhz, Some(FREQ_5180));
        ap.stop().await;
    }

    #[tokio::test]
    async fn test_unicast_probe_response_carries_ap_channel_freq() {
        let mut ap = start_registered_ap(SURVIVOR_AP_ID, CH_36, None).await;
        ap.to_ap.send(build_probe_req(SHARED_BSSID, OTHER_STA)).unwrap();

        let resp = recv_first(&mut ap.rx, |item| {
            is_mgmt_subtype(item, management_subtype::PROBE_RESPONSE)
        })
        .await;
        assert_eq!(resp.freq_mhz, Some(FREQ_5180));
        ap.stop().await;
    }
}
