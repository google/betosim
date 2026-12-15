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

use std::error::Error as StdError;

use netsim_model::ChipError;
use thiserror::Error;

use crate::core_error;

type BoxError = Box<dyn StdError + Send + Sync>;

#[derive(Error, Debug)]
pub enum WifiError {
    #[error(transparent)]
    Core(#[from] core_error::WifiError),
    #[error("Chip error: {0}")]
    Chip(#[from] ChipError),
}

impl WifiError {
    pub fn hostapd(err: impl Into<BoxError>) -> Self {
        Self::Core(core_error::WifiError::Hostapd(err.into()))
    }

    pub fn network(err: impl Into<BoxError>) -> Self {
        Self::Core(core_error::WifiError::Network(err.into()))
    }

    pub fn frame(err: impl Into<BoxError>) -> Self {
        Self::Core(core_error::WifiError::Frame(err.into()))
    }

    pub fn transmission(err: impl Into<BoxError>) -> Self {
        Self::Core(core_error::WifiError::Transmission(err.into()))
    }

    pub fn internal(err: impl Into<BoxError>) -> Self {
        Self::Core(core_error::WifiError::Internal(err.into()))
    }
}
