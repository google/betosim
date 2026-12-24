# Copyright 2026 The Android Open Source Project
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
    name = "slirp-actor",
    srcs = glob(["src/**/*.rs"]),
    compile_data = glob(["tests/pkt/*.pkt"]),
    crate_features = select({
        "//:no_libslirp": ["cuttlefish"],
        "//conditions:default": [],
    }),
    crate_name = "slirp_actor",
    edition = "2024",
    select_deps = select({
        "//:no_libslirp": [],
        "//conditions:default": [
            "//src/libslirp-rs",
        ],
    }) + select({
        "@platforms//os:linux": [
            "@libc",
            "@nix",
        ],
        "@platforms//os:macos": [
            "@parking_lot",
        ],
        "@bazel_tools//src/conditions:windows": [
            "@windows-sys",
        ],
        "//conditions:default": [],
    }),
    select_testing_deps = select({
        "//:no_libslirp": [],
        "//conditions:default": [
            "//src/libslirp-rs:testing",
        ],
    }) + select({
        "@platforms//os:linux": [
            "@libc",
            "@nix",
        ],
        "@platforms//os:macos": [
            "@parking_lot",
        ],
        "@bazel_tools//src/conditions:windows": [
            "@windows-sys",
        ],
        "//conditions:default": [],
    }),
    test_deps = [
        "//src/testing",
        "@zerocopy",
    ],
    deps = [
        "//src/actor-framework",
        "//src/http-proxy",
        "//src/model",
        "//src/packets",
        "//src/secret",
        "//src/slirp",
        "//src/slirp/host:slirp-host",
        "@bytes",
        "@futures",
        "@socket2",
        "@thiserror",
        "@tokio",
        "@tokio-stream",
        "@tracing",
    ],
)
