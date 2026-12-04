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

"""Verifies that _CRATES in cargo/local_rust_crates.bzl matches android-crates-io."""

import ast
import json
import os
from pathlib import Path
import re
import tempfile
import unittest
from unittest import mock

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


def _default_paths() -> tuple[Path, Path]:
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


class CratesSyncTest(unittest.TestCase):

  def _write_lrc(self, tmp_dir: Path, crates: dict, crate_names: dict = None):
    lrc = tmp_dir / "local_rust_crates.bzl"
    lrc.write_text(
        f"_CRATES = {crates!r}\n_CRATE_NAMES = {crate_names or {}!r}\n",
        encoding="utf-8",
    )
    return lrc

  def _write_crate(self, crates_dir: Path, name: str, version: str, sha: str):
    cdir = crates_dir / name
    cdir.mkdir(parents=True, exist_ok=True)
    (cdir / "Cargo.toml").write_text(
        f'[package]\nname = "{name}"\nversion = "{version}"\n',
        encoding="utf-8",
    )
    (cdir / ".cargo-checksum.json").write_text(
        json.dumps({"package": sha}),
        encoding="utf-8",
    )

  def test_live_crates_in_sync(self):
    lrc_path, android_crates_io_dir = _default_paths()
    self.assertTrue(
        android_crates_io_dir.is_dir(),
        "android-crates-io crates directory not found at"
        f" {android_crates_io_dir}; pass --config=standalone to skip"
        " //:crates_sync_test outside AOSP.",
    )
    errors = check_crates_sync(lrc_path, android_crates_io_dir)
    self.assertEqual(errors, [], "\n".join(errors))

  def test_matching_crate_passes(self):
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp)
      lrc = self._write_lrc(root, {"anyhow": ("1.0.104", "a" * 64)})
      crates_dir = root / "crates"
      self._write_crate(crates_dir, "anyhow", "1.0.104", "a" * 64)
      self.assertEqual(check_crates_sync(lrc, crates_dir), [])

  def test_version_mismatch_reported(self):
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp)
      lrc = self._write_lrc(root, {"bytes": ("1.12.1", "b" * 64)})
      crates_dir = root / "crates"
      self._write_crate(crates_dir, "bytes", "1.12.2", "b" * 64)
      errors = check_crates_sync(lrc, crates_dir)
      self.assertEqual(len(errors), 1)
      self.assertIn("bytes: version mismatch", errors[0])
      self.assertIn("1.12.1", errors[0])
      self.assertIn("1.12.2", errors[0])

  def test_checksum_mismatch_reported(self):
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp)
      lrc = self._write_lrc(root, {"log": ("0.4.35", "c" * 64)})
      crates_dir = root / "crates"
      self._write_crate(crates_dir, "log", "0.4.35", "d" * 64)
      errors = check_crates_sync(lrc, crates_dir)
      self.assertEqual(len(errors), 1)
      self.assertIn("log: sha256 mismatch", errors[0])

  def test_missing_crate_dir_reported(self):
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp)
      lrc = self._write_lrc(root, {"nonexistent": ("0.1.0", "e" * 64)})
      crates_dir = root / "crates"
      crates_dir.mkdir()
      errors = check_crates_sync(lrc, crates_dir)
      self.assertEqual(len(errors), 1)
      self.assertIn("nonexistent: missing directory", errors[0])

  def test_allowlisted_crates_skipped(self):
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp)
      lrc = self._write_lrc(root, {"getrandom_v0_2": ("0.2.12", "f" * 64)})
      crates_dir = root / "crates"
      crates_dir.mkdir()
      self.assertEqual(check_crates_sync(lrc, crates_dir), [])

  def test_crate_name_mapping_used(self):
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp)
      lrc = self._write_lrc(
          root,
          {"protobuf-rust": ("3.7.2", "1" * 64)},
          {"protobuf-rust": "protobuf"},
      )
      crates_dir = root / "crates"
      self._write_crate(crates_dir, "protobuf", "3.7.2", "1" * 64)
      self.assertEqual(check_crates_sync(lrc, crates_dir), [])

  def test_fallback_cargo_version_parser(self):
    content = (
        "# comment\n"
        "[package.metadata]\n"
        'version = "9.9.9"\n'
        "[dependencies]\n"
        'version = "8.8.8"\n'
        "[package]\n"
        '# version = "0.0.0"\n'
        'name = "demo"\n'
        'version = "1.2.3" # inline comment\n'
        "[dev-dependencies]\n"
        'version = "7.7.7"\n'
    )
    self.assertEqual(
        _read_cargo_version_fallback(content, Path("Cargo.toml")),
        "1.2.3",
    )

  def test_empty_crates_raises(self):
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp)
      lrc = self._write_lrc(root, {})
      crates_dir = root / "crates"
      crates_dir.mkdir()
      with self.assertRaises(ValueError):
        check_crates_sync(lrc, crates_dir)

  def test_default_paths_honors_android_crates_io_dir_env(self):
    with tempfile.TemporaryDirectory() as tmp:
      crates_dir = Path(tmp) / "custom-crates"
      with mock.patch.dict(
          os.environ,
          {"ANDROID_CRATES_IO_DIR": str(crates_dir)},
      ):
        _, resolved_crates = _default_paths()
      self.assertEqual(resolved_crates, crates_dir)


if __name__ == "__main__":
  unittest.main()
