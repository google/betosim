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

load("@bazel_skylib//lib:selects.bzl", "selects")
load("@bazel_skylib//rules:common_settings.bzl", "bool_flag")
load("@rules_cc//cc:defs.bzl", "cc_library")
load("@rules_license//rules:license.bzl", "license")
load("@rules_python//python:defs.bzl", "py_test")
load("//src:defs.bzl", "cuttlefish_binary", "stripped_binaries")

package(
    default_applicable_licenses = [":license"],
)

license(
    name = "license",
    package_name = "netsim",
    copyright_notice = "Copyright 2025 The Android Open Source Project",
    license_kinds = ["@rules_license//licenses/spdx:Apache-2.0"],
    license_text = "LICENSE",
    package_url = "https://android.googlesource.com/platform/tools/netsim/",
    visibility = ["//visibility:public"],
)

exports_files(["LICENSE"])

cc_library(
    name = "netsimd_cc_proto",
    visibility = ["//visibility:public"],
    deps = ["//proto:netsim_cc_proto"],
)

cc_library(
    name = "netsimd_cc_grpc",
    visibility = ["//visibility:public"],
    deps = ["//proto:netsim_cc_grpc"],
)

# PDL generated files
genrule(
    name = "netsim_link_layer_packets_rust_gen",
    srcs = ["@rootcanal//:packets/link_layer_packets.pdl"],
    outs = ["link_layer_packets.rs"],
    cmd = "$(execpath @pdl-compiler//:pdlc) --output-format rust $(SRCS) > $(OUTS)",
    tools = ["@pdl-compiler//:pdlc"],
    visibility = [
        "//src/packets:__pkg__",
    ],
)

alias(
    name = "netsim_stripped",
    actual = "//src/cli:netsim_stripped",
    visibility = ["//visibility:public"],
)

config_setting(
    name = "standalone",
    values = {"define": "standalone=true"},
    visibility = ["//visibility:public"],
)

bool_flag(
    name = "cuttlefish",
    build_setting_default = False,
    visibility = ["//visibility:public"],
)

config_setting(
    name = "cuttlefish_enabled",
    flag_values = {":cuttlefish": "True"},
    visibility = ["//visibility:public"],
)

selects.config_setting_group(
    name = "no_libslirp",
    match_any = [
        ":standalone",
        ":cuttlefish_enabled",
    ],
    visibility = ["//visibility:public"],
)

# Native config_setting (implicitly manual) so //:all on non-Linux hosts does
# not alias @platforms//os:linux (opt-noconfig) and clear bazel-bin.
config_setting(
    name = "cuttlefish_linux",
    constraint_values = ["@platforms//os:linux"],
    flag_values = {":cuttlefish": "True"},
    visibility = ["//visibility:public"],
)

config_setting(
    name = "cuttlefish_macos",
    constraint_values = ["@platforms//os:macos"],
    flag_values = {":cuttlefish": "True"},
    visibility = ["//visibility:public"],
)

alias(
    name = "netsim",
    actual = "//src/cli:netsim",
    visibility = ["//visibility:public"],
)

alias(
    name = "netsimd_stripped",
    actual = "//src/daemon:netsimd_stripped",
)

alias(
    name = "netsimd",
    actual = "//src/daemon:netsimd",
)

alias(
    name = "proto_clippy",
    actual = "//proto:proto_clippy",
)

cuttlefish_binary(
    name = "netsim_cuttlefish",
    src = "//src/cli:netsim",
    target_compatible_with = ["@platforms//os:linux"],
    visibility = ["//visibility:public"],
)

stripped_binaries(
    name = "netsim_cuttlefish_stripped",
    srcs = [":netsim_cuttlefish"],
    target_compatible_with = ["@platforms//os:linux"],
    visibility = ["//visibility:public"],
)

cuttlefish_binary(
    name = "netsimd_cuttlefish",
    src = "//src/daemon:netsimd",
    target_compatible_with = select({
        "@platforms//os:linux": [],
        "@platforms//os:macos": [],
        "//conditions:default": ["@platforms//:incompatible"],
    }),
    visibility = ["//visibility:public"],
)

stripped_binaries(
    name = "netsimd_cuttlefish_stripped",
    srcs = [":netsimd_cuttlefish"],
    target_compatible_with = select({
        "@platforms//os:linux": [],
        "@platforms//os:macos": [],
        "//conditions:default": ["@platforms//:incompatible"],
    }),
    visibility = ["//visibility:public"],
)

platform(
    name = "windows_x64_clang_cl",
    constraint_values = [
        "@platforms//os:windows",
        "@platforms//cpu:x86_64",
        "@rules_cc//cc/private/toolchain:clang-cl",
    ],
    visibility = ["//visibility:public"],
)

platform(
    name = "windows_arm64_clang_cl",
    constraint_values = [
        "@platforms//os:windows",
        "@platforms//cpu:aarch64",
        "@rules_cc//cc/private/toolchain:clang-cl",
    ],
    visibility = ["//visibility:public"],
)

py_test(
    name = "compile_install_task_test",
    srcs = [
        "scripts/tasks/compile_install_task.py",
        "scripts/tasks/compile_install_task_test.py",
        "scripts/tasks/task.py",
        "scripts/tasks/zip_artifact_task.py",
        "scripts/tasks/zip_artifact_task_test.py",
        "scripts/time_formatter.py",
        "scripts/utils.py",
    ],
    data = ["//proto:netsim_proto_srcs"],
    imports = ["scripts"],
    main = "scripts/tasks/compile_install_task_test.py",
)

py_test(
    name = "credential_helper_test",
    srcs = ["scripts/credential_helper_test.py"],
    data = [
        "scripts/credential_helper.cmd",
        "scripts/credential_helper.sh",
    ],
    main = "scripts/credential_helper_test.py",
)

py_test(
    name = "format_code_test",
    srcs = ["scripts/format_code_test.py"],
    data = [
        "scripts/format_code.sh",
        "scripts/rustfmt_resolve.sh",
    ],
    main = "scripts/format_code_test.py",
)

# Manual so android-crates-io drift never blocks CI; a weekday monitor runs
# scripts/crates_sync_test.py and alerts on _CRATES drift (b/593587695).
py_test(
    name = "crates_sync_test",
    srcs = [
        "scripts/crates_sync.py",
        "scripts/crates_sync_test.py",
    ],
    data = ["//cargo:local_rust_crates.bzl"],
    env_inherit = ["ANDROID_CRATES_IO_DIR"],
    imports = ["scripts"],
    local = True,
    main = "scripts/crates_sync_test.py",
    tags = [
        "external",
        "manual",
    ],
    target_compatible_with = select({
        ":standalone": ["@platforms//:incompatible"],
        "//conditions:default": [],
    }),
)

py_test(
    name = "crates_sync_unit_test",
    srcs = [
        "scripts/crates_sync.py",
        "scripts/crates_sync_unit_test.py",
    ],
    imports = ["scripts"],
    main = "scripts/crates_sync_unit_test.py",
)

py_test(
    name = "test_task_test",
    srcs = [
        "scripts/tasks/task.py",
        "scripts/tasks/test_task.py",
        "scripts/tasks/test_task_test.py",
        "scripts/time_formatter.py",
        "scripts/utils.py",
    ],
    imports = ["scripts"],
    main = "scripts/tasks/test_task_test.py",
)

py_test(
    name = "task_test",
    srcs = [
        "scripts/environment.py",
        "scripts/tasks/install_emulator_task.py",
        "scripts/tasks/run_pytest_task.py",
        "scripts/tasks/task.py",
        "scripts/tasks/task_test.py",
        "scripts/time_formatter.py",
        "scripts/utils.py",
    ],
    imports = ["scripts"],
    main = "scripts/tasks/task_test.py",
)

py_test(
    name = "utils_and_environment_test",
    srcs = [
        "scripts/environment.py",
        "scripts/time_formatter.py",
        "scripts/utils.py",
        "scripts/utils_and_environment_test.py",
    ],
    imports = ["scripts"],
    main = "scripts/utils_and_environment_test.py",
)

py_test(
    name = "wifi_rx_bench_test",
    srcs = [
        "scripts/time_formatter.py",
        "scripts/utils.py",
        "scripts/wifi_rx_bench.py",
        "scripts/wifi_rx_bench_test.py",
    ],
    imports = ["scripts"],
    main = "scripts/wifi_rx_bench_test.py",
)

py_test(
    name = "run_lsan_tests_test",
    srcs = [
        "scripts/run_lsan_tests.py",
        "scripts/run_lsan_tests_test.py",
    ],
    imports = ["scripts"],
    main = "scripts/run_lsan_tests_test.py",
    target_compatible_with = ["@platforms//os:linux"],
)
