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

"""Unit tests for crates_sync using synthetic crate trees."""

import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest import mock

if __package__:
  from . import crates_sync
else:
  import crates_sync


class CratesSyncUnitTest(unittest.TestCase):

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

  def test_matching_crate_passes(self):
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp)
      lrc = self._write_lrc(root, {"anyhow": ("1.0.104", "a" * 64)})
      crates_dir = root / "crates"
      self._write_crate(crates_dir, "anyhow", "1.0.104", "a" * 64)
      self.assertEqual(crates_sync.check_crates_sync(lrc, crates_dir), [])

  def test_version_mismatch_reported(self):
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp)
      lrc = self._write_lrc(root, {"bytes": ("1.12.1", "b" * 64)})
      crates_dir = root / "crates"
      self._write_crate(crates_dir, "bytes", "1.12.2", "b" * 64)
      errors = crates_sync.check_crates_sync(lrc, crates_dir)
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
      errors = crates_sync.check_crates_sync(lrc, crates_dir)
      self.assertEqual(len(errors), 1)
      self.assertIn("log: sha256 mismatch", errors[0])

  def test_missing_crate_dir_reported(self):
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp)
      lrc = self._write_lrc(root, {"nonexistent": ("0.1.0", "e" * 64)})
      crates_dir = root / "crates"
      crates_dir.mkdir()
      errors = crates_sync.check_crates_sync(lrc, crates_dir)
      self.assertEqual(len(errors), 1)
      self.assertIn("nonexistent: missing directory", errors[0])

  def test_missing_cargo_toml_reported(self):
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp)
      lrc = self._write_lrc(root, {"nocargo": ("0.1.0", "e" * 64)})
      crates_dir = root / "crates"
      (crates_dir / "nocargo").mkdir(parents=True)
      errors = crates_sync.check_crates_sync(lrc, crates_dir)
      self.assertEqual(len(errors), 1)
      self.assertIn("nocargo: missing", errors[0])
      self.assertIn("Cargo.toml", errors[0])

  def test_missing_checksum_json_reported(self):
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp)
      lrc = self._write_lrc(root, {"nosha": ("0.1.0", "e" * 64)})
      crates_dir = root / "crates"
      (crates_dir / "nosha").mkdir(parents=True)
      (crates_dir / "nosha" / "Cargo.toml").write_text(
          '[package]\nname = "nosha"\nversion = "0.1.0"\n',
          encoding="utf-8",
      )
      errors = crates_sync.check_crates_sync(lrc, crates_dir)
      self.assertEqual(len(errors), 1)
      self.assertIn("nosha: missing", errors[0])
      self.assertIn(".cargo-checksum.json", errors[0])

  def test_allowlisted_crates_skipped(self):
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp)
      lrc = self._write_lrc(root, {"getrandom_v0_2": ("0.2.12", "f" * 64)})
      crates_dir = root / "crates"
      crates_dir.mkdir()
      self.assertEqual(crates_sync.check_crates_sync(lrc, crates_dir), [])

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
      self.assertEqual(crates_sync.check_crates_sync(lrc, crates_dir), [])

  def test_fallback_cargo_version_parser_via_check_crates_sync(self):
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp)
      sha = "f" * 64
      lrc = self._write_lrc(root, {"demo": ("1.2.3", sha)})
      crates_dir = root / "crates"
      cdir = crates_dir / "demo"
      cdir.mkdir(parents=True)
      (cdir / "Cargo.toml").write_text(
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
          'version = "7.7.7"\n',
          encoding="utf-8",
      )
      (cdir / ".cargo-checksum.json").write_text(
          json.dumps({"package": sha}),
          encoding="utf-8",
      )
      with mock.patch.object(crates_sync, "tomllib", None):
        self.assertEqual(crates_sync.check_crates_sync(lrc, crates_dir), [])

  def test_empty_crates_raises(self):
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp)
      lrc = self._write_lrc(root, {})
      crates_dir = root / "crates"
      crates_dir.mkdir()
      with self.assertRaises(ValueError):
        crates_sync.check_crates_sync(lrc, crates_dir)

  def test_default_paths_honors_android_crates_io_dir_env(self):
    netsim_root = Path(crates_sync.__file__).resolve().parents[1]
    with tempfile.TemporaryDirectory() as tmp:
      crates_dir = Path(tmp) / "custom-crates"
      with mock.patch.dict(
          os.environ,
          {"ANDROID_CRATES_IO_DIR": str(crates_dir)},
      ):
        lrc_path, resolved_crates = crates_sync.default_paths()
      self.assertEqual(
          lrc_path, netsim_root / "cargo" / "local_rust_crates.bzl"
      )
      self.assertEqual(resolved_crates, crates_dir)

  def test_default_paths_falls_back_to_aosp_relative_crates_dir(self):
    netsim_root = Path(crates_sync.__file__).resolve().parents[1]
    expected_crates = (
        netsim_root.parent.parent
        / "external"
        / "rust"
        / "android-crates-io"
        / "crates"
    )
    with mock.patch.dict(os.environ, {}, clear=True):
      lrc_path, resolved_crates = crates_sync.default_paths()
    self.assertEqual(lrc_path, netsim_root / "cargo" / "local_rust_crates.bzl")
    self.assertEqual(resolved_crates, expected_crates)


if __name__ == "__main__":
  unittest.main()
