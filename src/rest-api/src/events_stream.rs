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

//! Live `DeviceActor` cached state snapshot stream over `GET /v1/events`.

use std::{str::FromStr, time::Duration};

use bytes::Bytes;
use common::util::websocket::forward_text;
use device_actor::DeviceClient;
use http_body_util::Full;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use netsim_model::{ChipKind, Device};
use tokio::{sync::mpsc, task::JoinSet, time::timeout};
use tracing::{debug, info};

use crate::{
    capture_stream::{Handshake, switching_protocols},
    server::{client_error_status, error_response},
};

const EVENTS_CHANNEL_CAPACITY: usize = 1;
// Matches the local REST client request timeout so stalled actors fail fast.
const ACTOR_RPC_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct EventFilter {
    device_id: Option<u32>,
    chip_kind: Option<ChipKind>,
}

impl EventFilter {
    fn parse_query(query: Option<&str>) -> Result<Self, String> {
        let mut filter = Self::default();
        for (key, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
            match key.as_ref() {
                "device_id" if filter.device_id.is_some() => {
                    return Err("Duplicate query parameter: device_id".into());
                }
                "device_id" => {
                    filter.device_id = Some(
                        value.parse().map_err(|e| format!("Invalid device_id ({value}): {e}"))?,
                    );
                }
                "chip_kind" if filter.chip_kind.is_some() => {
                    return Err("Duplicate query parameter: chip_kind".into());
                }
                "chip_kind" => {
                    let kind = ChipKind::from_str(&value)
                        .map_err(|e| format!("Invalid chip_kind ({value}): {e}"))?;
                    if kind == ChipKind::UNSPECIFIED {
                        return Err("Invalid chip_kind: UNSPECIFIED".to_string());
                    }
                    filter.chip_kind = Some(kind);
                }
                other => return Err(format!("Unknown query parameter: {other}")),
            }
        }
        Ok(filter)
    }

    fn matches(self, device: &Device) -> bool {
        self.device_id.is_none_or(|id| device.id == id)
            && self.chip_kind.is_none_or(|kind| device.chips.iter().any(|c| c.kind == kind))
    }
}

fn serialize_snapshot(mut devices: Vec<Device>, filter: EventFilter) -> Option<String> {
    devices.retain(|d| filter.matches(d));
    devices.sort_by_key(|d| d.id);
    serde_json::to_string(&crate::ListDeviceResponse::from(devices))
        .inspect_err(|error| debug!(%error, "Failed to serialize events snapshot"))
        .ok()
}

async fn produce_events(
    device_client: DeviceClient,
    mut event_rx: tokio::sync::watch::Receiver<std::time::SystemTime>,
    filter: EventFilter,
    msg_tx: mpsc::Sender<String>,
    rpc_timeout: Duration,
) {
    let mut last_json: Option<String> = None;
    loop {
        let Ok(permit) = msg_tx.reserve().await else {
            break;
        };
        let _ = event_rx.borrow_and_update();
        let devices = match timeout(rpc_timeout, device_client.list()).await {
            Ok(Ok(devices)) => devices,
            Ok(Err(error)) => {
                debug!(%error, "Events stream exiting after device list error");
                break;
            }
            Err(_elapsed) => {
                debug!("Events stream exiting after device list timeout");
                break;
            }
        };
        let Some(json) = serialize_snapshot(devices, filter) else {
            break;
        };
        if last_json.as_deref() == Some(json.as_str()) {
            // Release the capacity-1 slot before awaiting `event_rx.changed()`.
            drop(permit);
        } else {
            permit.send(json.clone());
            last_json = Some(json);
        }
        if event_rx.changed().await.is_err() {
            break;
        }
    }
}

/// Handles `GET /v1/events` upgrade, query filters, and snapshot streaming.
pub async fn upgrade(
    device_client: &DeviceClient,
    mut req: Request<hyper::body::Incoming>,
) -> Response<Full<Bytes>> {
    let resp = match switching_protocols(req.headers()) {
        Handshake::Upgrade(resp) => resp,
        Handshake::Reject(resp) => return resp,
    };
    let filter = match EventFilter::parse_query(req.uri().query()) {
        Ok(filter) => filter,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, &msg),
    };
    // Subscribe before answering 101 so shutting-down or stalled actors return an HTTP error.
    let event_rx = match timeout(ACTOR_RPC_TIMEOUT, device_client.subscribe_events()).await {
        Ok(Ok(rx)) => rx,
        Ok(Err(err)) => return error_response(client_error_status(&err), &err.to_string()),
        Err(_) => return error_response(StatusCode::GATEWAY_TIMEOUT, "Subscribe events timed out"),
    };
    let client = device_client.clone();
    let on_upgrade = hyper::upgrade::on(&mut req);
    tokio::spawn(async move {
        if let Ok(upgraded) = on_upgrade.await {
            info!("Events stream opened");
            let (msg_tx, msg_rx) = mpsc::channel(EVENTS_CHANNEL_CAPACITY);
            let mut tasks = JoinSet::new();
            tasks.spawn(produce_events(client, event_rx, filter, msg_tx, ACTOR_RPC_TIMEOUT));
            forward_text(TokioIo::new(upgraded), msg_rx).await;
            info!("Events stream closed");
        }
    });
    resp
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use actor_framework::{ResourceClient, ResourceRequest};
    use device_actor::DeviceActor;
    use netsim_model::Chip;
    use tokio::sync::watch;

    use super::*;
    use crate::ListDeviceResponse;

    fn device_with_chips(id: u32, kinds: &[ChipKind]) -> Device {
        let chips =
            (0..).zip(kinds).map(|(id, &kind)| Chip { id, kind, ..Default::default() }).collect();
        Device { id, chips, ..Default::default() }
    }

    #[test]
    fn parse_query_accepts_empty_and_valid_filters() {
        for (query, device_id, chip_kind) in [
            (None, None, None),
            (Some(""), None, None),
            (Some("device_id=0"), Some(0), None),
            (Some("chip_kind=wifi"), None, Some(ChipKind::WIFI)),
            (Some("device_id=7&chip_kind=BLUETOOTH"), Some(7), Some(ChipKind::BLUETOOTH)),
        ] {
            let expected = EventFilter { device_id, chip_kind };
            assert_eq!(EventFilter::parse_query(query), Ok(expected), "{query:?}");
        }
    }

    #[test]
    fn parse_query_rejects_invalid_duplicate_and_unknown_params() {
        for bad in [
            "device_id=abc",
            "device_id=-1",
            "device_id=",
            "chip_kind=UNSPECIFIED",
            "chip_kind=bogus",
            "unknown=1",
            "device_id=1&device_id=2",
            "chip_kind=WIFI&chip_kind=UWB",
        ] {
            assert!(EventFilter::parse_query(Some(bad)).is_err(), "expected error for {bad}");
        }
    }

    #[test]
    fn event_filter_matches_at_device_level() {
        let multi_chip = device_with_chips(3, &[ChipKind::BLUETOOTH, ChipKind::WIFI]);
        let bt_only = device_with_chips(4, &[ChipKind::BLUETOOTH]);
        for (filter, exp_multi, exp_bt) in [
            (EventFilter::default(), true, true),
            (EventFilter { device_id: Some(3), chip_kind: None }, true, false),
            (EventFilter { device_id: None, chip_kind: Some(ChipKind::WIFI) }, true, false),
            (EventFilter { device_id: Some(3), chip_kind: Some(ChipKind::BLUETOOTH) }, true, false),
        ] {
            let actual = (filter.matches(&multi_chip), filter.matches(&bt_only));
            assert_eq!(actual, (exp_multi, exp_bt), "{filter:?}");
        }
    }

    #[test]
    fn serialize_snapshot_sorts_by_id_and_applies_filter() {
        let unsorted = vec![
            device_with_chips(3, &[ChipKind::WIFI]),
            device_with_chips(1, &[ChipKind::BLUETOOTH]),
            device_with_chips(2, &[ChipKind::UWB]),
        ];
        let ids_of = |f| {
            let s = serialize_snapshot(unsorted.clone(), f).unwrap();
            let r: ListDeviceResponse = serde_json::from_str(&s).unwrap();
            r.devices.into_iter().map(|d| d.id).collect::<Vec<_>>()
        };
        assert_eq!(ids_of(EventFilter::default()), vec![1, 2, 3]);
        assert_eq!(ids_of(EventFilter { device_id: Some(2), chip_kind: None }), vec![2]);
    }

    async fn reply_next_list(
        rx: &mut mpsc::Receiver<ResourceRequest<DeviceActor>>,
        d: Vec<Device>,
    ) {
        let Some(ResourceRequest::List { respond_to, .. }) =
            timeout(Duration::from_secs(2), rx.recv()).await.unwrap()
        else {
            panic!("expected ResourceRequest::List");
        };
        let _ = respond_to.send(Ok(d));
    }

    async fn recv_snapshot_names(msg_rx: &mut mpsc::Receiver<String>) -> Vec<(u32, String)> {
        let json = timeout(Duration::from_secs(2), msg_rx.recv()).await.unwrap().unwrap();
        let resp: ListDeviceResponse = serde_json::from_str(&json).unwrap();
        resp.devices.into_iter().map(|d| (d.id, d.name)).collect()
    }

    #[tokio::test]
    async fn produce_events_deduplicates_unchanged_filtered_snapshots() {
        let filter = EventFilter { device_id: Some(1), chip_kind: None };
        let (device_tx, mut device_rx) = mpsc::channel(8);
        let client = DeviceClient::new(Box::new(ResourceClient::new(device_tx)));
        let (event_tx, event_rx) = watch::channel(SystemTime::UNIX_EPOCH);
        let (msg_tx, mut msg_rx) = mpsc::channel(4);
        let producer =
            tokio::spawn(produce_events(client, event_rx, filter, msg_tx, ACTOR_RPC_TIMEOUT));
        let dev = |id, name: &str| Device { id, name: name.to_string(), ..Default::default() };
        reply_next_list(&mut device_rx, vec![dev(1, "v1"), dev(2, "a")]).await;
        assert_eq!(recv_snapshot_names(&mut msg_rx).await, vec![(1, "v1".to_string())]);
        event_tx.send_replace(SystemTime::UNIX_EPOCH + Duration::from_secs(1));
        reply_next_list(&mut device_rx, vec![dev(1, "v1"), dev(2, "b")]).await;
        event_tx.send_replace(SystemTime::UNIX_EPOCH + Duration::from_secs(2));
        reply_next_list(&mut device_rx, vec![dev(1, "v2"), dev(2, "b")]).await;
        assert_eq!(recv_snapshot_names(&mut msg_rx).await, vec![(1, "v2".to_string())]);
        drop(event_tx);
        assert!(timeout(Duration::from_secs(2), msg_rx.recv()).await.unwrap().is_none());
        assert!(producer.await.is_ok());
    }

    #[tokio::test]
    async fn produce_events_exits_on_list_timeout() {
        let (device_tx, _stalled_rx) = mpsc::channel(8);
        let client = DeviceClient::new(Box::new(ResourceClient::new(device_tx)));
        let (_event_tx, event_rx) = watch::channel(SystemTime::UNIX_EPOCH);
        let (msg_tx, mut msg_rx) = mpsc::channel(4);
        let d = Duration::from_millis(50);
        let fut = produce_events(client, event_rx, EventFilter::default(), msg_tx, d);
        let producer = tokio::spawn(fut);
        assert!(timeout(Duration::from_secs(2), msg_rx.recv()).await.unwrap().is_none());
        assert!(producer.await.is_ok());
    }
}
