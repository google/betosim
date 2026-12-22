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

"""Unit tests for scripts/run_lsan_tests.py."""

from __future__ import annotations

from pathlib import Path
import stat
import subprocess
import tempfile
import unittest
from unittest import mock

import run_lsan_tests as lsan


class RunLsanTestsTest(unittest.TestCase):

  def test_build_lsan_runner_env_preserves_preload_and_respects_override(self):
    env = lsan.build_lsan_runner_env(
        {"LD_PRELOAD": "/a.so /b.so"}, lsan_lib="/usr/lib/liblsan.so.0"
    )
    self.assertEqual(
        env[lsan.RUNNER_ENV_VAR],
        "env LD_PRELOAD=/usr/lib/liblsan.so.0:/a.so:/b.so",
    )
    self.assertEqual(env["LSAN_OPTIONS"], lsan.DEFAULT_LSAN_OPTIONS)
    env_override = lsan.build_lsan_runner_env(
        {"LD_PRELOAD": "/usr/lib/liblsan.so.0", "LSAN_OPTIONS": "verbosity=1"},
        lsan_lib="/usr/lib/liblsan.so.0",
        lsan_options="print_suppressions=0 exitcode=42",
    )
    self.assertEqual(
        env_override[lsan.RUNNER_ENV_VAR],
        "env LD_PRELOAD=/usr/lib/liblsan.so.0",
    )
    self.assertEqual(
        env_override["LSAN_OPTIONS"], "print_suppressions=0 exitcode=42"
    )

  def test_main_invokes_cargo_with_manifest_cwd_and_checks_lsan_lib(self):
    with (
        tempfile.TemporaryDirectory() as tmp,
        mock.patch.dict(lsan.os.environ, {}, clear=True),
    ):
      self.assertEqual(lsan.main(["--lsan-lib", str(Path(tmp) / "nope")]), 2)

      fake_lsan = Path(tmp) / "liblsan.so.0"
      fake_lsan.write_text("", encoding="utf-8")
      proc = subprocess.CompletedProcess(args=[], returncode=23)
      with mock.patch.object(
          lsan.subprocess, "run", autospec=True, return_value=proc
      ) as mock_run:
        rc = lsan.main([
            "--lsan-lib",
            str(fake_lsan),
            "--crates",
            "rootcanal",
            "--",
            "-j",
            "2",
        ])
      self.assertEqual(rc, 23)
      cmd = mock_run.call_args.args[0]
      self.assertEqual(cmd[-4:], ["-p", "rootcanal", "-j", "2"])
      self.assertEqual(
          mock_run.call_args.kwargs["cwd"],
          Path("src/Cargo.toml").resolve().parent,
      )
      self.assertEqual(
          mock_run.call_args.kwargs["env"][lsan.RUNNER_ENV_VAR],
          f"env LD_PRELOAD={fake_lsan.resolve()}",
      )
      self.assertEqual(
          mock_run.call_args.kwargs["env"]["LSAN_OPTIONS"],
          lsan.DEFAULT_LSAN_OPTIONS,
      )

  def test_main_uses_default_crates_when_omitted(self):
    with (
        tempfile.TemporaryDirectory() as tmp,
        mock.patch.dict(lsan.os.environ, {}, clear=True),
    ):
      fake_lsan = Path(tmp) / "liblsan.so.0"
      fake_lsan.write_text("", encoding="utf-8")
      proc = subprocess.CompletedProcess(args=[], returncode=0)
      with mock.patch.object(
          lsan.subprocess, "run", autospec=True, return_value=proc
      ) as mock_run:
        rc = lsan.main(["--lsan-lib", str(fake_lsan)])
      self.assertEqual(rc, 0)
      cmd = mock_run.call_args.args[0]
      self.assertEqual(
          cmd[-9:],
          [
              "--offline",
              "-p",
              "rootcanal",
              "-p",
              "ap",
              "-p",
              "ap-actor",
              "-p",
              "daemon",
          ],
      )

  def test_runner_command_propagates_env_to_subprocess(self):
    with tempfile.TemporaryDirectory() as tmp:
      out_file = Path(tmp) / "env.txt"
      stub = Path(tmp) / "stub.sh"
      stub.write_text(
          "#!/bin/sh\n"
          'printf \'%s\\n%s\\n\' "$LD_PRELOAD" "$LSAN_OPTIONS" >'
          f" {str(out_file)!r}\n",
          encoding="utf-8",
      )
      stub.chmod(stub.stat().st_mode | stat.S_IXUSR)

      env = lsan.build_lsan_runner_env(
          {"PATH": "/usr/bin:/bin"},
          lsan_lib="/fake/liblsan.so.0",
          lsan_options="print_suppressions=0 verbosity=0",
      )
      runner_cmd = env[lsan.RUNNER_ENV_VAR].split()
      rc = subprocess.run(
          [*runner_cmd, str(stub)], env=env, check=False
      ).returncode
      self.assertEqual(rc, 0)
      self.assertEqual(
          out_file.read_text(encoding="utf-8").splitlines(),
          ["/fake/liblsan.so.0", "print_suppressions=0 verbosity=0"],
      )


if __name__ == "__main__":
  unittest.main()
