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

import os
from pathlib import Path
import tempfile
import unittest
from unittest import mock

from tasks import test_task
from tasks.test_task import TestTask


class _TestArgs:

  def __init__(self, out_dir: Path, dist_dir: Path):
    self.out_dir = str(out_dir)
    self.dist_dir = str(dist_dir)
    self.buildbot = False


class TestTaskTest(unittest.TestCase):

  def _run_do_run(self, aosp_root: Path, env: dict[str, str]):
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp)
      args = _TestArgs(root / "out", root / "dist")
      task = TestTask(args, env)
      with (
          mock.patch.object(test_task, "AOSP_ROOT", aosp_root),
          mock.patch.object(test_task, "get_bazel_path", return_value="bazel"),
          mock.patch.object(
              test_task, "get_bazel_build_configs", return_value=[]
          ),
          mock.patch.object(
              test_task, "get_bazel_startup_options", return_value=[]
          ),
          mock.patch.object(
              test_task, "get_bazel_targets", return_value=["//:all"]
          ),
          mock.patch.object(
              test_task, "is_cross_compiling", return_value=False
          ),
          mock.patch.object(test_task, "run") as mock_run,
      ):
        self.assertTrue(task.do_run())
      return mock_run.call_args.args[1]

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
        passed_env = self._run_do_run(aosp_root, shared_env)
      self.assertEqual(passed_env["ANDROID_CRATES_IO_DIR"], str(crates_dir))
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
        passed_env = self._run_do_run(aosp_root, shared_env)
      self.assertNotIn("ANDROID_CRATES_IO_DIR", passed_env)
      self.assertNotIn("ANDROID_CRATES_IO_DIR", shared_env)


if __name__ == "__main__":
  unittest.main()
