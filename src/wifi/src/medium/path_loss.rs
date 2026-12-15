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

const NOISE_FLOOR_DBM: i32 = -91;
const FSPL_CONSTANT_DB: f64 = 147.55;

pub(super) fn compute_fspl_rssi(tx_power_dbm: i32, distance_m: f64, freq_mhz: u32) -> i32 {
    if distance_m.is_infinite() && distance_m.is_sign_positive() {
        return -90;
    }
    let clamped_d = if distance_m.is_finite() { distance_m.max(1.0) } else { 1.0 };
    let freq = if freq_mhz == 0 { 2412 } else { freq_mhz };
    let path_loss_db =
        20.0 * clamped_d.log10() + 20.0 * (f64::from(freq) * 1e6).log10() - FSPL_CONSTANT_DB;
    (f64::from(tx_power_dbm) - path_loss_db).round().clamp(-90.0, -1.0) as i32
}

pub(super) fn snr_to_rssi(snr: i32) -> i32 {
    snr.saturating_add(NOISE_FLOOR_DBM)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compute_fspl_rssi_and_bounds() {
        for (expected, p, d, f) in [
            (-37, 10, 0.0, 5180),
            (-30, 10, 0.0, 2412),
            (-57, 10, 10.0, 5180),
            (-46, 1, 0.0, 5180),
            (-10, 30, 0.0, 2412),
            (-90, 10, 1000.0, 5180),
            (-90, 10, f64::INFINITY, 5180),
            (-1, 60, 1.0, 2412),
        ] {
            assert_eq!(compute_fspl_rssi(p, d, f), expected);
        }
        let one_m = compute_fspl_rssi(10, 1.0, 5180);
        for d in [0.2, -5.0, f64::NAN, f64::NEG_INFINITY] {
            assert_eq!(compute_fspl_rssi(10, d, 5180), one_m);
        }
        assert_eq!(compute_fspl_rssi(10, 1.0, 0), compute_fspl_rssi(10, 1.0, 2412));
    }

    #[test]
    fn test_snr_to_rssi_uses_noise_floor_without_fspl_clamp() {
        assert_eq!((snr_to_rssi(50), snr_to_rssi(0), snr_to_rssi(-10)), (-41, -91, -101));
        assert_eq!((snr_to_rssi(i32::MIN), snr_to_rssi(i32::MAX)), (i32::MIN, i32::MAX - 91));
    }
}
