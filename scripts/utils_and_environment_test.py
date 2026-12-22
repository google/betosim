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

"""Unit tests for standalone and in-tree paths in utils.py and environment.py."""

import contextlib
import json
import os
from pathlib import Path
import platform
import tempfile
import types
from typing import Dict, List, Optional, Tuple
import unittest
from unittest import mock

import environment
import utils


def _make_args(
    *,
    buildbot: bool = False,
    hermetic: bool = False,
    target: Optional[str] = "Linux",
    enable_repo_cache: bool = False,
) -> types.SimpleNamespace:
  return types.SimpleNamespace(
      buildbot=buildbot,
      hermetic=hermetic,
      target=target,
      enable_repo_cache=enable_repo_cache,
  )


def _create_in_tree_marker(aosp_root: Path) -> None:
  (aosp_root / "build" / "bazel" / "registry").mkdir(
      parents=True, exist_ok=True
  )


def _create_executable_stub(directory: Path, name: str) -> Path:
  directory.mkdir(parents=True, exist_ok=True)
  if platform.system() == "Windows":
    stub = directory / f"{name}.cmd"
    stub.write_text("@echo off\r\n", encoding="utf-8")
    return stub
  stub = directory / name
  stub.write_text("#!/bin/sh\n", encoding="utf-8")
  stub.chmod(0o755)
  return stub


class UtilsStandaloneTest(unittest.TestCase):

  def setUp(self):
    super().setUp()
    tmp_dir = tempfile.TemporaryDirectory()
    self.addCleanup(tmp_dir.cleanup)
    self.tmp_root = Path(tmp_dir.name)

  def _bazel_path(self, path_env: str) -> Path:
    with (
        mock.patch.object(utils, "AOSP_ROOT", self.tmp_root),
        mock.patch.dict(os.environ, {"PATH": path_env}, clear=False),
    ):
      return utils.get_bazel_path()

  @contextlib.contextmanager
  def _patched_config_env(
      self,
      *,
      system: str,
      machine: str = "x86_64",
      in_tree: bool = False,
  ):
    aosp_root = self.tmp_root / ("in_tree" if in_tree else "standalone")
    aosp_root.mkdir(exist_ok=True)
    if in_tree:
      _create_in_tree_marker(aosp_root)
    with (
        mock.patch.object(utils, "AOSP_ROOT", aosp_root),
        mock.patch.object(
            utils.platform, "system", autospec=True, return_value=system
        ),
        mock.patch.object(
            utils.platform, "machine", autospec=True, return_value=machine
        ),
        mock.patch.object(utils, "run_gcloud_auth", autospec=True) as mock_auth,
        mock.patch.object(
            utils,
            "configure_android_sdk",
            autospec=True,
            side_effect=Exception("no sdk"),
        ),
    ):
      yield mock_auth

  def _get_configs(
      self,
      *,
      system: str,
      machine: str = "x86_64",
      in_tree: bool = False,
      args: Optional[types.SimpleNamespace] = None,
      env: Optional[Dict[str, str]] = None,
  ) -> Tuple[List[str], mock.MagicMock]:
    call_env = {} if env is None else env
    call_args = _make_args() if args is None else args
    with self._patched_config_env(
        system=system, machine=machine, in_tree=in_tree
    ) as mock_auth:
      return utils.get_bazel_build_configs(call_args, call_env), mock_auth

  def test_is_in_tree_false_when_registry_is_not_a_directory(self):
    registry = self.tmp_root / "build" / "bazel" / "registry"
    registry.parent.mkdir(parents=True, exist_ok=True)
    registry.write_text("not a directory", encoding="utf-8")
    self.assertFalse(utils.is_in_tree(self.tmp_root))

  def test_is_in_tree_true_when_registry_directory_exists(self):
    _create_in_tree_marker(self.tmp_root)
    self.assertTrue(utils.is_in_tree(self.tmp_root))

  def test_default_target_and_target_mapping_standalone(self):
    cases = [
        ("Windows", "ARM64", "windows-arm64", "windows_msvc-aarch64"),
        ("Windows", "aarch64", "windows-arm64", "windows_msvc-aarch64"),
        ("Windows", "AMD64", "Windows", "windows_msvc-x86_64"),
        ("Darwin", "arm64", "darwin-aarch64", "darwin-aarch64"),
        ("Linux", "aarch64", "linux-aarch64", "linux-aarch64"),
        ("Linux", "x86_64", "Linux", "linux-x86_64"),
    ]
    for system, machine, expected_default, expected_mapped in cases:
      with self.subTest(system=system, machine=machine):
        with (
            mock.patch.object(utils, "AOSP_ROOT", self.tmp_root),
            mock.patch.object(
                utils.platform, "system", autospec=True, return_value=system
            ),
            mock.patch.object(
                utils.platform, "machine", autospec=True, return_value=machine
            ),
        ):
          got = utils.default_target()
        self.assertEqual(got, expected_default)
        self.assertEqual(utils.platform_to_target_name(got), expected_mapped)

  def test_default_target_and_target_mapping_in_tree_matches_main(self):
    in_tree_root = self.tmp_root / "in_tree_defaults"
    _create_in_tree_marker(in_tree_root)
    cases = [
        ("Windows", "ARM64", "Windows", "windows_msvc-x86_64"),
        ("Windows", "AMD64", "Windows", "windows_msvc-x86_64"),
        ("Darwin", "arm64", "darwin-aarch64", "darwin-aarch64"),
        ("Linux", "aarch64", "Linux", "linux-x86_64"),
        ("Linux", "x86_64", "Linux", "linux-x86_64"),
    ]
    for system, machine, expected_default, expected_mapped in cases:
      with self.subTest(system=system, machine=machine):
        with (
            mock.patch.object(utils, "AOSP_ROOT", in_tree_root),
            mock.patch.object(
                utils.platform, "system", autospec=True, return_value=system
            ),
            mock.patch.object(
                utils.platform, "machine", autospec=True, return_value=machine
            ),
        ):
          got = utils.default_target()
        self.assertEqual(got, expected_default)
        self.assertEqual(utils.platform_to_target_name(got), expected_mapped)

  def test_resolve_out_dir_defaults_to_netsim_objs_when_none(self):
    aosp_root = self.tmp_root / "shallow"
    netsim_root = aosp_root / "netsim"
    netsim_root.mkdir(parents=True)
    with (
        mock.patch.object(utils, "AOSP_ROOT", aosp_root),
        mock.patch.object(utils, "NETSIM_ROOT", netsim_root),
    ):
      self.assertEqual(Path(utils.resolve_out_dir(None)), netsim_root / "objs")

  def test_resolve_out_dir_standalone_relative_stays_under_netsim_root(self):
    aosp_root = self.tmp_root / "shallow"
    netsim_root = aosp_root / "netsim"
    netsim_root.mkdir(parents=True)
    with (
        mock.patch.object(utils, "AOSP_ROOT", aosp_root),
        mock.patch.object(utils, "NETSIM_ROOT", netsim_root),
    ):
      self.assertEqual(
          Path(utils.resolve_out_dir("custom_out")), netsim_root / "custom_out"
      )

  def test_resolve_out_dir_preserves_absolute_path(self):
    aosp_root = self.tmp_root / "shallow"
    netsim_root = aosp_root / "netsim"
    netsim_root.mkdir(parents=True)
    abs_path = str(self.tmp_root / "explicit_abs")
    with (
        mock.patch.object(utils, "AOSP_ROOT", aosp_root),
        mock.patch.object(utils, "NETSIM_ROOT", netsim_root),
    ):
      self.assertEqual(utils.resolve_out_dir(abs_path), abs_path)

  def test_resolve_out_dir_in_tree_resolves_relative_paths_under_aosp_root(
      self,
  ):
    aosp_root = self.tmp_root / "aosp"
    netsim_root = aosp_root / "tools" / "netsim"
    netsim_root.mkdir(parents=True)
    _create_in_tree_marker(aosp_root)
    with (
        mock.patch.object(utils, "AOSP_ROOT", aosp_root),
        mock.patch.object(utils, "NETSIM_ROOT", netsim_root),
    ):
      self.assertEqual(Path(utils.resolve_out_dir("out")), aosp_root / "out")

  def test_get_bazel_path_prefers_in_tree_prebuilt_over_path(self):
    os_name = platform.system().lower()
    bazel_bin = "bazel.exe" if os_name == "windows" else "bazel"
    _create_in_tree_marker(self.tmp_root)
    prebuilt = (
        self.tmp_root / "prebuilts" / "bazel" / f"{os_name}-x86_64" / bazel_bin
    )
    prebuilt.parent.mkdir(parents=True, exist_ok=True)
    prebuilt.write_text("#!/bin/sh\n", encoding="utf-8")
    bin_dir = self.tmp_root / "path_bin"
    _create_executable_stub(bin_dir, "bazel")
    self.assertEqual(self._bazel_path(str(bin_dir)), prebuilt)

  def test_get_bazel_path_in_tree_fails_loudly_when_prebuilt_missing(self):
    _create_in_tree_marker(self.tmp_root)
    bin_dir = self.tmp_root / "path_bin"
    _create_executable_stub(bin_dir, "bazel")
    with self.assertRaises(FileNotFoundError):
      self._bazel_path(str(bin_dir))

  def test_get_bazel_path_standalone_prefers_bazel_over_bazelisk(self):
    bin_dir = self.tmp_root / "path_bin"
    bazel_stub = _create_executable_stub(bin_dir, "bazel")
    _create_executable_stub(bin_dir, "bazelisk")
    self.assertEqual(
        self._bazel_path(str(bin_dir)).resolve(), bazel_stub.resolve()
    )

  def test_get_bazel_path_standalone_falls_back_to_bazelisk(self):
    bin_dir = self.tmp_root / "path_bin"
    bazelisk_stub = _create_executable_stub(bin_dir, "bazelisk")
    self.assertEqual(
        self._bazel_path(str(bin_dir)).resolve(), bazelisk_stub.resolve()
    )

  def test_get_bazel_path_standalone_normalizes_relative_path_entry(self):
    rel_bin = self.tmp_root / "rel_bin"
    bazel_stub = _create_executable_stub(rel_bin, "bazel")
    prev_cwd = os.getcwd()
    os.chdir(self.tmp_root)
    self.addCleanup(os.chdir, prev_cwd)
    found = self._bazel_path("rel_bin")
    self.assertTrue(found.is_absolute())
    self.assertEqual(found.resolve(), bazel_stub.resolve())

  def test_get_bazel_path_standalone_raises_when_missing(self):
    with self.assertRaises(FileNotFoundError):
      self._bazel_path("")

  def test_get_bazel_build_configs_standalone_linux_exact_flags(self):
    configs, _ = self._get_configs(
        system="Linux", machine="x86_64", args=_make_args(target="Linux")
    )
    self.assertEqual(
        configs,
        [
            "--config=standalone",
            "--config=release",
            "--repo_contents_cache=",
        ],
    )

  def test_get_bazel_build_configs_standalone_native_matrix(self):
    cases = [
        ("Windows", "AMD64", "Windows", "--config=standalone_windows_x64"),
        ("Windows", "AMD64", "windows_x64", "--config=standalone_windows_x64"),
        ("Windows", "AMD64", "", "--config=standalone_windows_x64"),
        ("Windows", "AMD64", None, "--config=standalone_windows_x64"),
        (
            "Windows",
            "ARM64",
            "windows-arm64",
            "--config=standalone_windows_arm64",
        ),
        (
            "Windows",
            "ARM64",
            "win_aarch64",
            "--config=standalone_windows_arm64",
        ),
        ("Windows", "ARM64", "", "--config=standalone_windows_arm64"),
        ("Windows", "ARM64", None, "--config=standalone_windows_arm64"),
        ("Linux", "aarch64", "linux-aarch64", "--config=standalone"),
        ("Linux", "aarch64", "linux-arm64", "--config=standalone"),
        ("Linux", "aarch64", "", "--config=standalone"),
        ("Linux", "aarch64", None, "--config=standalone"),
        ("Darwin", "arm64", "darwin-aarch64", "--config=standalone"),
    ]
    for system, machine, target, expected_cfg in cases:
      with self.subTest(system=system, machine=machine, target=target):
        configs, _ = self._get_configs(
            system=system,
            machine=machine,
            args=_make_args(target=target),
        )
        self.assertIn(expected_cfg, configs)
        self.assertLess(
            configs.index(expected_cfg), configs.index("--config=release")
        )
        self.assertNotIn("--config=win_arm64", configs)
        self.assertNotIn("--config=linux_arm64", configs)
        self.assertNotIn("--features=static_link_msvcrt", configs)

  def test_get_bazel_build_configs_standalone_rejects_cross_or_unknown_targets(
      self,
  ):
    cases = [
        ("Linux", "x86_64", "windows_arm64"),
        ("Linux", "x86_64", "linux_aarch64"),
        ("Linux", "x86_64", "linux_arm64"),
        ("Linux", "x86_64", "unknown_target"),
        ("Windows", "AMD64", "windows_arm64"),
        ("Windows", "AMD64", "linux"),
        ("Windows", "ARM64", "windows_x64"),
        ("Windows", "ARM64", "Windows"),
        ("Windows", "ARM64", "linux_aarch64"),
        ("Windows", "ARM64", "linux_arm64"),
        ("Linux", "aarch64", "linux_x64"),
        ("Linux", "aarch64", "Linux"),
        ("Linux", "aarch64", "windows_arm64"),
    ]
    for system, machine, target in cases:
      with self.subTest(system=system, machine=machine, target=target):
        with self.assertRaisesRegex(ValueError, "Unsupported standalone"):
          self._get_configs(
              system=system,
              machine=machine,
              args=_make_args(target=target),
          )

  def test_get_bazel_build_configs_standalone_error_lists_cli_target_keys(self):
    with self.assertRaises(ValueError) as ctx:
      self._get_configs(
          system="Windows",
          machine="ARM64",
          args=_make_args(target="windows_x64"),
      )
    msg = str(ctx.exception)
    self.assertIn("windows-arm64", msg)
    self.assertNotIn("windows_msvc-aarch64", msg)

  def test_get_bazel_build_configs_in_tree_windows_arm64_preserves_win_arm64(
      self,
  ):
    configs, _ = self._get_configs(
        system="Windows",
        machine="AMD64",
        in_tree=True,
        args=_make_args(target="windows_arm64"),
    )
    self.assertIn("--config=win_arm64", configs)
    self.assertIn("--features=static_link_msvcrt", configs)
    self.assertNotIn("--config=standalone_windows_arm64", configs)

  def test_get_bazel_build_configs_in_tree_windows_arm64_host_explicit_target(
      self,
  ):
    configs, _ = self._get_configs(
        system="Windows",
        machine="ARM64",
        in_tree=True,
        args=_make_args(target="windows-arm64"),
    )
    self.assertIn("--config=win_arm64", configs)
    self.assertIn("--features=static_link_msvcrt", configs)
    self.assertNotIn("--config=standalone_windows_arm64", configs)

  def test_get_bazel_build_configs_in_tree_windows_arm64_host_default_is_x64(
      self,
  ):
    configs, _ = self._get_configs(
        system="Windows",
        machine="ARM64",
        in_tree=True,
        args=_make_args(target="Windows"),
    )
    self.assertNotIn("--config=win_arm64", configs)

  def test_get_bazel_build_configs_buildbot_windows_arm64(self):
    configs, _ = self._get_configs(
        system="Windows",
        machine="AMD64",
        in_tree=True,
        args=_make_args(buildbot=True, target="windows_arm64"),
    )
    self.assertIn("--config=ci", configs)
    self.assertIn("--config=win_arm64", configs)
    self.assertIn("--features=static_link_msvcrt", configs)
    self.assertNotIn("--config=standalone_windows_arm64", configs)

  def test_platform_to_target_name_linux_arm64_aliases(self):
    for raw in ("linux-aarch64", "linux_aarch64", "linux-arm64", "linux_arm64"):
      with self.subTest(raw=raw):
        self.assertEqual(utils.platform_to_target_name(raw), "linux-aarch64")

  def test_is_cross_compiling_linux_arm64(self):
    cases = [
        ("Linux", "x86_64", "linux-aarch64", True),
        ("Linux", "x86_64", "linux_arm64", True),
        ("Darwin", "arm64", "linux-aarch64", True),
        ("Linux", "aarch64", "linux-aarch64", False),
        ("Linux", "arm64", "linux-arm64", False),
        ("Linux", "x86_64", "Linux", False),
    ]
    for system, machine, target, expected in cases:
      with self.subTest(system=system, machine=machine, target=target):
        with (
            mock.patch.object(
                utils.platform, "system", autospec=True, return_value=system
            ),
            mock.patch.object(
                utils.platform, "machine", autospec=True, return_value=machine
            ),
        ):
          self.assertEqual(
              utils.is_cross_compiling(_make_args(target=target)), expected
          )

  def test_get_bazel_build_configs_in_tree_linux_arm64_adds_config(self):
    for target in ("linux-aarch64", "linux_arm64"):
      with self.subTest(target=target):
        configs, _ = self._get_configs(
            system="Linux",
            machine="x86_64",
            in_tree=True,
            args=_make_args(target=target),
        )
        self.assertIn("--config=linux_arm64", configs)
        self.assertNotIn("--config=win_arm64", configs)
        self.assertNotIn("--config=standalone", configs)

  def test_get_bazel_build_configs_in_tree_linux_arm64_host_linux_target_omits_config(
      self,
  ):
    configs, _ = self._get_configs(
        system="Linux",
        machine="aarch64",
        in_tree=True,
        args=_make_args(target="Linux"),
    )
    self.assertNotIn("--config=linux_arm64", configs)

  def test_get_bazel_build_configs_buildbot_linux_arm64(self):
    configs, mock_auth = self._get_configs(
        system="Linux",
        machine="x86_64",
        in_tree=True,
        args=_make_args(buildbot=True, hermetic=True, target="linux-aarch64"),
    )
    mock_auth.assert_not_called()
    self.assertIn("--config=ci", configs)
    self.assertIn("--config=linux_arm64", configs)
    self.assertNotIn("--config=hermetic", configs)
    self.assertNotIn("--config=standalone", configs)

  def test_get_bazel_build_configs_in_tree_linux_arm64_rejects_unsupported_hosts(
      self,
  ):
    cases = [
        ("Darwin", "arm64", "linux-aarch64", True),
        ("Windows", "AMD64", "linux-arm64", True),
        ("Linux", "aarch64", "linux-aarch64", True),
        ("Darwin", "arm64", "linux-aarch64", False),
    ]
    for system, machine, target, hermetic in cases:
      with self.subTest(
          system=system, machine=machine, target=target, hermetic=hermetic
      ):
        with self._patched_config_env(
            system=system, machine=machine, in_tree=True
        ) as mock_auth:
          with self.assertRaisesRegex(ValueError, "Linux x86_64 host"):
            utils.get_bazel_build_configs(
                _make_args(hermetic=hermetic, target=target), {}
            )
        mock_auth.assert_not_called()

  def test_get_bazel_build_configs_linux_arm64_hermetic_invokes_auth(self):
    env: Dict[str, str] = {"EXISTING": "1"}
    configs, mock_auth = self._get_configs(
        system="Linux",
        machine="x86_64",
        in_tree=True,
        args=_make_args(hermetic=True, target="linux-aarch64"),
        env=env,
    )
    mock_auth.assert_called_once_with(env)
    self.assertIn("--config=hermetic", configs)
    self.assertIn("--config=linux_arm64", configs)

  def test_get_bazel_build_configs_in_tree_hermetic_invokes_gcloud_auth(self):
    env: Dict[str, str] = {}
    configs, mock_auth = self._get_configs(
        system="Linux",
        in_tree=True,
        args=_make_args(hermetic=True, target="Linux"),
        env=env,
    )
    mock_auth.assert_called_once_with(env)
    self.assertIn("--config=hermetic", configs)

  def test_get_bazel_build_configs_standalone_ignores_hermetic(self):
    configs, mock_auth = self._get_configs(
        system="Linux",
        in_tree=False,
        args=_make_args(hermetic=True, target="Linux"),
    )
    mock_auth.assert_not_called()
    self.assertIn("--config=standalone", configs)
    self.assertNotIn("--config=hermetic", configs)

  def test_get_bazel_path_respects_explicit_aosp_override(self):
    other_aosp = self.tmp_root / "other_aosp"
    _create_in_tree_marker(other_aosp)
    os_name = platform.system().lower()
    bazel_name = "bazel.exe" if os_name == "windows" else "bazel"
    prebuilt = (
        other_aosp / "prebuilts" / "bazel" / f"{os_name}-x86_64" / bazel_name
    )
    prebuilt.parent.mkdir(parents=True)
    prebuilt.write_text("", encoding="utf-8")
    with mock.patch.object(utils, "AOSP_ROOT", self.tmp_root / "standalone"):
      self.assertEqual(utils.get_bazel_path(other_aosp), prebuilt)

  def test_get_bazel_build_configs_respects_explicit_standalone_aosp(self):
    standalone_root = self.tmp_root / "other_standalone"
    standalone_root.mkdir()
    with self._patched_config_env(
        system="Linux", machine="aarch64", in_tree=True
    ):
      configs = utils.get_bazel_build_configs(
          _make_args(target="linux-aarch64"), {}, aosp=standalone_root
      )
    self.assertIn("--config=standalone", configs)

  def test_get_bazel_path_standalone_aosp_falls_back_to_path(self):
    in_tree_root = self.tmp_root / "in_tree_default"
    _create_in_tree_marker(in_tree_root)
    standalone_root = self.tmp_root / "standalone_override"
    standalone_root.mkdir()
    stub = _create_executable_stub(self.tmp_root / "bin", "bazel")
    with (
        mock.patch.object(utils, "AOSP_ROOT", in_tree_root),
        mock.patch.dict(os.environ, {"PATH": str(stub.parent)}, clear=False),
    ):
      self.assertEqual(utils.get_bazel_path(standalone_root), stub.absolute())

  def test_get_bazel_path_in_tree_aosp_missing_prebuilt_raises(self):
    in_tree_root = self.tmp_root / "in_tree_override"
    _create_in_tree_marker(in_tree_root)
    stub = _create_executable_stub(self.tmp_root / "bin", "bazel")
    with (
        mock.patch.object(utils, "AOSP_ROOT", self.tmp_root / "standalone"),
        mock.patch.dict(os.environ, {"PATH": str(stub.parent)}, clear=False),
        self.assertRaisesRegex(FileNotFoundError, "In-tree Bazel binary"),
    ):
      utils.get_bazel_path(in_tree_root)

  def test_get_bazel_build_configs_uses_sdk_from_explicit_aosp(self):
    other_aosp = self.tmp_root / "sdk_aosp"
    _create_in_tree_marker(other_aosp)
    sdk = (
        other_aosp
        / "prebuilts"
        / "android-emulator-build"
        / "system-images"
        / "android-sdk"
        / "linux"
    )
    (sdk / "platforms").mkdir(parents=True)
    (sdk / "build-tools").mkdir(parents=True)
    env: Dict[str, str] = {}
    with (
        mock.patch.object(utils, "AOSP_ROOT", self.tmp_root / "empty"),
        mock.patch.object(
            utils.platform, "system", autospec=True, return_value="Linux"
        ),
        mock.patch.dict(os.environ, {}, clear=False),
    ):
      os.environ.pop("ANDROID_HOME", None)
      utils.get_bazel_build_configs(
          _make_args(target=None), env, aosp=other_aosp
      )
    self.assertEqual(env.get("ANDROID_HOME"), str(sdk))


class EnvironmentStandaloneTest(unittest.TestCase):

  def setUp(self):
    super().setUp()
    tmp_dir = tempfile.TemporaryDirectory()
    self.addCleanup(tmp_dir.cleanup)
    self.tmp_root = Path(tmp_dir.name)

  def _posix_env(self, environ: Dict[str, str]) -> environment.PosixEnvironment:
    with (
        mock.patch.dict(os.environ, environ, clear=True),
        mock.patch.object(
            environment.platform, "system", autospec=True, return_value="Linux"
        ),
        mock.patch.object(
            environment.platform,
            "machine",
            autospec=True,
            return_value="x86_64",
        ),
    ):
      return environment.PosixEnvironment(self.tmp_root)

  def _windows_env(
      self, environ: Dict[str, str], check_output_side_effect
  ) -> environment.WindowsEnvironment:
    with (
        mock.patch.dict(os.environ, environ, clear=True),
        mock.patch.object(
            environment.platform,
            "system",
            autospec=True,
            return_value="Windows",
        ),
        mock.patch.object(
            environment.platform, "machine", autospec=True, return_value="AMD64"
        ),
        mock.patch.object(
            environment.subprocess,
            "check_output",
            autospec=True,
            side_effect=check_output_side_effect,
        ),
    ):
      return environment.WindowsEnvironment(self.tmp_root)

  def _make_vs_stub(self, vcvars_output: str):
    vs_install_dir = self.tmp_root / "vs_install"
    vcvars = vs_install_dir / "VC" / "Auxiliary" / "Build" / "vcvars64.bat"
    vcvars.parent.mkdir(parents=True, exist_ok=True)
    vcvars.write_text("@echo off\r\n", encoding="utf-8")
    vswhere_payload = json.dumps(
        [{"displayName": "VS", "installationPath": str(vs_install_dir)}]
    ).encode("utf-8")

    def _fake_check_output(cmd, *args, **kwargs):
      del args, kwargs
      if "vswhere.exe" in str(cmd[0]):
        return vswhere_payload
      return vcvars_output

    return _fake_check_output

  def test_posix_environment_standalone_uses_system_path_without_tool_versions(
      self,
  ):
    env = self._posix_env({"PATH": "/usr/bin"})
    self.assertEqual(env["PATH"], "/usr/bin")

  def test_posix_environment_omits_trailing_separator_when_path_empty(self):
    depot_tools = (
        self.tmp_root
        / "external"
        / "qemu"
        / "android"
        / "third_party"
        / "chromium"
        / "depot_tools"
    )
    depot_tools.mkdir(parents=True, exist_ok=True)
    env = self._posix_env({})
    self.assertEqual(env["PATH"], str(depot_tools))

  def test_posix_environment_in_tree_prepends_depot_tools_and_ignores_prebuilt_rust(
      self,
  ):
    _create_in_tree_marker(self.tmp_root)
    depot_tools = (
        self.tmp_root
        / "external"
        / "qemu"
        / "android"
        / "third_party"
        / "chromium"
        / "depot_tools"
    )
    depot_tools.mkdir(parents=True, exist_ok=True)
    versions_path = (
        self.tmp_root / "build" / "bazel" / "toolchains" / "tool_versions.json"
    )
    versions_path.parent.mkdir(parents=True, exist_ok=True)
    versions_path.write_text(json.dumps({"rust": "1.82.0"}), encoding="utf-8")
    rust_bin = (
        self.tmp_root / "prebuilts" / "rust" / "linux-x86" / "1.82.0" / "bin"
    )
    rust_bin.mkdir(parents=True, exist_ok=True)
    env = self._posix_env({"PATH": "/usr/bin"})
    self.assertEqual(
        env["PATH"],
        os.pathsep.join([str(depot_tools), "/usr/bin"]),
    )

  def test_windows_environment_standalone_skips_visual_studio_lookup(self):
    env = self._windows_env(
        {"Path": r"C:\Windows\System32", "SystemRoot": r"C:\Windows"},
        AssertionError("vswhere should not be called"),
    )
    self.assertEqual(env["PYTHONUTF8"], "1")
    self.assertEqual(env["PATH"], r"C:\Windows\System32")
    self.assertEqual(env["SYSTEMROOT"], r"C:\Windows")

  def test_windows_environment_in_tree_loads_visual_studio(self):
    _create_in_tree_marker(self.tmp_root)
    vcvars_env = (
        "VSINSTALLDIR=C:\\VS\\\n"
        "VCTOOLSINSTALLDIR=C:\\VS\\VC\\Tools\\\n"
        "PATH=C:\\VS\\bin;C:\\Windows\\System32\n"
    )
    env = self._windows_env(
        {"Path": r"C:\Windows\System32"}, self._make_vs_stub(vcvars_env)
    )
    self.assertEqual(env["VSINSTALLDIR"], "C:\\VS\\")
    self.assertEqual(env["VCTOOLSINSTALLDIR"], "C:\\VS\\VC\\Tools\\")
    self.assertEqual(env["PYTHONUTF8"], "1")

  def test_windows_environment_in_tree_raises_when_required_vs_var_missing(
      self,
  ):
    _create_in_tree_marker(self.tmp_root)
    cases = [
        ("VSINSTALLDIR", "VCTOOLSINSTALLDIR=C:\\VS\\VC\\Tools\\\n"),
        ("VCTOOLSINSTALLDIR", "VSINSTALLDIR=C:\\VS\\\n"),
    ]
    for missing_var, vcvars_env in cases:
      with self.subTest(missing_var=missing_var):
        with self.assertRaisesRegex(
            environment.VisualStudioMissingVarException, missing_var
        ):
          self._windows_env(
              {"Path": r"C:\Windows\System32"}, self._make_vs_stub(vcvars_env)
          )


if __name__ == "__main__":
  unittest.main()
