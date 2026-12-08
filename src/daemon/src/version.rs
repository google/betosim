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

#![allow(clippy::empty_line_after_doc_comments)]

/// Version library.

const VERSION: &str = "1.0.36";

pub(crate) fn get_version() -> String {
    format_version(VERSION, option_env!("NETSIM_VERSION_SUFFIX"))
}

fn format_version(base: &str, suffix: Option<&str>) -> String {
    let suffix = suffix.filter(|s| !(s.starts_with('{') && s.ends_with('}'))).unwrap_or_default();
    format!("{base}{suffix}")
}

pub(crate) fn strip_version_suffix(version: &str) -> &str {
    version.split_once('+').map_or(version, |(v, _)| v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_version_suffix() {
        assert_eq!(strip_version_suffix("1.0.26+15953120"), "1.0.26");
        assert_eq!(strip_version_suffix("1.0.26-dev+34fa5eff"), "1.0.26-dev");
    }

    #[test]
    fn test_format_version_ignores_unexpanded_stamp_placeholder() {
        assert_eq!(format_version("1.0.35", Some("{STABLE_NETSIM_VERSION_SUFFIX}")), "1.0.35");
    }

    #[test]
    fn test_format_version_without_suffix() {
        assert_eq!(format_version("1.0.35", None), "1.0.35");
    }

    #[test]
    fn test_format_version_appends_stamped_suffix() {
        assert_eq!(format_version("1.0.35", Some("+15953120")), "1.0.35+15953120");
    }
}
