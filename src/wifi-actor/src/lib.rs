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

pub(crate) mod client;
pub mod err;
pub(crate) mod error;
pub(crate) mod gateway;
mod key_store;
pub(crate) mod lifecycle;
pub(crate) mod mdns_forwarder;
pub(crate) mod service;
pub(crate) mod slirp_gateway;
pub(crate) mod stats;
#[cfg(target_os = "linux")]
pub(crate) mod tap_gateway;
pub(crate) mod wifi_actor;

use actor_framework::ResourceActor;
pub use client::WifiClient;
pub use error::WifiError;
pub use gateway::GatewayTrait;
pub use key_store::SharedKeyStoreAdapter;
pub use lifecycle::WifiTypedStream;
pub use slirp_gateway::SlirpGateway;
pub use stats::{Clock, MockClock, SystemClock};
#[cfg(target_os = "linux")]
pub use tap_gateway::TapGateway;
pub use wifi_actor::{WifiActor, WifiReq, WifiResponse};

pub type WifiMedium = wifi::Medium<SharedKeyStoreAdapter>;

/// Creates a new WifiActor runner and client.
pub fn new() -> (ResourceActor<WifiActor>, WifiClient) {
    let (runner, client) = ResourceActor::new(32);
    (runner, WifiClient::new(client))
}
// Touch to force clippy rerun

#[cfg(test)]
pub(crate) mod test_support {
    use super::{WifiActor, WifiTypedStream};

    pub(crate) struct NoopContext;

    impl actor_framework::Context<WifiActor> for NoopContext {
        fn set_interval(&mut self, _duration: std::time::Duration) {}
        fn add_stream(&mut self, _id: netsim_model::ChipId, _stream: actor_framework::BoxStream) {}
        fn remove_stream(&mut self, _id: netsim_model::ChipId) {}
        fn add_typed_stream(
            &mut self,
            _id: usize,
            _stream: actor_framework::BoxTypedStream<WifiTypedStream>,
        ) {
        }
        fn remove_typed_stream(&mut self, _id: usize) {}
        fn spawn(
            &mut self,
            _id: netsim_model::ChipId,
            _task: futures::future::BoxFuture<'static, netsim_model::ChipId>,
        ) {
        }
        fn abort(&mut self, _id: netsim_model::ChipId) {}
        fn shutdown(&mut self) {}
        fn run_later(
            &mut self,
            _duration: std::time::Duration,
            _f: actor_framework::TimerCallback<WifiActor>,
        ) -> actor_framework::TimerKey {
            unimplemented!()
        }
        fn cancel_timer(&mut self, _key: actor_framework::TimerKey) {}
    }
}
