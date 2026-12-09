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

"""Unit tests for Task, InstallEmulatorTask, and RunPyTestTask."""

import contextlib
from pathlib import Path
import platform
import tempfile
import types
from typing import Dict, Optional
import unittest
from unittest import mock
import zipfile

from tasks import install_emulator_task
from tasks import run_pytest_task
from tasks.install_emulator_task import InstallEmulatorTask
from tasks.run_pytest_task import RunPyTestTask
from tasks.task import Task


class _FakeTask(Task):
  """Minimal Task double with configurable return value or exception."""

  def __init__(
      self,
      name: str,
      *,
      enabled: bool = False,
      result: bool = True,
      error: Optional[BaseException] = None,
  ):
    super().__init__(name, enabled=enabled)
    self._result = result
    self._error = error
    self.do_run_calls = 0

  def do_run(self) -> bool:
    self.do_run_calls += 1
    if self._error is not None:
      raise self._error
    return self._result


def _make_install_args(
    *,
    out_dir: str,
    buildbot: bool = True,
    emulator_build_id: str = "17095944",
    emulator_target: str = "emulator-linux_x64_gfxstream",
    local_emulator_dir: str = "",
) -> types.SimpleNamespace:
  return types.SimpleNamespace(
      buildbot=buildbot,
      out_dir=out_dir,
      emulator_build_id=emulator_build_id,
      emulator_target=emulator_target,
      local_emulator_dir=local_emulator_dir,
  )


def _make_pytest_args(
    *,
    out_dir: str,
    buildbot: bool = True,
    pytest_input_dir: str = "",
) -> types.SimpleNamespace:
  return types.SimpleNamespace(
      buildbot=buildbot,
      pytest_input_dir=pytest_input_dir,
      out_dir=out_dir,
  )


def _write_emulator_zip(zip_path: Path, entries: Dict[str, bytes]) -> None:
  zip_path.parent.mkdir(parents=True, exist_ok=True)
  with zipfile.ZipFile(zip_path, "w") as zf:
    for arcname, payload in entries.items():
      zf.writestr(arcname, payload)


class TaskTest(unittest.TestCase):

  def test_run_raises_runtime_error_when_do_run_returns_false(self):
    task = _FakeTask("DummyFail", enabled=True, result=False)
    with self.assertLogs(level="ERROR") as logs:
      with self.assertRaisesRegex(
          RuntimeError, "Task DummyFail did not complete successfully"
      ):
        task.run()
    self.assertEqual(task.do_run_calls, 1)
    self.assertIn("DummyFail incomplete", "\n".join(logs.output))

  def test_run_skips_disabled_task_without_calling_do_run(self):
    task = _FakeTask("DummySkip", enabled=False, result=False)
    with self.assertLogs(level="INFO") as logs:
      task.run()
    self.assertEqual(task.do_run_calls, 0)
    self.assertIn("Skipping DummySkip", "\n".join(logs.output))

  def test_run_completes_when_do_run_returns_true(self):
    task = _FakeTask("DummyOk", enabled=True, result=True)
    with self.assertLogs(level="INFO") as logs:
      task.run()
    self.assertEqual(task.do_run_calls, 1)
    self.assertIn("DummyOk completed!", "\n".join(logs.output))

  def test_run_propagates_exception_from_do_run(self):
    task = _FakeTask(
        "DummyBoom",
        enabled=True,
        error=FileNotFoundError("missing artifact"),
    )
    with self.assertRaisesRegex(FileNotFoundError, "missing artifact"):
      task.run()
    self.assertEqual(task.do_run_calls, 1)


class InstallEmulatorTaskTest(unittest.TestCase):

  def setUp(self):
    super().setUp()
    tmp = tempfile.TemporaryDirectory()
    self.addCleanup(tmp.cleanup)
    self.root = Path(tmp.name)
    self.out_dir = self.root / "out" / "objs"
    self.artifact_dir = self.root / "emulator_tmp"
    self.netsim_root = self.root / "netsim"
    self.aosp_root = self.root / "aosp"

  def _patch_env(self, *, system: str = "Linux", machine: str = "x86_64"):
    stack = contextlib.ExitStack()
    self.addCleanup(stack.close)
    stack.enter_context(
        mock.patch.object(install_emulator_task, "PLATFORM_SYSTEM", system)
    )
    stack.enter_context(
        mock.patch.object(install_emulator_task, "PLATFORM_MACHINE", machine)
    )
    stack.enter_context(
        mock.patch.object(
            platform, "system", autospec=True, return_value=system
        )
    )
    stack.enter_context(
        mock.patch.object(
            install_emulator_task, "EMULATOR_ARTIFACT_PATH", self.artifact_dir
        )
    )
    stack.enter_context(
        mock.patch.object(
            install_emulator_task, "NETSIM_ROOT", self.netsim_root
        )
    )
    stack.enter_context(
        mock.patch.object(install_emulator_task, "AOSP_ROOT", self.aosp_root)
    )
    return stack.enter_context(
        mock.patch.object(
            install_emulator_task, "run", autospec=True, return_value=0
        )
    )

  def test_buildbot_run_fails_when_out_dir_missing(self):
    missing_out = self.root / "missing_out"
    self._patch_env()
    task = InstallEmulatorTask(
        _make_install_args(out_dir=str(missing_out), buildbot=True)
    )
    task.enable(True)
    with self.assertLogs(level="ERROR") as logs:
      with self.assertRaisesRegex(
          RuntimeError, "Task InstallEmulator did not complete successfully"
      ):
        task.run()
    self.assertIn("does not exist", "\n".join(logs.output))

  def test_buildbot_run_fails_when_out_dir_empty_string(self):
    self._patch_env()
    task = InstallEmulatorTask(_make_install_args(out_dir="", buildbot=True))
    task.enable(True)
    with self.assertLogs(level="ERROR") as logs:
      with self.assertRaisesRegex(
          RuntimeError, "Task InstallEmulator did not complete successfully"
      ):
        task.run()
    self.assertIn("--out_dir", "\n".join(logs.output))

  def test_buildbot_run_fails_when_emulator_zip_missing(self):
    self.out_dir.mkdir(parents=True, exist_ok=True)
    self.artifact_dir.mkdir(parents=True, exist_ok=True)
    self._patch_env()

    task = InstallEmulatorTask(
        _make_install_args(out_dir=str(self.out_dir), buildbot=True)
    )
    task.enable(True)
    with self.assertLogs(level="ERROR") as logs:
      with self.assertRaisesRegex(
          RuntimeError, "Task InstallEmulator did not complete successfully"
      ):
        task.run()
    self.assertIn(
        "Emulator artifact prebuilt is not found", "\n".join(logs.output)
    )

  def test_buildbot_run_fails_when_extracted_emulator_binary_missing(self):
    staged_dir = self.out_dir / "distribution" / "emulator"
    staged_dir.mkdir(parents=True, exist_ok=True)
    (staged_dir / "netsim").write_bytes(b"built-netsim")
    (staged_dir / "netsimd").write_bytes(b"built-netsimd")
    _write_emulator_zip(
        self.artifact_dir / "sdk-repo-linux-emulator-17095944.zip",
        {"emulator/README.txt": b"missing emulator binary"},
    )
    self._patch_env()

    task = InstallEmulatorTask(
        _make_install_args(out_dir=str(self.out_dir), buildbot=True)
    )
    task.enable(True)
    with self.assertRaisesRegex(FileNotFoundError, "Emulator binary not found"):
      task.run()

  def test_buildbot_run_fails_when_netsim_binary_missing(self):
    self.out_dir.mkdir(parents=True, exist_ok=True)
    _write_emulator_zip(
        self.artifact_dir / "sdk-repo-linux-emulator-17095944.zip",
        {
            "emulator/emulator": b"emu-bin",
            "emulator/netsim": b"prebuilt-netsim",
        },
    )
    self._patch_env()

    task = InstallEmulatorTask(
        _make_install_args(out_dir=str(self.out_dir), buildbot=True)
    )
    task.enable(True)
    with self.assertRaises(FileNotFoundError) as ctx:
      task.run()
    self.assertIn(
        "Required netsim binary 'netsim' not found", str(ctx.exception)
    )
    self.assertIn(str(self.netsim_root / "bazel-bin"), str(ctx.exception))
    self.assertEqual(
        (self.artifact_dir / "emulator" / "netsim").read_bytes(),
        b"prebuilt-netsim",
    )

  def test_run_fails_with_error_log_on_unsupported_darwin_arch(self):
    self._patch_env(system="Darwin", machine="ppc64")
    task = InstallEmulatorTask(
        _make_install_args(out_dir=str(self.out_dir), buildbot=True)
    )
    task.enable(True)
    with self.assertLogs(level="ERROR") as logs:
      with self.assertRaisesRegex(
          RuntimeError, "Task InstallEmulator did not complete successfully"
      ):
        task.run()
    self.assertIn("Unsupported OS: Darwin, ppc64", "\n".join(logs.output))

  def test_buildbot_run_copies_staged_binaries_into_extracted_emulator(self):
    staged_dir = self.out_dir / "distribution" / "emulator"
    staged_dir.mkdir(parents=True, exist_ok=True)
    (staged_dir / "netsim").write_bytes(b"built-netsim")
    (staged_dir / "netsimd").write_bytes(b"built-netsimd")
    _write_emulator_zip(
        self.artifact_dir / "sdk-repo-linux-emulator-17095944.zip",
        {
            "emulator/emulator": b"emu-bin",
            "emulator/netsim": b"prebuilt-netsim",
            "emulator/netsim-extra": b"stale-prebuilt",
        },
    )
    self._patch_env()

    task = InstallEmulatorTask(
        _make_install_args(out_dir=str(self.out_dir), buildbot=True)
    )
    task.enable(True)
    task.run()

    extracted_emu = self.artifact_dir / "emulator"
    self.assertEqual((extracted_emu / "emulator").read_bytes(), b"emu-bin")
    self.assertEqual((extracted_emu / "netsim").read_bytes(), b"built-netsim")
    self.assertEqual((extracted_emu / "netsimd").read_bytes(), b"built-netsimd")
    self.assertFalse((extracted_emu / "netsim-extra").exists())
    self.assertFalse(
        (self.artifact_dir / "sdk-repo-linux-emulator-17095944.zip").exists()
    )

  def test_buildbot_run_falls_back_to_dynamic_bazel_bin(self):
    self.out_dir.mkdir(parents=True, exist_ok=True)
    bazel_bin = self.netsim_root / "bazel-bin"
    (bazel_bin / "src" / "cli" / "_stripped").mkdir(parents=True, exist_ok=True)
    (bazel_bin / "src" / "daemon" / "_stripped").mkdir(
        parents=True, exist_ok=True
    )
    (bazel_bin / "src" / "cli" / "_stripped" / "netsim").write_bytes(
        b"bazel-netsim"
    )
    (bazel_bin / "src" / "daemon" / "_stripped" / "netsimd").write_bytes(
        b"bazel-netsimd"
    )
    _write_emulator_zip(
        self.artifact_dir / "sdk-repo-linux-emulator-17095944.zip",
        {"emulator/emulator": b"emu-bin"},
    )
    self._patch_env()

    task = InstallEmulatorTask(
        _make_install_args(out_dir=str(self.out_dir), buildbot=True)
    )
    task.enable(True)
    task.run()

    extracted_emu = self.artifact_dir / "emulator"
    self.assertEqual((extracted_emu / "netsim").read_bytes(), b"bazel-netsim")
    self.assertEqual((extracted_emu / "netsimd").read_bytes(), b"bazel-netsimd")

  def test_local_run_fails_when_netsim_binaries_missing(self):
    mock_run = self._patch_env()
    task = InstallEmulatorTask(
        _make_install_args(out_dir=str(self.root / "out"), buildbot=False)
    )
    task.enable(True)
    with self.assertLogs(level="ERROR") as logs:
      with self.assertRaisesRegex(
          RuntimeError, "Task InstallEmulator did not complete successfully"
      ):
        task.run()
    self.assertIn("before running InstallEmulator", "\n".join(logs.output))
    mock_run.assert_not_called()


class RunPyTestTaskTest(unittest.TestCase):

  def setUp(self):
    super().setUp()
    tmp = tempfile.TemporaryDirectory()
    self.addCleanup(tmp.cleanup)
    self.root = Path(tmp.name)
    self.artifact_dir = self.root / "emulator_tmp"
    self.emu_dir = self.artifact_dir / "emulator"
    self.aosp_root = self.root / "aosp"
    self.pytest_dir = (
        self.aosp_root / "external" / "adt-infra" / "pytest" / "test_embedded"
    )

  def _patch_env(self, *, system: str = "Linux"):
    stack = contextlib.ExitStack()
    self.addCleanup(stack.close)
    stack.enter_context(
        mock.patch.object(
            platform, "system", autospec=True, return_value=system
        )
    )
    stack.enter_context(
        mock.patch.object(
            run_pytest_task, "EMULATOR_ARTIFACT_PATH", self.artifact_dir
        )
    )
    stack.enter_context(
        mock.patch.object(run_pytest_task, "AOSP_ROOT", self.aosp_root)
    )
    stack.enter_context(
        mock.patch.object(run_pytest_task, "PYTEST_DIR", self.pytest_dir)
    )
    stack.enter_context(
        mock.patch.object(
            run_pytest_task,
            "get_default_environment",
            autospec=True,
            return_value={"PATH": "/usr/bin"},
        )
    )
    return stack.enter_context(
        mock.patch.object(run_pytest_task, "run", autospec=True, return_value=0)
    )

  def test_run_fails_when_emulator_binary_missing(self):
    self.emu_dir.mkdir(parents=True, exist_ok=True)
    mock_run = self._patch_env()

    task = RunPyTestTask(
        _make_pytest_args(out_dir=str(self.root / "out"), buildbot=True)
    )
    task.enable(True)
    with self.assertLogs(level="ERROR") as logs:
      with self.assertRaisesRegex(
          RuntimeError, "Task RunPyTest did not complete successfully"
      ):
        task.run()
    self.assertIn("before running RunPyTest", "\n".join(logs.output))
    mock_run.assert_not_called()

  def test_run_fails_when_emulator_path_is_directory(self):
    (self.emu_dir / "emulator").mkdir(parents=True, exist_ok=True)
    mock_run = self._patch_env()

    task = RunPyTestTask(
        _make_pytest_args(out_dir=str(self.root / "out"), buildbot=True)
    )
    task.enable(True)
    with self.assertLogs(level="ERROR") as logs:
      with self.assertRaisesRegex(
          RuntimeError, "Task RunPyTest did not complete successfully"
      ):
        task.run()
    self.assertIn("before running RunPyTest", "\n".join(logs.output))
    mock_run.assert_not_called()

  def test_run_executes_pytest_when_emulator_binary_present(self):
    self.emu_dir.mkdir(parents=True, exist_ok=True)
    emu_bin = self.emu_dir / "emulator"
    emu_bin.write_bytes(b"emu")
    mock_run = self._patch_env()

    task = RunPyTestTask(
        _make_pytest_args(out_dir=str(self.root / "out"), buildbot=True)
    )
    task.enable(True)
    task.run()

    mock_run.assert_called_once()
    cmd = mock_run.call_args.args[0]
    self.assertEqual(cmd[0], self.pytest_dir / "run_tests.sh")
    self.assertEqual(
        cmd[1:5],
        [
            "--emulator",
            emu_bin,
            "--test_config",
            self.pytest_dir / "cfg" / "netsim_linux_tests.json",
        ],
    )
    self.assertIn("--failures_as_errors", cmd)

  def test_run_fails_on_windows_when_emulator_exe_missing(self):
    self.emu_dir.mkdir(parents=True, exist_ok=True)
    (self.emu_dir / "emulator").write_bytes(b"bare-emu")
    mock_run = self._patch_env(system="Windows")

    task = RunPyTestTask(
        _make_pytest_args(out_dir=str(self.root / "out"), buildbot=True)
    )
    task.enable(True)
    with self.assertLogs(level="ERROR") as logs:
      with self.assertRaisesRegex(
          RuntimeError, "Task RunPyTest did not complete successfully"
      ):
        task.run()
    self.assertIn("before running RunPyTest", "\n".join(logs.output))
    mock_run.assert_not_called()

  def test_run_succeeds_on_windows_when_emulator_exe_present(self):
    self.emu_dir.mkdir(parents=True, exist_ok=True)
    (self.emu_dir / "emulator.exe").write_bytes(b"emu")
    mock_run = self._patch_env(system="Windows")

    task = RunPyTestTask(
        _make_pytest_args(out_dir=str(self.root / "out"), buildbot=True)
    )
    task.enable(True)
    task.run()
    mock_run.assert_not_called()


if __name__ == "__main__":
  unittest.main()
