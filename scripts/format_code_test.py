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

"""Unit tests for scripts/format_code.sh and scripts/rustfmt_resolve.sh."""

import os
from pathlib import Path
import platform
import shutil
import subprocess
import tempfile
from typing import List, Tuple
import unittest

_SCRIPTS_DIR = Path(__file__).absolute().parent


def _has_bash_4_4() -> bool:
  if platform.system() == "Windows":
    return False
  for candidate in (
      "/bin/bash",
      "/opt/homebrew/bin/bash",
      "/usr/local/bin/bash",
  ):
    resolved = shutil.which(candidate)
    if not resolved:
      continue
    proc = subprocess.run(
        [
            resolved,
            "-c",
            (
                "((BASH_VERSINFO[0] > 4 || "
                "(BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] >= 4)))"
            ),
        ],
        capture_output=True,
        check=False,
    )
    if proc.returncode == 0:
      return True
  return False


def _write_exe(path: Path, content: str) -> Path:
  path.parent.mkdir(parents=True, exist_ok=True)
  path.write_text(content, encoding="utf-8")
  path.chmod(0o755)
  return path


@unittest.skipIf(
    platform.system() == "Windows",
    "format_code.sh is tested on POSIX hosts",
)
@unittest.skipUnless(
    _has_bash_4_4(),
    "format_code.sh requires Bash 4.4+",
)
class FormatCodeShTest(unittest.TestCase):

  def setUp(self):
    super().setUp()
    tmp_dir = tempfile.TemporaryDirectory()
    self.addCleanup(tmp_dir.cleanup)
    self.tmp_root = Path(tmp_dir.name)

  def _stage_repo(self, in_tree: bool) -> Tuple[Path, Path, Path]:
    repo_root = self.tmp_root / ("aosp" if in_tree else "standalone")
    netsim_root = repo_root / "tools" / "netsim"
    scripts_dir = netsim_root / "scripts"
    scripts_dir.mkdir(parents=True, exist_ok=True)
    for name in ("format_code.sh", "rustfmt_resolve.sh"):
      dest = scripts_dir / name
      shutil.copy2(_SCRIPTS_DIR / name, dest)
      dest.chmod(0o755)
    if in_tree:
      (repo_root / "build" / "bazel" / "registry").mkdir(
          parents=True, exist_ok=True
      )
    fake_bin = self.tmp_root / "bin"
    _write_exe(fake_bin / "taplo", "#!/bin/sh\necho 'taplo 0.10.0'\n")
    rs_file = netsim_root / "src" / "demo" / "lib.rs"
    rs_file.parent.mkdir(parents=True, exist_ok=True)
    rs_file.write_text("fn main() {}\n", encoding="utf-8")
    return repo_root, netsim_root, fake_bin

  def _make_fake_bazel(
      self,
      bazel_path: Path,
      log_file: Path,
      exec_root: Path,
      *,
      build_exit: int = 0,
  ) -> Path:
    wrapper_rel = "bazel-out/k8-fastbuild/bin/rustfmt"
    wrapper_dest = exec_root / wrapper_rel
    wrapper_script = (
        "#!/bin/sh\n" f'printf \'%s\\n\' "$*" >> "{log_file}.fmt"\n' "exit 0\n"
    )
    return _write_exe(
        bazel_path,
        "#!/bin/sh\n"
        f'printf \'%s\\n\' "$*" >> "{log_file}.bazel"\n'
        "ignore_symlinks=0\n"
        'for arg in "$@"; do\n'
        '  if [ "$arg" = "--experimental_convenience_symlinks=ignore" ]; then\n'
        "    ignore_symlinks=1\n"
        "  fi\n"
        "done\n"
        'for arg in "$@"; do\n'
        '  case "$arg" in\n'
        "    build)\n"
        f"      if [ {build_exit} -ne 0 ]; then exit {build_exit}; fi\n"
        '      if [ "$ignore_symlinks" -eq 0 ]; then\n'
        "        mkdir -p bazel-out\n"
        "      fi\n"
        f'      mkdir -p "{wrapper_dest.parent}"\n'
        f"      cat > \"{wrapper_dest}\" <<'EOF'\n" + wrapper_script + "EOF\n"
        f'      chmod +x "{wrapper_dest}"\n'
        "      exit 0\n"
        "      ;;\n"
        "    info)\n"
        f'      echo "{exec_root}"\n'
        "      exit 0\n"
        "      ;;\n"
        "    cquery)\n"
        f"      echo '{wrapper_rel}'\n"
        "      exit 0\n"
        "      ;;\n"
        "  esac\n"
        "done\n"
        "exit 1\n",
    )

  def _run_hook(
      self, netsim_root: Path, fake_bin: Path, files: List[str]
  ) -> subprocess.CompletedProcess:
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env["GIT_CEILING_DIRECTORIES"] = str(self.tmp_root)
    env["PATH"] = os.pathsep.join([str(fake_bin), env.get("PATH", "")])
    return subprocess.run(
        [str(netsim_root / "scripts" / "format_code.sh"), "--hook", *files],
        cwd=netsim_root,
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )

  def test_aosp_rust_toolchain_prebuilt_skips_bazel(self):
    repo_root, netsim_root, fake_bin = self._stage_repo(in_tree=False)
    log_file = self.tmp_root / "calls"
    os_name = platform.system().lower()
    if os_name == "linux" and platform.machine().lower() in (
        "aarch64",
        "arm64",
    ):
      host_dir = "linux-arm64"
    else:
      host_dir = f"{os_name}-x86"
    _write_exe(
        repo_root
        / "prebuilts"
        / "rust-toolchain"
        / host_dir
        / "stable"
        / "rustfmt",
        f'#!/bin/sh\nprintf \'%s\\n\' "$*" >> "{log_file}.aospfmt"\n',
    )
    _write_exe(
        fake_bin / "bazel",
        f'#!/bin/sh\nprintf \'%s\\n\' "$*" >> "{log_file}.bazel"\nexit 99\n',
    )
    proc = self._run_hook(netsim_root, fake_bin, ["src/demo/lib.rs"])
    self.assertEqual(proc.returncode, 0, proc.stderr + proc.stdout)
    self.assertFalse(Path(f"{log_file}.bazel").exists())
    fmt_calls = Path(f"{log_file}.aospfmt").read_text(encoding="utf-8")
    self.assertEqual(fmt_calls.strip(), "--files-with-diff src/demo/lib.rs")

  def test_in_tree_builds_upstream_wrapper_without_clobbering_symlinks(self):
    repo_root, netsim_root, fake_bin = self._stage_repo(in_tree=True)
    log_file = self.tmp_root / "calls"
    exec_root = self.tmp_root / "exec root with spaces"
    os_name = platform.system().lower()
    self._make_fake_bazel(
        repo_root / "prebuilts" / "bazel" / f"{os_name}-x86_64" / "bazel",
        log_file,
        exec_root,
    )
    proc = self._run_hook(netsim_root, fake_bin, ["src/demo/lib.rs"])
    self.assertEqual(proc.returncode, 0, proc.stderr + proc.stdout)
    bazel_calls = Path(f"{log_file}.bazel").read_text(encoding="utf-8")
    self.assertIn(
        "build --experimental_convenience_symlinks=ignore"
        " @rules_rust//tools/upstream_wrapper:rustfmt",
        bazel_calls,
    )
    self.assertNotIn("--config=standalone", bazel_calls)
    self.assertFalse((netsim_root / "bazel-out").exists())
    fmt_calls = Path(f"{log_file}.fmt").read_text(encoding="utf-8")
    self.assertEqual(fmt_calls.strip(), "--files-with-diff src/demo/lib.rs")

  def test_standalone_passes_config_standalone(self):
    _, netsim_root, fake_bin = self._stage_repo(in_tree=False)
    log_file = self.tmp_root / "calls"
    exec_root = self.tmp_root / "exec_root"
    self._make_fake_bazel(fake_bin / "bazel", log_file, exec_root)
    proc = self._run_hook(netsim_root, fake_bin, ["src/demo/lib.rs"])
    self.assertEqual(proc.returncode, 0, proc.stderr + proc.stdout)
    bazel_calls = Path(f"{log_file}.bazel").read_text(encoding="utf-8")
    self.assertIn(
        "build --experimental_convenience_symlinks=ignore --config=standalone"
        " @rules_rust//tools/upstream_wrapper:rustfmt",
        bazel_calls,
    )
    fmt_calls = Path(f"{log_file}.fmt").read_text(encoding="utf-8")
    self.assertEqual(fmt_calls.strip(), "--files-with-diff src/demo/lib.rs")

  def test_falls_back_to_path_rustfmt_when_bazel_build_fails(self):
    _, netsim_root, fake_bin = self._stage_repo(in_tree=False)
    log_file = self.tmp_root / "calls"
    exec_root = self.tmp_root / "exec_root"
    self._make_fake_bazel(fake_bin / "bazel", log_file, exec_root, build_exit=1)
    _write_exe(
        fake_bin / "rustfmt",
        f'#!/bin/sh\nprintf \'%s\\n\' "$*" >> "{log_file}.pathfmt"\n',
    )
    proc = self._run_hook(netsim_root, fake_bin, ["src/demo/lib.rs"])
    self.assertEqual(proc.returncode, 0, proc.stderr + proc.stdout)
    self.assertIn("falling back to rustfmt on PATH", proc.stderr)
    fmt_calls = Path(f"{log_file}.pathfmt").read_text(encoding="utf-8")
    self.assertEqual(fmt_calls.strip(), "--files-with-diff src/demo/lib.rs")

  def test_skips_bazel_when_no_rust_files_queued(self):
    _, netsim_root, fake_bin = self._stage_repo(in_tree=False)
    log_file = self.tmp_root / "calls"
    _write_exe(
        fake_bin / "bazel",
        f'#!/bin/sh\nprintf \'%s\\n\' "$*" >> "{log_file}.bazel"\n'
        "echo unexpected >&2\nexit 99\n",
    )
    proc = self._run_hook(netsim_root, fake_bin, ["docs/readme.md"])
    self.assertEqual(proc.returncode, 0, proc.stderr + proc.stdout)
    self.assertFalse(Path(f"{log_file}.bazel").exists())
    self.assertNotIn("unexpected", proc.stderr)
    self.assertNotIn("falling back", proc.stderr)


if __name__ == "__main__":
  unittest.main()
