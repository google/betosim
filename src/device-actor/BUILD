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
    name = "device-actor",
    srcs = glob(["src/**/*.rs"]),
    crate_features = [],
    crate_name = "device_actor",
    crate_root = "src/lib.rs",
    edition = "2024",
    proc_macro_test_deps = [
        "@async-trait",
    ],
    test_deps = [
        "//src/testing",
        "@mockall",
        "@serde_json",
        "@tempfile",
        "@tokio-stream",
    ],
    deps = [
        "//proto",
        "//src/actor-framework",
        "//src/capture-api",
        "//src/common",
        "//src/device-api",
        "//src/link-api",
        "//src/model",
        "@bytes",
        "@futures",
        "@protobuf-json-mapping",
        "@serde",
        "@thiserror",
        "@tokio",
        "@tracing",
    ],
)
