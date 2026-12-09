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

"""Compares _CRATES in cargo/local_rust_crates.bzl with android-crates-io."""

import ast
import json
import os
from pathlib import Path
import re

try:
  import tomllib
except (
    ModuleNotFoundError
):  # Python < 3.11 (e.g. AOSP prebuilts 3.10, macOS 3.9)
  tomllib = None

_ALLOWLIST = frozenset({"getrandom_v0_2"})


def _parse_local_rust_crates(lrc_path: Path):
  """Extracts _CRATES and _CRATE_NAMES dicts from local_rust_crates.bzl."""
  tree = ast.parse(lrc_path.read_text(encoding="utf-8"), filename=str(lrc_path))
  crates = None
  crate_names = {}
  for node in tree.body:
    if isinstance(node, ast.Assign) and len(node.targets) == 1:
      target = node.targets[0]
      if isinstance(target, ast.Name):
        if target.id == "_CRATES":
          crates = ast.literal_eval(node.value)
        elif target.id == "_CRATE_NAMES":
          crate_names = ast.literal_eval(node.value)
  if not isinstance(crates, dict) or not crates:
    raise ValueError(f"_CRATES must be a non-empty dict in {lrc_path}")
  if not isinstance(crate_names, dict):
    raise ValueError(f"_CRATE_NAMES must be a dict in {lrc_path}")
  return crates, crate_names


def _read_cargo_version_fallback(content: str, cargo_toml_path: Path) -> str:
  """Extracts [package].version without tomllib (Python < 3.11)."""
  in_package = False
  for raw_line in content.splitlines():
    line = raw_line.strip()
    if not line or line.startswith("#"):
      continue
    if line.startswith("["):
      in_package = line == "[package]"
      continue
    if in_package:
      match = re.match(r'^version\s*=\s*"([^"]+)"', line)
      if match:
        return match.group(1)
  raise ValueError(f"[package].version missing in {cargo_toml_path}")


def _read_cargo_version(cargo_toml_path: Path) -> str:
  """Reads [package].version from a Cargo.toml file."""
  content = cargo_toml_path.read_text(encoding="utf-8")
  if tomllib is not None:
    data = tomllib.loads(content)
    version = data.get("package", {}).get("version")
    if not version:
      raise ValueError(f"[package].version missing in {cargo_toml_path}")
    return str(version)
  return _read_cargo_version_fallback(content, cargo_toml_path)


def _read_cargo_checksum(checksum_path: Path) -> str:
  """Reads the package SHA-256 checksum from .cargo-checksum.json."""
  data = json.loads(checksum_path.read_text(encoding="utf-8"))
  package_sha = data.get("package")
  if not package_sha:
    raise ValueError(f"'package' checksum missing in {checksum_path}")
  return str(package_sha)


def check_crates_sync(lrc_path: Path, android_crates_io_dir: Path) -> list[str]:
  """Returns mismatch descriptions between _CRATES and android-crates-io."""
  crates, crate_names = _parse_local_rust_crates(lrc_path)
  errors = []

  for repo_name, (expected_ver, expected_sha) in sorted(crates.items()):
    if repo_name in _ALLOWLIST:
      continue

    crate_name = crate_names.get(repo_name, repo_name)
    crate_dir = android_crates_io_dir / crate_name
    if not crate_dir.is_dir():
      errors.append(f"{repo_name}: missing directory {crate_dir}")
      continue

    cargo_toml = crate_dir / "Cargo.toml"
    checksum_file = crate_dir / ".cargo-checksum.json"
    if not cargo_toml.is_file():
      errors.append(f"{repo_name}: missing {cargo_toml}")
      continue
    if not checksum_file.is_file():
      errors.append(f"{repo_name}: missing {checksum_file}")
      continue

    actual_ver = _read_cargo_version(cargo_toml)
    actual_sha = _read_cargo_checksum(checksum_file)

    if actual_ver != expected_ver:
      errors.append(
          f"{repo_name}: version mismatch: _CRATES={expected_ver!r}, "
          f"android-crates-io={actual_ver!r}"
      )
    if actual_sha != expected_sha:
      errors.append(
          f"{repo_name}: sha256 mismatch: _CRATES={expected_sha!r}, "
          f"android-crates-io={actual_sha!r}"
      )

  return errors


def default_paths() -> tuple[Path, Path]:
  """Resolves cargo/local_rust_crates.bzl and android-crates-io/crates."""
  netsim_root = Path(__file__).resolve().parents[1]
  lrc_path = netsim_root / "cargo" / "local_rust_crates.bzl"
  env_dir = os.environ.get("ANDROID_CRATES_IO_DIR")
  if env_dir:
    return lrc_path, Path(env_dir)
  aosp_root = netsim_root.parent.parent
  return (
      lrc_path,
      aosp_root / "external" / "rust" / "android-crates-io" / "crates",
  )
