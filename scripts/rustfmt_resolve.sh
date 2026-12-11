#!/usr/bin/env bash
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
#
# Resolves rustfmt from full AOSP prebuilts/rust-toolchain when present, else
# Bazel's pinned @rules_rust rustfmt wrapper, falling back to rustfmt on PATH.

resolve_rustfmt() {
  local repo_root="$1"
  local os_name="$2"
  local -a prebuilt_candidates=()
  local rustfmt_path=""

  RUSTFMT="rustfmt"
  if [[ "$os_name" == "linux" ]]; then
    case "$(uname -m)" in
      aarch64|arm64)
        prebuilt_candidates=("$repo_root/prebuilts/rust-toolchain/linux-arm64/stable/rustfmt")
        ;;
      *)
        prebuilt_candidates=("$repo_root/prebuilts/rust-toolchain/linux-x86/stable/rustfmt")
        ;;
    esac
  else
    prebuilt_candidates=(
      "$repo_root/prebuilts/rust-toolchain/$os_name-x86/stable/rustfmt"
      "$repo_root/prebuilts/rust-toolchain/$os_name/stable/rustfmt"
    )
  fi

  for rustfmt_path in "${prebuilt_candidates[@]}"; do
    if [[ -f "$rustfmt_path" && -x "$rustfmt_path" ]]; then
      RUSTFMT="$rustfmt_path"
      return 0
    fi
  done

  local bazel_bin=""
  local -a bazel_flags=()
  if [[ -d "$repo_root/build/bazel/registry" ]]; then
    local in_tree_bazel="$repo_root/prebuilts/bazel/$os_name-x86_64/bazel"
    if [[ -f "$in_tree_bazel" && -x "$in_tree_bazel" ]]; then
      bazel_bin="$in_tree_bazel"
    fi
  else
    bazel_bin="$(command -v bazel || command -v bazelisk || true)"
    bazel_flags=(--config=standalone)
  fi

  if [[ -z "$bazel_bin" ]]; then
    echo "Warning: Bazel not found, falling back to rustfmt on PATH." >&2
    return 0
  fi

  local rustfmt_target="@rules_rust//tools/upstream_wrapper:rustfmt"
  if "$bazel_bin" build --experimental_convenience_symlinks=ignore "${bazel_flags[@]}" "$rustfmt_target" 1>&2; then
    local exec_root=""
    local wrapper_rel=""
    exec_root="$("$bazel_bin" info "${bazel_flags[@]}" execution_root 2>/dev/null | head -n 1 || true)"
    wrapper_rel="$(
      "$bazel_bin" cquery --output=files "${bazel_flags[@]}" "$rustfmt_target" 2>/dev/null \
        | head -n 1 || true
    )"
    if [[ -n "$exec_root" && -n "$wrapper_rel" && -f "$exec_root/$wrapper_rel" && -x "$exec_root/$wrapper_rel" ]]; then
      RUSTFMT="$exec_root/$wrapper_rel"
      return 0
    fi
  fi
  echo "Warning: Could not resolve $rustfmt_target, falling back to rustfmt on PATH." >&2
}
