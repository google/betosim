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

"""Unit tests for scripts/credential_helper.{sh,cmd}."""

import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile
from typing import Dict, List, Optional
import unittest

_SCRIPTS_DIR = Path(__file__).absolute().parent
_SAMPLE_REQUEST = (
    '{"uri":"https://storage.googleapis.com/example/archive.zip"}\n'
)


def _stage_script(dest_dir: Path, name: str) -> Path:
  dest_dir.mkdir(parents=True, exist_ok=True)
  dest = dest_dir / name
  if name.endswith(".sh"):
    shutil.copy2(_SCRIPTS_DIR / name, dest)
  else:
    shutil.copyfile(_SCRIPTS_DIR / name, dest)
  return dest


def _write_cred_helper(tree_root: Path, content: str = "# stub\n") -> Path:
  cred_helper = tree_root / "build" / "bazel" / "utils" / "cred_helper.py"
  cred_helper.parent.mkdir(parents=True, exist_ok=True)
  cred_helper.write_text(content, encoding="utf-8")
  return cred_helper


def _posix_python_subdir() -> str:
  if platform.system() == "Darwin":
    return "darwin-x86"
  return "linux-x86"


class _CredentialHelperTestBase(unittest.TestCase):

  def setUp(self):
    super().setUp()
    tmp_dir = tempfile.TemporaryDirectory()
    self.addCleanup(tmp_dir.cleanup)
    self.tmp_root = Path(tmp_dir.name)

  def _run(
      self,
      cmd: List[str],
      env: Optional[Dict[str, str]] = None,
  ) -> subprocess.CompletedProcess:
    return subprocess.run(
        cmd,
        input=_SAMPLE_REQUEST,
        capture_output=True,
        text=True,
        check=False,
        env=env,
    )

  def _assert_empty_json(self, proc: subprocess.CompletedProcess) -> None:
    self.assertEqual(proc.returncode, 0, proc.stderr)
    self.assertEqual(proc.stderr, "")
    self.assertEqual(json.loads(proc.stdout), {})


@unittest.skipIf(
    platform.system() == "Windows",
    "credential_helper.sh is tested on POSIX hosts",
)
class CredentialHelperShTest(_CredentialHelperTestBase):

  def _stage_sh(self, relative_dir: Path) -> Path:
    return _stage_script(self.tmp_root / relative_dir, "credential_helper.sh")

  def _write_fake_python(
      self, tree_root: Path, content: str, mode: int = 0o755
  ) -> Path:
    fake_python = (
        tree_root
        / "prebuilts"
        / "python"
        / _posix_python_subdir()
        / "bin"
        / "python3"
    )
    fake_python.parent.mkdir(parents=True, exist_ok=True)
    fake_python.write_text(content, encoding="utf-8")
    fake_python.chmod(mode)
    return fake_python

  def test_standalone_returns_empty_json(self):
    script = self._stage_sh(Path("standalone") / "repo" / "scripts")
    self._assert_empty_json(self._run([str(script), "get"]))

  def test_missing_cred_helper_py_returns_empty_json(self):
    tree_root = self.tmp_root / "aosp"
    script = self._stage_sh(Path("aosp") / "tools" / "netsim" / "scripts")
    self._write_fake_python(
        tree_root, "#!/bin/sh\necho unexpected >&2\nexit 99\n"
    )
    self._assert_empty_json(self._run([str(script), "get"]))

  def test_missing_prebuilt_python_fails_loudly(self):
    tree_root = self.tmp_root / "aosp"
    script = self._stage_sh(Path("aosp") / "tools" / "netsim" / "scripts")
    _write_cred_helper(tree_root)
    proc = self._run([str(script), "get"])
    self.assertNotEqual(proc.returncode, 0)
    self.assertEqual(proc.stdout, "")
    self.assertNotEqual(proc.stderr, "")

  def test_non_executable_prebuilt_python_fails_loudly(self):
    tree_root = self.tmp_root / "aosp"
    script = self._stage_sh(Path("aosp") / "tools" / "netsim" / "scripts")
    _write_cred_helper(tree_root)
    self._write_fake_python(tree_root, "#!/bin/sh\nexit 0\n", mode=0o644)
    proc = self._run([str(script), "get"])
    self.assertNotEqual(proc.returncode, 0)
    self.assertEqual(proc.stdout, "")
    self.assertNotEqual(proc.stderr, "")

  def test_in_tree_delegates_to_prebuilt_python_and_cred_helper(self):
    tree_root = self.tmp_root / "aosp"
    script = self._stage_sh(Path("aosp") / "tools" / "netsim" / "scripts")
    cred_helper = _write_cred_helper(tree_root)
    self._write_fake_python(
        tree_root,
        "#!/bin/sh\n"
        'helper="$1"\n'
        'cmd="$2"\n'
        "stdin_payload=$(cat)\n"
        'printf \'{"helper":"%s","cmd":"%s","stdin":%s}\\n\' '
        '"$helper" "$cmd" "$stdin_payload"\n',
    )
    proc = self._run([str(script), "get"])
    self.assertEqual(proc.returncode, 0, proc.stderr)
    payload = json.loads(proc.stdout)
    self.assertEqual(Path(payload["helper"]).resolve(), cred_helper.resolve())
    self.assertEqual(payload["cmd"], "get")
    self.assertEqual(
        payload["stdin"],
        {"uri": "https://storage.googleapis.com/example/archive.zip"},
    )

  def test_in_tree_propagates_cred_helper_failure(self):
    tree_root = self.tmp_root / "aosp"
    script = self._stage_sh(Path("aosp") / "tools" / "netsim" / "scripts")
    _write_cred_helper(tree_root)
    self._write_fake_python(
        tree_root, "#!/bin/sh\necho 'auth failed' >&2\nexit 42\n"
    )
    proc = self._run([str(script), "get"])
    self.assertEqual(proc.returncode, 42)
    self.assertIn("auth failed", proc.stderr)


@unittest.skipUnless(
    platform.system() == "Windows",
    "credential_helper.cmd is tested on Windows hosts",
)
class CredentialHelperCmdTest(_CredentialHelperTestBase):

  def _stage_cmd(self, relative_dir: Path) -> Path:
    return _stage_script(self.tmp_root / relative_dir, "credential_helper.cmd")

  def _run_cmd(
      self, script: Path, env: Optional[Dict[str, str]] = None
  ) -> subprocess.CompletedProcess:
    comspec = os.environ.get("COMSPEC") or "cmd.exe"
    return self._run([comspec, "/d", "/c", str(script), "get"], env=env)

  def _stage_windows_python(self, tree_root: Path) -> Dict[str, str]:
    base_python = Path(getattr(sys, "_base_executable", sys.executable))
    dest_dir = tree_root / "prebuilts" / "python" / "windows-x86"
    dest_dir.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(base_python, dest_dir / "python.exe")
    for pattern in ("python*.dll", "vcruntime*.dll"):
      for dll in base_python.parent.glob(pattern):
        shutil.copyfile(dll, dest_dir / dll.name)
    env = os.environ.copy()
    env["PYTHONHOME"] = sys.base_prefix
    current_path = env.get("PATH", "")
    env["PATH"] = (
        os.pathsep.join([str(base_python.parent), current_path])
        if current_path
        else str(base_python.parent)
    )
    return env

  def test_standalone_returns_empty_json(self):
    script = self._stage_cmd(Path("standalone") / "repo" / "scripts")
    self._assert_empty_json(self._run_cmd(script))

  def test_missing_cred_helper_py_returns_empty_json(self):
    tree_root = self.tmp_root / "aosp"
    script = self._stage_cmd(Path("aosp") / "tools" / "netsim" / "scripts")
    fake_python = (
        tree_root / "prebuilts" / "python" / "windows-x86" / "python.exe"
    )
    fake_python.parent.mkdir(parents=True, exist_ok=True)
    fake_python.write_bytes(b"")
    self._assert_empty_json(self._run_cmd(script))

  def test_missing_prebuilt_python_fails_loudly(self):
    tree_root = self.tmp_root / "aosp"
    script = self._stage_cmd(Path("aosp") / "tools" / "netsim" / "scripts")
    _write_cred_helper(tree_root)
    proc = self._run_cmd(script)
    self.assertNotEqual(proc.returncode, 0)
    self.assertEqual(proc.stdout, "")

  def test_in_tree_delegates_to_prebuilt_python_and_cred_helper(self):
    tree_root = self.tmp_root / "aosp"
    script = self._stage_cmd(Path("aosp") / "tools" / "netsim" / "scripts")
    cred_helper = _write_cred_helper(
        tree_root,
        "import json, sys\n"
        'print(json.dumps({"helper": __file__, "cmd": sys.argv[1], '
        '"stdin": json.loads(sys.stdin.read())}))\n',
    )
    env = self._stage_windows_python(tree_root)
    proc = self._run_cmd(script, env=env)
    self.assertEqual(proc.returncode, 0, proc.stderr)
    payload = json.loads(proc.stdout)
    self.assertEqual(Path(payload["helper"]).resolve(), cred_helper.resolve())
    self.assertEqual(payload["cmd"], "get")
    self.assertEqual(
        payload["stdin"],
        {"uri": "https://storage.googleapis.com/example/archive.zip"},
    )

  def test_in_tree_propagates_cred_helper_failure(self):
    tree_root = self.tmp_root / "aosp"
    script = self._stage_cmd(Path("aosp") / "tools" / "netsim" / "scripts")
    _write_cred_helper(
        tree_root,
        "import sys\nsys.stderr.write('auth failed\\n')\nsys.exit(42)\n",
    )
    env = self._stage_windows_python(tree_root)
    # Static ERRORLEVEL env var must not mask the child process exit code.
    env["ERRORLEVEL"] = "0"
    proc = self._run_cmd(script, env=env)
    self.assertEqual(proc.returncode, 42)
    self.assertIn("auth failed", proc.stderr)


if __name__ == "__main__":
  unittest.main()
