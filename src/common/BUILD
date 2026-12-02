# Copyright 2025 The Android Open Source Project
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

load("//src:defs.bzl", "netsim_rust_library")

package(default_visibility = ["//visibility:public"])

netsim_rust_library(
    name = "common",
    srcs = glob(["src/**/*.rs"]),
    crate_features = select({
        "//:cuttlefish_enabled": ["cuttlefish"],
        "//conditions:default": [],
    }),
    crate_name = "common",
    edition = "2024",
    pedantic_clippy = True,
    select_deps = select({
        "@platforms//os:linux": [
            "@nix",
        ],
        "@platforms//os:macos": [
            "@nix",
        ],
        "//conditions:default": [],
    }),
    test_deps = [
        "@rand",
        "@regex",
        "@tempfile",
    ],
    deps = [
        "@base64",
        "@bytes",
        "@chrono",
        "@libc",
        "@protobuf-json-mapping",
        "@ring",
        "@socket2",
        "@thiserror",
        "@tokio",
        "@tracing",
        "@tracing-log",
        "@tracing-subscriber",
        "@zip",
    ],
)
