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

//! Ranging library for Bluetooth RSSI calculation.

/// 2.4 GHz free-space path loss at 1 m (`20 * log10(2.44e9) - 147.55` ~= 40.20 dB).
const PATH_LOSS_AT_1M: f32 = 40.20;
const MIN_DISTANCE_M: f32 = 0.01;
const RSSI_MIN_DBM: f32 = -120.0;
const RSSI_MAX_DBM: f32 = 20.0;
const FSPL_MULTIPLIER: f32 = 20.0;

/// Convert distance to RSSI using the 2.4 GHz free-space path loss equation
/// (`tx_power - (40.20 + 20 * log10(max(distance, 0.01)))`), clamped to `-120..=20` dBm.
///
/// # Parameters
///
/// * `tx_power`: transmitted power in dBm.
/// * `distance`: distance in meters.
///
/// # Returns
///
/// The RSSI that would be measured at that distance, in the range `-120..=20` dBm
/// (`-120` dBm when `distance` is non-finite).
pub(crate) fn distance_to_rssi(tx_power: i8, distance: f32) -> i8 {
    if !distance.is_finite() {
        return RSSI_MIN_DBM as i8;
    }
    let path_loss = PATH_LOSS_AT_1M + FSPL_MULTIPLIER * distance.max(MIN_DISTANCE_M).log10();
    (f32::from(tx_power) - path_loss).round().clamp(RSSI_MIN_DBM, RSSI_MAX_DBM) as i8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rssi_at_0m_and_negative_distance() {
        assert_eq!(distance_to_rssi(0, 0.0), 0);
        assert_eq!(distance_to_rssi(0, -1.0), 0);
        assert_eq!(distance_to_rssi(1, 0.0), 1);
        assert_eq!(distance_to_rssi(-50, 0.0), -50);
        assert_eq!(distance_to_rssi(-50, -1.0), -50);
    }

    #[test]
    fn rssi_at_1m() {
        assert_eq!(distance_to_rssi(0, 1.0), -40);
        assert_eq!(distance_to_rssi(1, 1.0), -39);
        assert_eq!(distance_to_rssi(-7, 1.0), -47);
        assert_eq!(distance_to_rssi(-15, 1.0), -55);
        assert_eq!(distance_to_rssi(-21, 1.0), -61);
    }

    #[test]
    fn rssi_across_submeter_and_decameter_distances() {
        assert_eq!(distance_to_rssi(0, 0.01), 0);
        assert_eq!(distance_to_rssi(0, 0.1), -20);
        assert_eq!(distance_to_rssi(0, 10.0), -60);
        assert_eq!(distance_to_rssi(1, 10.0), -59);
    }

    #[test]
    fn rssi_clamping_and_non_finite_distance() {
        assert_eq!(distance_to_rssi(-120, 0.0), -120);
        assert_eq!(distance_to_rssi(-120, 1000.0), -120);
        assert_eq!(distance_to_rssi(20, 0.0), 20);
        assert_eq!(distance_to_rssi(30, 0.0), 20);
        assert_eq!(distance_to_rssi(0, f32::NAN), -120);
        assert_eq!(distance_to_rssi(0, f32::INFINITY), -120);
        assert_eq!(distance_to_rssi(0, f32::NEG_INFINITY), -120);
    }
}
