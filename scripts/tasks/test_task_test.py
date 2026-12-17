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

"""Unit tests for TestTask."""

import contextlib
import os
from pathlib import Path
import subprocess
import tempfile
from typing import Optional
import unittest
from unittest import mock

from tasks import test_task
from tasks.test_task import TestTask


class _TestArgs:

  def __init__(self, out_dir: Path, dist_dir: Path, buildbot: bool = False):
    self.out_dir = str(out_dir)
    self.dist_dir = str(dist_dir)
    self.buildbot = buildbot


class TestTaskTest(unittest.TestCase):

  @contextlib.contextmanager
  def _patched_task(
      self,
      aosp_root: Path,
      env: dict[str, str],
      *,
      cross_compiling: bool = False,
      buildbot: bool = False,
      build_configs: Optional[list[str]] = None,
      run_side_effect=None,
  ):
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp)
      args = _TestArgs(root / "out", root / "dist", buildbot=buildbot)
      task = TestTask(args, env)
      with (
          mock.patch.object(test_task, "AOSP_ROOT", aosp_root),
          mock.patch.object(
              test_task, "get_bazel_path", autospec=True, return_value="bazel"
          ),
          mock.patch.object(
              test_task,
              "get_bazel_build_configs",
              autospec=True,
              return_value=list(build_configs or []),
          ),
          mock.patch.object(
              test_task,
              "get_bazel_startup_options",
              autospec=True,
              return_value=[],
          ),
          mock.patch.object(
              test_task,
              "get_bazel_targets",
              autospec=True,
              return_value=["//:all"],
          ),
          mock.patch.object(
              test_task,
              "is_cross_compiling",
              autospec=True,
              return_value=cross_compiling,
          ),
          mock.patch.object(
              test_task, "run", autospec=True, side_effect=run_side_effect
          ) as mock_run,
      ):
        yield task, mock_run

  def _run_do_run(self, aosp_root: Path, env: dict[str, str]):
    with self._patched_task(aosp_root, env) as (task, mock_run):
      ok = task.do_run()
      return ok, mock_run.call_args.args[1]

  def _write_failing_test_log(self, testlogs_dir: Path) -> None:
    pkg_dir = testlogs_dir / "pkg"
    pkg_dir.mkdir(parents=True)
    (pkg_dir / "test.xml").write_text(
        '<testsuite failures="1" errors="0"/>\n', encoding="utf-8"
    )
    (pkg_dir / "test.log").write_text("failure details\n", encoding="utf-8")

  def test_do_run_sets_android_crates_io_dir_from_aosp_root_without_mutating_env(
      self,
  ):
    with tempfile.TemporaryDirectory() as tmp:
      aosp_root = Path(tmp)
      crates_dir = (
          aosp_root / "external" / "rust" / "android-crates-io" / "crates"
      )
      crates_dir.mkdir(parents=True)
      shared_env = {"PATH": "/usr/bin"}
      with mock.patch.dict(os.environ, {}, clear=True):
        ok, passed_env = self._run_do_run(aosp_root, shared_env)
        effective_env = {**os.environ, **passed_env}
      self.assertTrue(ok)
      self.assertEqual(effective_env["ANDROID_CRATES_IO_DIR"], str(crates_dir))
      self.assertNotIn("ANDROID_CRATES_IO_DIR", shared_env)

  def test_do_run_preserves_os_environ_android_crates_io_dir_on_path_only_env(
      self,
  ):
    with tempfile.TemporaryDirectory() as tmp:
      aosp_root = Path(tmp)
      crates_dir = (
          aosp_root / "external" / "rust" / "android-crates-io" / "crates"
      )
      crates_dir.mkdir(parents=True)
      shared_env = {"PATH": "/usr/bin"}
      with mock.patch.dict(
          os.environ, {"ANDROID_CRATES_IO_DIR": "/custom/crates"}, clear=True
      ):
        ok, passed_env = self._run_do_run(aosp_root, shared_env)
        effective_env = {**os.environ, **passed_env}
      self.assertTrue(ok)
      self.assertEqual(effective_env["ANDROID_CRATES_IO_DIR"], "/custom/crates")
      self.assertNotIn("ANDROID_CRATES_IO_DIR", shared_env)

  def test_do_run_skips_android_crates_io_dir_when_crates_dir_missing(self):
    with tempfile.TemporaryDirectory() as tmp:
      aosp_root = Path(tmp)
      shared_env = {"PATH": "/usr/bin"}
      with mock.patch.dict(os.environ, {}, clear=True):
        ok, passed_env = self._run_do_run(aosp_root, shared_env)
        effective_env = {**os.environ, **passed_env}
      self.assertTrue(ok)
      self.assertNotIn("ANDROID_CRATES_IO_DIR", effective_env)

  def test_do_run_preserves_self_env_android_crates_io_dir(self):
    with tempfile.TemporaryDirectory() as tmp:
      aosp_root = Path(tmp)
      crates_dir = (
          aosp_root / "external" / "rust" / "android-crates-io" / "crates"
      )
      crates_dir.mkdir(parents=True)
      shared_env = {"PATH": "/usr/bin", "ANDROID_CRATES_IO_DIR": "/env/crates"}
      with mock.patch.dict(os.environ, {}, clear=True):
        ok, passed_env = self._run_do_run(aosp_root, shared_env)
        effective_env = {**os.environ, **passed_env}
      self.assertTrue(ok)
      self.assertEqual(effective_env["ANDROID_CRATES_IO_DIR"], "/env/crates")

  def test_do_run_cross_compile_builds_tests_without_running(self):
    with tempfile.TemporaryDirectory() as tmp:
      with self._patched_task(
          Path(tmp),
          {"PATH": "/usr/bin"},
          cross_compiling=True,
          build_configs=["--config=release", "--config=win_arm64"],
      ) as (task, mock_run):
        ok = task.do_run()
    self.assertTrue(ok)
    self.assertEqual(
        mock_run.call_args.args[0],
        [
            "bazel",
            "build",
            "--build_tests_only",
            "//:all",
            "--config=release",
            "--config=win_arm64",
        ],
    )
    self.assertEqual(mock_run.call_args.args[2], "bazel build")

  def test_do_run_native_runs_bazel_test_streamed(self):
    with tempfile.TemporaryDirectory() as tmp:
      with self._patched_task(
          Path(tmp),
          {"PATH": "/usr/bin"},
          cross_compiling=False,
          build_configs=["--config=release"],
      ) as (task, mock_run):
        ok = task.do_run()
    self.assertTrue(ok)
    self.assertEqual(
        mock_run.call_args.args[0],
        [
            "bazel",
            "test",
            "--test_output=streamed",
            "//:all",
            "--config=release",
        ],
    )
    self.assertEqual(mock_run.call_args.args[2], "bazel test")

  def test_do_run_cross_compile_buildbot_failure_skips_test_log_copy(self):
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp)
      testlogs_dir = root / "testlogs"
      self._write_failing_test_log(testlogs_dir)
      with (
          mock.patch.object(
              test_task.subprocess,
              "run",
              autospec=True,
              return_value=subprocess.CompletedProcess(
                  ["bazel", "info", "testlogs"], 0, stdout=f"{testlogs_dir}\n"
              ),
          ) as mock_subproc,
          self._patched_task(
              root,
              {"PATH": "/usr/bin"},
              cross_compiling=True,
              buildbot=True,
              build_configs=["--config=ci"],
              run_side_effect=RuntimeError("compile failed"),
          ) as (task, _),
      ):
        with self.assertRaisesRegex(RuntimeError, "compile failed"):
          task.do_run()
        self.assertFalse(
            (Path(task.args.dist_dir) / "logs" / "bazel-logs").exists()
        )
    mock_subproc.assert_not_called()

  def test_do_run_native_buildbot_failure_copies_test_logs(self):
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp)
      testlogs_dir = root / "testlogs"
      self._write_failing_test_log(testlogs_dir)
      with (
          mock.patch.object(
              test_task.subprocess,
              "run",
              autospec=True,
              return_value=subprocess.CompletedProcess(
                  ["bazel", "info", "testlogs"], 0, stdout=f"{testlogs_dir}\n"
              ),
          ) as mock_subproc,
          self._patched_task(
              root,
              {"PATH": "/usr/bin"},
              cross_compiling=False,
              buildbot=True,
              build_configs=["--config=ci"],
              run_side_effect=RuntimeError("test failed"),
          ) as (task, _),
      ):
        with self.assertRaisesRegex(RuntimeError, "test failed"):
          task.do_run()
        copied_log = (
            Path(task.args.dist_dir)
            / "logs"
            / "bazel-logs"
            / "pkg"
            / "test.log"
        )
        self.assertEqual(
            copied_log.read_text(encoding="utf-8"), "failure details\n"
        )
    mock_subproc.assert_called_once()


if __name__ == "__main__":
  unittest.main()
