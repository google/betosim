# Copyright 2023-2026 The Android Open Source Project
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
#
# Common Bazel commands for this package:
#
# Build the binary:
#   bazel build //src/daemon:netsimd
#
# Run the binary:
#   bazel run //src/daemon:netsimd
#
# Run the tests:
#   bazel test //src/daemon:tests

load(
    "//src:defs.bzl",
    "netsim_rust_binary",
    "netsim_rust_library",
    "stripped_binaries",
)

package(default_visibility = ["//visibility:public"])

DAEMON_SRCS = [
    "src/args.rs",
    "src/avd_config.rs",
    "src/casimir_rf.rs",
    "src/cuttlefish.rs",
    "src/err.rs",
    "src/ini_file.rs",
    "src/lib.rs",
    "src/logger.rs",
    "src/netsimd.rs",
    "src/platform/cuttlefish.rs",
    "src/platform/mod.rs",
    "src/platform/standard.rs",
    "src/test_beacons.rs",
    "src/version.rs",
]

netsim_rust_library(
    name = "daemon-lib",
    srcs = DAEMON_SRCS,
    crate_features = select({
        "//:cuttlefish_enabled": ["cuttlefish"],
        "//conditions:default": [],
    }),
    crate_name = "daemon",
    edition = "2024",
    proc_macro_deps = [],
    rustc_env = {
        "NETSIM_VERSION_SUFFIX": "{STABLE_NETSIM_VERSION_SUFFIX}",
    },
    select_deps = select({
        "@bazel_tools//src/conditions:windows": ["@winapi-util"],
        "//conditions:default": [],
    }) + select({
        "//:cuttlefish_enabled": [
            "//src/rootcanal-server",
            "@bytes",
            "@tokio-util",
        ],
        "//conditions:default": [],
    }),
    select_test_deps = select({
        "//:cuttlefish_enabled": [],
        "//conditions:default": ["@bytes"],
    }) + select({
        "//:cuttlefish_linux": ["@command-fds"],
        "//:cuttlefish_macos": ["@command-fds"],
        "//conditions:default": [],
    }),
    select_testing_deps = select({
        "@bazel_tools//src/conditions:windows": ["@winapi-util"],
        "//conditions:default": [],
    }) + select({
        "//:cuttlefish_enabled": [
            "//src/rootcanal-server:testing",
            "@bytes",
            "@tokio-util",
        ],
        "//conditions:default": [],
    }),
    stamp = 1,
    test_deps = [
        "//proto",
        "@rand",
        "@regex",
        "@tempfile",
    ],
    deps = [
        "//src/ap-actor",
        "//src/bluetooth-actor",
        "//src/capture-actor",
        "//src/cell-actor",
        "//src/common",
        "//src/device-actor",
        "//src/device-api",
        "//src/ethernet-actor",
        "//src/grpc-server",
        "//src/hci-server",
        "//src/link-actor",
        "//src/link-api",
        "//src/model",
        "//src/nfc-actor",
        "//src/packet-stream",
        "//src/rest-api",
        "//src/secret",
        "//src/slirp-actor",
        "//src/uwb-actor",
        "//src/websocket-server",
        "//src/wifi-actor",
        "@clap",
        "@futures",
        "@grpcio",
        "@serde",
        "@serde_json",
        "@tokio",
        "@tracing",
    ],
)

netsim_rust_binary(
    name = "netsimd",
    srcs = ["src/main.rs"],
    crate_features = select({
        "//:cuttlefish_enabled": ["cuttlefish"],
        "//conditions:default": [],
    }),
    edition = "2024",
    rustc_flags = [
        "-C",
        "link-arg=-lc",
        "-Cforce-frame-pointers=yes",
    ],
    select_deps = select({
        "//:cuttlefish_linux": ["@command-fds"],
        "//:cuttlefish_macos": ["@command-fds"],
        "//conditions:default": [],
    }),
    tags = ["no-sandbox"],
    deps = [
        ":daemon-lib",
    ],
)

stripped_binaries(
    name = "netsimd_stripped",
    srcs = [":netsimd"],
)
